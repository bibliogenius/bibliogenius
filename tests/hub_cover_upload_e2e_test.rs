//! End-to-end test for the hub cover upload failure instrumentation.
//!
//! Exercises `HubDirectoryService::process_local_cover_upload` against a
//! real `wiremock` hub:
//! - when the hub returns 500, the device-local failure flag (in `book_local`,
//!   ADR-044) must be set (so the owner's UI surfaces the warning badge).
//! - when a subsequent retry succeeds, the flag must be cleared (so the
//!   badge disappears without requiring a manual action).
//!
//! This protects the coupling between the upload loop in
//! `api/frb/hub_catalog.rs::hub_directory_sync_catalog` and the bookkeeping helpers:
//! `hub_catalog.rs` now delegates to `process_local_cover_upload`, so if a future
//! refactor drops the mark/clear calls the end-to-end flow breaks here.

use std::io::{Cursor, Write};
use std::path::PathBuf;

use image::{DynamicImage, ImageFormat, RgbImage};
use rust_lib_app::crypto::catalog_key::CatalogKey;
use rust_lib_app::crypto::cover_blob::{CoverKey, is_cover_blob};
use rust_lib_app::crypto::errors::CryptoError;
use rust_lib_app::db;
use rust_lib_app::models::book;
use rust_lib_app::services::hub_cover_send::CoverSendMode;
use rust_lib_app::services::hub_directory_service::{HubDirectoryService, LocalCoverOutcome};
use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait, Set, Statement};
use serial_test::serial;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct TempCoverFile {
    path: PathBuf,
}

impl TempCoverFile {
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempCoverFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn setup_db_with_hub_config() -> DatabaseConnection {
    // These tests play a library registered on the hub: the hub gate
    // (ADR-073), closed by default, is open for them.
    rust_lib_app::services::hub_gate::set_open(true);
    let db = db::init_db("sqlite::memory:")
        .await
        .expect("Failed to init DB");
    let now = chrono::Utc::now().to_rfc3339();
    db.execute(Statement::from_string(
        db.get_database_backend(),
        format!(
            "INSERT INTO hub_directory_config \
             (id, node_id, write_token, is_listed, requires_approval, accept_from, allow_borrowing, created_at, updated_at) \
             VALUES (1, 'my-node', 'tok-abc', 1, 0, 'everyone', 1, '{now}', '{now}')"
        ),
    ))
    .await
    .expect("insert hub_directory_config");
    db
}

async fn insert_book(db: &DatabaseConnection, title: &str) -> String {
    let now = chrono::Utc::now().to_rfc3339();
    // `Entity::insert().exec()` does not fire `before_save`, so the uuid PK is
    // not auto-minted here; set it explicitly (the row's id is its uuid now).
    let active = book::ActiveModel {
        id: Set(format!("test-book-{}", title.replace(' ', "-"))),
        title: Set(title.to_string()),
        reading_status: Set("to_read".to_string()),
        owned: Set(true),
        private: Set(false),
        created_at: Set(now.clone()),
        updated_at: Set(now),
        ..Default::default()
    };
    book::Entity::insert(active)
        .exec(db)
        .await
        .expect("insert book")
        .last_insert_id
}

/// Writes a minimal valid PNG to a temp file so the resize pipeline has
/// something real to read. The resize function re-encodes to JPEG before
/// upload, so the source format doesn't need to match. Returns a guard
/// that cleans up the file on drop.
fn write_tiny_png_to_temp(tag: &str) -> TempCoverFile {
    let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(64, 96, image::Rgb([120, 80, 160])));
    let mut bytes = Cursor::new(Vec::new());
    img.write_to(&mut bytes, ImageFormat::Png)
        .expect("encode png");

    let path =
        std::env::temp_dir().join(format!("bg_cover_e2e_{}_{}.png", tag, std::process::id()));
    let mut file = std::fs::File::create(&path).expect("create temp file");
    file.write_all(&bytes.into_inner()).expect("write png");
    TempCoverFile { path }
}

/// Writes a PNG of the given dimensions straight to `path`. Two different sizes
/// produce files of different length, so a dedup entry keyed on file identity
/// is invalidated whatever the filesystem's mtime resolution happens to be.
fn write_png_at(path: &std::path::Path, width: u32, height: u32) {
    let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(
        width,
        height,
        image::Rgb([120, 80, 160]),
    ));
    let mut bytes = Cursor::new(Vec::new());
    img.write_to(&mut bytes, ImageFormat::Png)
        .expect("encode png");
    let mut file = std::fs::File::create(path).expect("create cover file");
    file.write_all(&bytes.into_inner()).expect("write png");
}

async fn read_failure_flag(db: &DatabaseConnection, book_id: &str) -> Option<String> {
    // The flag is device-local: stored in `book_local`, not on the `books`
    // row (ADR-044).
    rust_lib_app::infrastructure::book_local::cover_upload_failed_at(db, book_id)
        .await
        .expect("read flag")
}

// ── Tests ────────────────────────────────────────────────────────────

/// 500 on the hub → failure flag gets populated so the book-details UI
/// can display its warning badge.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn hub_500_sets_failure_flag() {
    let db = setup_db_with_hub_config().await;
    let book_id = insert_book(&db, "Martin Eden").await;
    let tmp = write_tiny_png_to_temp("500");

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };

    Mock::given(method("POST"))
        .and(path_regex(r"^/api/directory/my-node/covers/[^/]+$"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&hub)
        .await;

    let svc = HubDirectoryService::new();
    let url = svc
        .process_local_cover_upload(&db, &book_id, None, tmp.path().to_str().unwrap())
        .await;

    assert!(url.is_none(), "hub 500 must be surfaced as None to caller");
    assert!(
        read_failure_flag(&db, &book_id).await.is_some(),
        "failure flag must be set after a 500"
    );
    hub.verify().await;
}

/// Retry succeeds → flag is cleared so the badge disappears.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn retry_success_clears_failure_flag() {
    let db = setup_db_with_hub_config().await;
    let book_id = insert_book(&db, "Les mouches").await;
    let tmp = write_tiny_png_to_temp("retry");

    // Seed the flag as if a prior attempt had failed.
    HubDirectoryService::mark_hub_cover_upload_failure(&db, &book_id).await;
    assert!(read_failure_flag(&db, &book_id).await.is_some());

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };

    Mock::given(method("POST"))
        .and(path_regex(r"^/api/directory/my-node/covers/[^/]+$"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&hub)
        .await;

    let svc = HubDirectoryService::new();
    let url = svc
        .process_local_cover_upload(&db, &book_id, None, tmp.path().to_str().unwrap())
        .await;

    assert!(url.is_some(), "successful upload must return the hub URL");
    assert!(
        read_failure_flag(&db, &book_id).await.is_none(),
        "flag must be cleared once the retry succeeds"
    );
    hub.verify().await;
}

/// 401 behaves like any other hub failure: flag set, badge surfaces.
/// Documents the contract: every non-2xx path from `upload_cover` funnels
/// through the same side-effect.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn hub_401_also_sets_failure_flag() {
    let db = setup_db_with_hub_config().await;
    let book_id = insert_book(&db, "1984").await;
    let tmp = write_tiny_png_to_temp("401");

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };

    Mock::given(method("POST"))
        .and(path_regex(r"^/api/directory/my-node/covers/[^/]+$"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&hub)
        .await;

    let svc = HubDirectoryService::new();
    let url = svc
        .process_local_cover_upload(&db, &book_id, None, tmp.path().to_str().unwrap())
        .await;

    assert!(url.is_none());
    assert!(read_failure_flag(&db, &book_id).await.is_some());
    hub.verify().await;
}

/// A cover whose stored path points at a dead iOS data container must still be
/// uploaded, and must therefore NOT raise the warning badge.
///
/// `books.cover_url` keeps the absolute path the device had when the user
/// picked the photo. iOS reassigns the app's data-container UUID across some
/// updates, so that prefix rots while the file itself survives under the new
/// container. The Flutter side re-bases on the book id when it renders, so the
/// cover looks perfectly fine in the app; only the hub upload used to read the
/// column raw, fail with ENOENT, and pin a permanent "cover not synced" badge
/// on the book detail sheet.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn stale_container_path_is_rebased_and_uploads_cleanly() {
    let db = setup_db_with_hub_config().await;
    let book_id = insert_book(&db, "El Aleph").await;

    // The file lives under the CURRENT covers dir, named `<book_id>.jpg`.
    let covers_dir = std::env::temp_dir().join(format!("bg_covers_{}", std::process::id()));
    std::fs::create_dir_all(&covers_dir).expect("create covers dir");
    let real = write_tiny_png_to_temp("stale");
    let current = covers_dir.join(format!("{book_id}.jpg"));
    std::fs::copy(real.path(), &current).expect("seed current cover");

    // ...while the DB still holds the path of a container that no longer exists.
    let stored = format!(
        "/var/mobile/Containers/Data/Application/DEAD-UUID/Library/Application Support/covers/{book_id}.jpg"
    );
    assert!(
        !std::path::Path::new(&stored).exists(),
        "the stored path must really be dead for this test to mean anything"
    );

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };

    Mock::given(method("POST"))
        .and(path_regex(r"^/api/directory/my-node/covers/[^/]+$"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&hub)
        .await;

    let svc = HubDirectoryService::new();
    let url = svc
        .process_local_cover_upload(&db, &book_id, Some(covers_dir.as_path()), &stored)
        .await;

    let _ = std::fs::remove_dir_all(&covers_dir);

    assert!(
        url.is_some(),
        "the cover file is on disk under the current container: the upload must succeed"
    );
    assert!(
        read_failure_flag(&db, &book_id).await.is_none(),
        "no warning badge may be raised for a cover that uploaded fine"
    );
    hub.verify().await;
}

/// The negative control for the test above: with no covers directory to
/// re-base onto (server-binary mode) the dead path is read as-is and fails,
/// which is the behaviour the app used to have on every custom cover.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_dead_path_without_a_covers_dir_still_flags_the_book() {
    let db = setup_db_with_hub_config().await;
    let book_id = insert_book(&db, "Les mouches 2").await;
    let stored = format!(
        "/var/mobile/Containers/Data/Application/DEAD-UUID/Library/Application Support/covers/{book_id}.jpg"
    );

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };

    let svc = HubDirectoryService::new();
    let url = svc
        .process_local_cover_upload(&db, &book_id, None, &stored)
        .await;

    assert!(url.is_none(), "an unreadable cover cannot be uploaded");
    assert!(
        read_failure_flag(&db, &book_id).await.is_some(),
        "a genuinely unreadable cover must still raise the badge"
    );
}

/// A `cover_url` carrying a relative segment must be refused before the file is
/// opened, and must never reach the hub.
///
/// The column is replicated raw across devices (ADR-011), so its value is not
/// necessarily something this device wrote: a compromised paired device can put
/// an arbitrary path there. The peer-facing endpoint already rejects `..`; this
/// pins the same guard on the upload side, which otherwise reads whatever the
/// column names whenever the basename does not match `<book_id>.jpg` and POSTs
/// the bytes to the hub.
///
/// The traversal target here is a REAL decodable image, so the pipeline would
/// happily read it and upload it if the guard were dropped: an unreadable
/// target would fail at the decode step and make this test pass for the wrong
/// reason.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_traversal_path_is_refused_before_any_read() {
    let db = setup_db_with_hub_config().await;
    let book_id = insert_book(&db, "Traversal").await;

    let real = write_tiny_png_to_temp("traversal");
    let dir = real.path().parent().expect("temp dir");
    let name = real.path().file_name().expect("file name");
    // `<tmp>/sub/../<file>` resolves to the very same readable PNG. The
    // intermediate directory has to exist: the kernel walks `..` through real
    // directories, it does not collapse the path lexically.
    let sub = dir.join(format!("bg_traversal_sub_{}", std::process::id()));
    std::fs::create_dir_all(&sub).expect("create intermediate dir");
    let traversal = sub.join("..").join(name);
    assert!(
        std::fs::read(&traversal).is_ok(),
        "the traversal target must really be readable, or the test proves nothing"
    );

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    // Deliberately no mock: the request log below is what proves the bytes
    // never left the device. `verify()` would pass trivially with nothing
    // mounted, and an unmatched request still gets a 404 the caller reports as
    // a plain failure, so neither would discriminate.

    let svc = HubDirectoryService::new();
    let url = svc
        .process_local_cover_upload(&db, &book_id, None, traversal.to_str().unwrap())
        .await;

    let _ = std::fs::remove_dir_all(&sub);

    let seen = hub.received_requests().await.unwrap_or_default();
    assert!(
        seen.is_empty(),
        "the path must be refused before any read or upload, got {} request(s)",
        seen.len()
    );
    assert!(
        url.is_none(),
        "a traversal path must never produce a hub URL"
    );
}

/// An absolute path that names a readable file OUTSIDE the covers directory
/// must never be opened, even though it contains no `..` segment at all.
///
/// This is the half of the class the `..` guard does not reach. `books.cover_url`
/// is replicated raw across devices (ADR-011), so a compromised paired device can
/// store `/etc/hosts` there: no relative segment, perfectly readable, and the
/// bytes would be POSTed to the hub for anyone following the library to fetch.
/// In app mode the stored value is therefore ignored entirely and the path is
/// derived from the book's own identity, the same way `services/cover_sync.rs`
/// builds `covers_dir/<uuid>.jpg`.
///
/// The decoy is a REAL decodable image, so the pipeline would read it, re-encode
/// it and upload it if the derivation were dropped. Pointing at a file that does
/// not decode would make this test pass at the decode step instead, proving
/// nothing about whether the read happened.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_absolute_path_outside_the_covers_dir_is_never_read() {
    let db = setup_db_with_hub_config().await;
    let book_id = insert_book(&db, "Outside").await;

    // An empty covers dir: this book has no legitimate local cover to upload.
    let covers_dir = std::env::temp_dir().join(format!("bg_covers_outside_{}", std::process::id()));
    std::fs::create_dir_all(&covers_dir).expect("create covers dir");
    assert!(
        !covers_dir.join(format!("{book_id}.jpg")).exists(),
        "the covers dir must hold no cover for this book, or the test proves nothing"
    );

    // The decoy stands in for any absolute path a paired device could plant.
    let decoy = write_tiny_png_to_temp("outside");
    let stored = decoy.path().to_str().expect("utf-8 temp path").to_owned();
    assert!(
        !stored.split(['/', '\\']).any(|seg| seg == ".."),
        "the decoy must carry no traversal segment: the `..` guard is not what is under test"
    );
    assert!(
        std::fs::read(&stored).is_ok(),
        "the decoy must really be readable, or the test proves nothing"
    );

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    // Deliberately no mock mounted: the request log is what proves the bytes
    // never left the device. `verify()` passes trivially with nothing mounted.

    let svc = HubDirectoryService::new();
    let url = svc
        .process_local_cover_upload(&db, &book_id, Some(covers_dir.as_path()), &stored)
        .await;

    let _ = std::fs::remove_dir_all(&covers_dir);

    let seen = hub.received_requests().await.unwrap_or_default();
    assert!(
        seen.is_empty(),
        "a file outside the covers dir must never be read or uploaded, got {} request(s)",
        seen.len()
    );
    assert!(
        url.is_none(),
        "a cover this device does not actually hold must not produce a hub URL"
    );
}

/// A cover already sent during this run is not sent again, and the caller still
/// gets its hub URL back.
///
/// The second half is the point, not a detail. The catalog builder starts every
/// local cover at `cover_url: None` and fills it FROM THE RETURN VALUE of this
/// call (`api/frb/hub_catalog.rs`), so a dedup that returned `None` on a hit
/// would push a catalog carrying no cover at all and every follower browsing
/// the library would see a placeholder. Skipping the upload has to be invisible
/// to the caller.
///
/// The test drives one service instance twice, which is what production does:
/// `hub_directory_svc()` is a process-wide `OnceLock` singleton.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_unchanged_cover_is_uploaded_once_and_its_url_replayed() {
    let db = setup_db_with_hub_config().await;
    let book_id = insert_book(&db, "Dedup").await;

    let covers_dir = std::env::temp_dir().join(format!("bg_covers_dedup_{}", std::process::id()));
    std::fs::create_dir_all(&covers_dir).expect("create covers dir");
    let stored = covers_dir.join(format!("{book_id}.jpg"));
    write_png_at(&stored, 64, 96);

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    Mock::given(method("POST"))
        .and(path_regex(r"^/api/directory/my-node/covers/[^/]+$"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&hub)
        .await;

    let svc = HubDirectoryService::new();
    let path = stored.to_str().expect("utf-8 path");
    let first = svc
        .process_local_cover_upload(&db, &book_id, Some(covers_dir.as_path()), path)
        .await;
    let second = svc
        .process_local_cover_upload(&db, &book_id, Some(covers_dir.as_path()), path)
        .await;

    let _ = std::fs::remove_dir_all(&covers_dir);

    assert!(first.is_some(), "the first upload must succeed");
    assert_eq!(
        second, first,
        "a cache hit must replay the same hub URL: the pushed catalog is built \
         from this value, and `None` here means followers see no cover"
    );
    assert_eq!(
        hub.received_requests().await.unwrap_or_default().len(),
        1,
        "an unchanged cover must reach the hub exactly once per run"
    );
}

/// The companion guard to the test above: dedup must not outlive the file it
/// describes. Replacing the photo has to send the new bytes.
///
/// This one passes vacuously before the dedup exists (nothing is ever skipped),
/// so it proves nothing on its own. It earns its keep afterwards, as the test
/// that fails if the cache never invalidates.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_replaced_cover_is_uploaded_again() {
    let db = setup_db_with_hub_config().await;
    let book_id = insert_book(&db, "Replaced").await;

    let covers_dir =
        std::env::temp_dir().join(format!("bg_covers_replaced_{}", std::process::id()));
    std::fs::create_dir_all(&covers_dir).expect("create covers dir");
    let stored = covers_dir.join(format!("{book_id}.jpg"));
    write_png_at(&stored, 64, 96);

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    Mock::given(method("POST"))
        .and(path_regex(r"^/api/directory/my-node/covers/[^/]+$"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&hub)
        .await;

    let svc = HubDirectoryService::new();
    let path = stored.to_str().expect("utf-8 path");
    svc.process_local_cover_upload(&db, &book_id, Some(covers_dir.as_path()), path)
        .await;

    // The reader picked a new photo: different dimensions, different length.
    write_png_at(&stored, 80, 120);
    let after = svc
        .process_local_cover_upload(&db, &book_id, Some(covers_dir.as_path()), path)
        .await;

    let _ = std::fs::remove_dir_all(&covers_dir);

    assert!(after.is_some(), "the replacement upload must succeed");
    assert_eq!(
        hub.received_requests().await.unwrap_or_default().len(),
        2,
        "a replaced photo must be sent again, not masked by a stale dedup entry"
    );
}

/// Purging the hub registration drops the remembered uploads.
///
/// The replayed URL carries the node id, and a purge is what precedes getting a
/// new one. Keeping the entries would hand followers URLs pointing at a node
/// that no longer owns the blobs, and no upload would ever correct it for the
/// rest of the run. `hub_directory_purge_config` calls this alongside the
/// failure-flag reset it already did.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn purging_the_registration_forgets_the_uploaded_covers() {
    let db = setup_db_with_hub_config().await;
    let book_id = insert_book(&db, "Purged").await;

    let covers_dir = std::env::temp_dir().join(format!("bg_covers_purged_{}", std::process::id()));
    std::fs::create_dir_all(&covers_dir).expect("create covers dir");
    let stored = covers_dir.join(format!("{book_id}.jpg"));
    write_png_at(&stored, 64, 96);

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    Mock::given(method("POST"))
        .and(path_regex(r"^/api/directory/my-node/covers/[^/]+$"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&hub)
        .await;

    let svc = HubDirectoryService::new();
    let path = stored.to_str().expect("utf-8 path");
    svc.process_local_cover_upload(&db, &book_id, Some(covers_dir.as_path()), path)
        .await;

    svc.forget_uploaded_covers();

    let after = svc
        .process_local_cover_upload(&db, &book_id, Some(covers_dir.as_path()), path)
        .await;

    let _ = std::fs::remove_dir_all(&covers_dir);

    assert!(after.is_some(), "the upload after a purge must succeed");
    assert_eq!(
        hub.received_requests().await.unwrap_or_default().len(),
        2,
        "a purge must not leave the cover masked by a remembered upload"
    );
}

/// A hub change invalidates the remembered upload, and a failure against the
/// new hub must not leave the old entry behind to mask the recovery.
///
/// Reachable, not theoretical: `api/peer/relay_config.rs` drops the directory
/// config whenever the relay's hub URL changes, mid-run, and the
/// re-registration that follows yields a different node id. The remembered URL
/// carries both, so it has to stop being trusted the moment the hub does not
/// match.
///
/// The tail is what the eviction protects. Once the hub comes back, a stale
/// entry would be replayed, the caller would skip clearing the failure flag it
/// believes a previous success already cleared, and the book would keep a
/// "cover not synced" badge for the rest of the run over a cover the hub holds.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_hub_change_invalidates_the_remembered_upload() {
    let db = setup_db_with_hub_config().await;
    let book_id = insert_book(&db, "Moved").await;

    let covers_dir = std::env::temp_dir().join(format!("bg_covers_moved_{}", std::process::id()));
    std::fs::create_dir_all(&covers_dir).expect("create covers dir");
    let stored = covers_dir.join(format!("{book_id}.jpg"));
    write_png_at(&stored, 64, 96);
    let path = stored.to_str().expect("utf-8 path").to_owned();

    let svc = HubDirectoryService::new();

    // The original hub accepts the cover, so it is remembered.
    let first_hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", first_hub.uri()) };
    Mock::given(method("POST"))
        .and(path_regex(r"^/api/directory/my-node/covers/[^/]+$"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&first_hub)
        .await;
    svc.process_local_cover_upload(&db, &book_id, Some(covers_dir.as_path()), &path)
        .await;
    assert!(
        read_failure_flag(&db, &book_id).await.is_none(),
        "the first upload must leave no warning badge"
    );

    // The relay is repointed at another hub, which refuses. The remembered URL
    // belongs to the old hub, so it must not be replayed here.
    let second_hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", second_hub.uri()) };
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&second_hub)
        .await;
    let refused = svc
        .process_local_cover_upload(&db, &book_id, Some(covers_dir.as_path()), &path)
        .await;
    assert!(
        refused.is_none(),
        "the new hub refused, so no URL may come back"
    );
    assert_eq!(
        second_hub
            .received_requests()
            .await
            .unwrap_or_default()
            .len(),
        1,
        "the cover must really be offered to the new hub, not replayed from cache"
    );
    assert!(
        read_failure_flag(&db, &book_id).await.is_some(),
        "a refused upload must raise the warning badge"
    );

    // Back on the original hub. The file never changed, so a surviving entry
    // would be replayed and the badge would never clear again.
    unsafe { std::env::set_var("HUB_URL", first_hub.uri()) };
    let recovered = svc
        .process_local_cover_upload(&db, &book_id, Some(covers_dir.as_path()), &path)
        .await;

    let _ = std::fs::remove_dir_all(&covers_dir);

    assert!(recovered.is_some(), "the recovery upload must succeed");
    assert!(
        read_failure_flag(&db, &book_id).await.is_none(),
        "the badge must clear on recovery: a stale cache entry would skip the \
         clearing and pin it for the rest of the run"
    );
}

/// A book whose cover file is simply not on this device must NOT be flagged,
/// and must clear a flag an earlier build left behind.
///
/// `books.cover_url` replicates across a user's devices, the file does not: the
/// cover lane carries it separately (ADR-046). A second device therefore holds
/// rows naming covers whose bytes have not arrived, and reading that absence as
/// an upload failure pinned a permanent "cover not synced" badge on books that
/// device never had the file for, with no possible way down: it can never
/// succeed at uploading bytes it does not have.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn absent_cover_bytes_neither_flag_nor_reach_the_hub() {
    let db = setup_db_with_hub_config().await;
    let book_id = insert_book(&db, "El Aleph").await;

    // An empty covers directory: the row claims a cover, the device has none.
    let covers_dir = std::env::temp_dir().join(format!("bg_cover_absent_{}", std::process::id()));
    std::fs::create_dir_all(&covers_dir).expect("create covers dir");

    // Seed the flag the way the previous build did on this exact absence.
    HubDirectoryService::mark_hub_cover_upload_failure(&db, &book_id).await;
    assert!(read_failure_flag(&db, &book_id).await.is_some());

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };

    let svc = HubDirectoryService::new();
    let url = svc
        .process_local_cover_upload(
            &db,
            &book_id,
            Some(covers_dir.as_path()),
            &format!("{book_id}.jpg"),
        )
        .await;

    let _ = std::fs::remove_dir_all(&covers_dir);

    assert!(url.is_none(), "there is nothing to advertise");
    assert!(
        read_failure_flag(&db, &book_id).await.is_none(),
        "an absence must not be reported as a failure, and must bring down a \
         flag raised for it by an earlier build"
    );
    assert_eq!(
        hub.received_requests().await.unwrap_or_default().len(),
        0,
        "nothing to send means nothing must be sent"
    );
}

// ── Covers encrypted for the readers of the catalog (ADR-077) ─────────

/// A registered library with one book, its cover file on disk and a fake hub
/// that accepts every cover upload.
struct CoverFixture {
    db: DatabaseConnection,
    book_id: String,
    covers_dir: PathBuf,
    stored: PathBuf,
    hub: MockServer,
}

impl CoverFixture {
    async fn new(tag: &str) -> Self {
        Self::with_upload_status(tag, 200).await
    }

    /// Same library, with a hub that answers `status` to every cover upload.
    async fn with_upload_status(tag: &str, status: u16) -> Self {
        Self::with_statuses(tag, status, 204).await
    }

    /// Same library, with the hub's answers to a cover upload and to a
    /// cover deletion.
    async fn with_statuses(tag: &str, upload: u16, deletion: u16) -> Self {
        let db = setup_db_with_hub_config().await;
        let book_id = insert_book(&db, tag).await;
        let covers_dir =
            std::env::temp_dir().join(format!("bg_covers_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&covers_dir).expect("create covers dir");
        let stored = covers_dir.join(format!("{book_id}.jpg"));
        write_png_at(&stored, 64, 96);

        let hub = MockServer::start().await;
        unsafe { std::env::set_var("HUB_URL", hub.uri()) };
        Mock::given(method("POST"))
            .and(path_regex(r"^/api/directory/my-node/covers/[^/]+$"))
            .respond_with(ResponseTemplate::new(upload))
            .mount(&hub)
            .await;
        Mock::given(method("DELETE"))
            .and(path_regex(r"^/api/directory/my-node/covers/[^/]+$"))
            .respond_with(ResponseTemplate::new(deletion))
            .mount(&hub)
            .await;
        Self {
            db,
            book_id,
            covers_dir,
            stored,
            hub,
        }
    }

    async fn send(&self, svc: &HubDirectoryService, mode: &CoverSendMode<'_>) -> Option<String> {
        svc.process_local_cover_upload_as(
            &self.db,
            &self.book_id,
            Some(self.covers_dir.as_path()),
            self.stored.to_str().expect("utf-8 path"),
            mode,
        )
        .await
    }

    /// What the catalog entry of the book can say after an upload attempt.
    async fn for_catalog(
        &self,
        svc: &HubDirectoryService,
        mode: &CoverSendMode<'_>,
    ) -> LocalCoverOutcome {
        svc.local_cover_for_catalog(
            &self.db,
            &self.book_id,
            Some(self.covers_dir.as_path()),
            self.stored.to_str().expect("utf-8 path"),
            mode,
        )
        .await
    }

    fn address(&self) -> String {
        format!(
            "{}/api/directory/my-node/covers/{}",
            self.hub.uri(),
            self.book_id
        )
    }

    /// Method of each request the hub received on the cover path, in order.
    async fn methods(&self) -> Vec<String> {
        self.hub
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.method.to_string())
            .collect()
    }

    /// Content type and body of each cover the hub received, in order.
    async fn received(&self) -> Vec<(String, Vec<u8>)> {
        self.hub
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| {
                let content_type = r
                    .headers
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                (content_type, r.body)
            })
            .collect()
    }
}

impl Drop for CoverFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.covers_dir);
    }
}

const JPEG_MAGIC: [u8; 3] = [0xff, 0xd8, 0xff];

/// The hub stores bytes it cannot open, and a reader that holds the catalog
/// key (from its wrap) gets back exactly the thumbnail a clear upload sends.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_encrypted_cover_is_not_a_jpeg_on_the_hub_and_a_reader_gets_the_image_back() {
    let fx = CoverFixture::new("Encrypted").await;
    let catalog_key = CatalogKey::generate();
    let cover_key = CoverKey::derive(&catalog_key).unwrap();

    let url = fx
        .send(
            &HubDirectoryService::new(),
            &CoverSendMode::Encrypted(&cover_key),
        )
        .await;
    // The reference: the same file sent in clear by another run.
    let clear_url = fx
        .send(&HubDirectoryService::new(), &CoverSendMode::Clear)
        .await;

    let received = fx.received().await;
    assert_eq!(received.len(), 2);
    let (blob_type, blob) = &received[0];
    let (jpeg_type, jpeg) = &received[1];
    assert_eq!(jpeg_type, "image/jpeg");
    assert!(jpeg.starts_with(&JPEG_MAGIC));

    assert_eq!(blob_type, "application/octet-stream");
    assert!(is_cover_blob(blob), "the hub must receive a BGK1 blob");
    assert!(!blob.starts_with(&JPEG_MAGIC));
    assert_eq!(blob.len(), jpeg.len() + 48);
    // The address of a cover does not say how it is stored.
    assert_eq!(
        url,
        Some(format!(
            "{}/api/directory/my-node/covers/{}",
            fx.hub.uri(),
            fx.book_id
        ))
    );
    assert_eq!(url, clear_url);

    // The reader rebuilds the catalog key from its wrap and derives the
    // cover key; the node id and the book id are those of the address.
    let readers_key = CoverKey::derive(&CatalogKey::from_parts(
        *catalog_key.key_id(),
        *catalog_key.export_secret(),
    ))
    .unwrap();
    assert_eq!(
        &readers_key.decrypt("my-node", &fx.book_id, blob).unwrap(),
        jpeg
    );
    assert_eq!(read_failure_flag(&fx.db, &fx.book_id).await, None);
}

/// ADR-077 D3: the remembered upload names the key it went out under. Under
/// the same key an unchanged cover is sent once; after a rotation it is sent
/// again, and the old key does not open the new blob.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn after_a_rotation_the_cover_is_sent_again_under_the_new_key() {
    let fx = CoverFixture::new("Rotated").await;
    let old_key = CoverKey::derive(&CatalogKey::generate()).unwrap();
    let new_key = CoverKey::derive(&CatalogKey::generate()).unwrap();
    let svc = HubDirectoryService::new();

    let first = fx.send(&svc, &CoverSendMode::Encrypted(&old_key)).await;
    let replayed = fx.send(&svc, &CoverSendMode::Encrypted(&old_key)).await;
    assert!(first.is_some());
    assert_eq!(replayed, first, "a hit replays the same address");
    assert_eq!(
        fx.received().await.len(),
        1,
        "under the same key an unchanged cover is sent once per run"
    );

    let after_rotation = fx.send(&svc, &CoverSendMode::Encrypted(&new_key)).await;
    assert_eq!(
        after_rotation, first,
        "a rotation does not change the address"
    );

    let received = fx.received().await;
    assert_eq!(
        received.len(),
        2,
        "a cover remembered under the old key must be sent again"
    );
    let blob = &received[1].1;
    assert!(new_key.decrypt("my-node", &fx.book_id, blob).is_ok());
    assert!(matches!(
        old_key.decrypt("my-node", &fx.book_id, blob),
        Err(CryptoError::KeyIdMismatch)
    ));

    // And the new key is remembered in turn.
    fx.send(&svc, &CoverSendMode::Encrypted(&new_key)).await;
    assert_eq!(fx.received().await.len(), 2);
}

/// ADR-077 D2, D4, D5: a change of mode inside one run sends the cover
/// again, in either direction.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_change_of_mode_within_one_run_sends_the_cover_again() {
    let fx = CoverFixture::new("ModeChange").await;
    let key = CoverKey::derive(&CatalogKey::generate()).unwrap();
    let svc = HubDirectoryService::new();

    fx.send(&svc, &CoverSendMode::Clear).await;
    fx.send(&svc, &CoverSendMode::Encrypted(&key)).await;
    fx.send(&svc, &CoverSendMode::Clear).await;
    fx.send(&svc, &CoverSendMode::Clear).await;

    let kinds: Vec<&str> = fx
        .received()
        .await
        .iter()
        .map(|(_, body)| {
            if is_cover_blob(body) {
                "encrypted"
            } else if body.starts_with(&JPEG_MAGIC) {
                "clear"
            } else {
                "other"
            }
        })
        .collect();
    assert_eq!(kinds, ["clear", "encrypted", "clear"]);
}

/// The entry point the existing callers use still sends a clear JPEG, and
/// shares its memory with the explicit clear mode.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_default_upload_is_clear_and_shares_the_clear_memory() {
    let fx = CoverFixture::new("DefaultClear").await;
    let svc = HubDirectoryService::new();

    svc.process_local_cover_upload(
        &fx.db,
        &fx.book_id,
        Some(fx.covers_dir.as_path()),
        fx.stored.to_str().expect("utf-8 path"),
    )
    .await;
    fx.send(&svc, &CoverSendMode::Clear).await;

    let received = fx.received().await;
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0, "image/jpeg");
    assert!(received[0].1.starts_with(&JPEG_MAGIC));
}

/// ADR-077 "a failed upload keeps the address": the catalog entry of a
/// cover that is on this device carries its hub address whether or not this
/// run's upload went through, in both modes. A reader then keeps what it
/// cached, or gets the hub's 404, instead of losing the address.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_failed_upload_keeps_the_address_for_the_catalog() {
    let fx = CoverFixture::with_upload_status("KeepsAddress", 500).await;
    let key = CoverKey::derive(&CatalogKey::generate()).unwrap();
    let svc = HubDirectoryService::new();

    let clear = fx.for_catalog(&svc, &CoverSendMode::Clear).await;
    assert_eq!(clear, LocalCoverOutcome::UploadFailed(fx.address()));
    assert_eq!(clear.clone().catalog_address(), Some(fx.address()));
    assert_eq!(clear.uploaded(), None, "the upload itself still failed");
    assert!(
        read_failure_flag(&fx.db, &fx.book_id).await.is_some(),
        "the failure stays shown on the book"
    );

    let encrypted = fx.for_catalog(&svc, &CoverSendMode::Encrypted(&key)).await;
    assert_eq!(encrypted, LocalCoverOutcome::UploadFailed(fx.address()));
    // Nothing was remembered: each attempt reached the hub.
    assert_eq!(fx.methods().await, ["POST", "POST"]);
}

/// The kept address is the very one a successful upload returns, so the
/// catalog does not change when the retry goes through.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_kept_address_is_the_one_a_successful_upload_returns() {
    let fx = CoverFixture::new("SameAddress").await;

    let sent = fx
        .for_catalog(&HubDirectoryService::new(), &CoverSendMode::Clear)
        .await;

    assert_eq!(sent, LocalCoverOutcome::OnHub(fx.address()));
    assert_eq!(sent.clone().catalog_address(), Some(fx.address()));
    assert_eq!(sent.uploaded(), Some(fx.address()));
}

/// No address without the file: an absent cover, a path that leads nowhere
/// and a refused path have nothing the hub could serve under this book.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_cover_that_is_not_on_this_device_gets_no_address() {
    let fx = CoverFixture::with_upload_status("NoAddress", 500).await;
    let svc = HubDirectoryService::new();

    // App mode, bytes not delivered yet.
    std::fs::remove_file(&fx.stored).expect("remove cover file");
    assert_eq!(
        fx.for_catalog(&svc, &CoverSendMode::Clear).await,
        LocalCoverOutcome::NoAddress
    );

    // Server mode: a stored path that leads nowhere, then a traversal.
    for stored in ["/nonexistent/bg/cover.jpg", "../../etc/hosts"] {
        let outcome = svc
            .local_cover_for_catalog(&fx.db, &fx.book_id, None, stored, &CoverSendMode::Clear)
            .await;
        assert_eq!(outcome, LocalCoverOutcome::NoAddress, "{stored}");
    }
    assert!(
        fx.methods().await.is_empty(),
        "nothing was read, nothing sent"
    );
}

/// ADR-077 D4: the hub's orphan cleaner keeps the cover of every book that
/// names a local cover, even when the file is gone, so a clear JPEG sent
/// before the catalog was encrypted would stay readable by anyone. In
/// encrypted mode the owner deletes that hub copy, once per run. A clear
/// push leaves it alone, as before.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn in_encrypted_mode_a_cover_whose_file_is_missing_is_deleted_from_the_hub() {
    let fx = CoverFixture::new("MissingDeleted").await;
    std::fs::remove_file(&fx.stored).expect("remove cover file");
    let key = CoverKey::derive(&CatalogKey::generate()).unwrap();
    let svc = HubDirectoryService::new();

    assert_eq!(
        fx.for_catalog(&svc, &CoverSendMode::Clear).await,
        LocalCoverOutcome::NoAddress
    );
    assert!(
        fx.methods().await.is_empty(),
        "a clear push deletes nothing"
    );

    for _ in 0..2 {
        assert_eq!(
            fx.for_catalog(&svc, &CoverSendMode::Encrypted(&key)).await,
            LocalCoverOutcome::NoAddress
        );
    }
    assert_eq!(
        fx.methods().await,
        ["DELETE"],
        "one deletion for the run, not one per push"
    );
    assert_eq!(
        read_failure_flag(&fx.db, &fx.book_id).await,
        None,
        "an absence is still not a failure"
    );
}

/// The memory of that deletion ends when the cover is uploaded again: a
/// file that came back and then went missing once more is deleted again.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_cover_that_came_back_and_left_again_is_deleted_again() {
    let fx = CoverFixture::new("MissingAgain").await;
    let key = CoverKey::derive(&CatalogKey::generate()).unwrap();
    let mode = CoverSendMode::Encrypted(&key);
    let svc = HubDirectoryService::new();

    std::fs::remove_file(&fx.stored).expect("remove cover file");
    fx.for_catalog(&svc, &mode).await;
    write_png_at(&fx.stored, 64, 96);
    assert_eq!(
        fx.for_catalog(&svc, &mode).await,
        LocalCoverOutcome::OnHub(fx.address())
    );
    std::fs::remove_file(&fx.stored).expect("remove cover file");
    fx.for_catalog(&svc, &mode).await;

    assert_eq!(fx.methods().await, ["DELETE", "POST", "DELETE"]);
}

/// A hub that fails one deletion is left alone for a while: a library with
/// hundreds of missing covers must not send, or wait for, one failing
/// request per cover at every push.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_failed_deletion_pauses_the_deletion_of_the_other_missing_covers() {
    let fx = CoverFixture::with_statuses("DeletionPause", 200, 500).await;
    std::fs::remove_file(&fx.stored).expect("remove cover file");
    let other_book = insert_book(&fx.db, "DeletionPause Two").await;
    let key = CoverKey::derive(&CatalogKey::generate()).unwrap();
    let mode = CoverSendMode::Encrypted(&key);
    let svc = HubDirectoryService::new();

    // Two pushes over two books whose cover file is missing.
    for _ in 0..2 {
        for book_id in [&fx.book_id, &other_book] {
            let outcome = svc
                .local_cover_for_catalog(
                    &fx.db,
                    book_id,
                    Some(fx.covers_dir.as_path()),
                    &format!("{book_id}.jpg"),
                    &mode,
                )
                .await;
            assert_eq!(outcome, LocalCoverOutcome::NoAddress);
        }
    }

    assert_eq!(
        fx.methods().await,
        ["DELETE"],
        "after one failed deletion the others wait"
    );
}
