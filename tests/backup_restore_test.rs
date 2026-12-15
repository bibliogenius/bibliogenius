//! Integration tests for the `.bgbackup` reader / restore pipeline
//! (`api::backup::restore_backup` and friends).
//!
//! Covers the acceptance criteria from the reader ticket and ADR-037 §5:
//! manifest preview without unlocking, HMAC verification (positive +
//! negative), Replace happy path, identity opt-in/out, Merge whitelist,
//! schema version checks, format_version sanity, cover wipe vs. additive,
//! rollback GC, and rollback restoration.
//!
//! Heavy crypto (Argon2id) keeps each test in the seconds range; the corpus
//! stays minimal (1-3 books) to keep the suite acceptable.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rust_lib_app::api::backup::{
    self, BackupError, ENTRY_MANIFEST, ManifestSummary, RestoreMode, UnlockKind,
    list_available_rollbacks, purge_expired_rollbacks, read_manifest, restore_backup,
    restore_from_rollback, verify_signature, write_backup,
};
use rust_lib_app::db;
use rust_lib_app::models::book;
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseConnection, EntityTrait, PaginatorTrait, Set,
    Statement,
};
use tempfile::TempDir;

const TEST_LIBRARY_UUID: &str = "550e8400-e29b-41d4-a716-446655440000";
const TEST_SECRET: &[u8] = b"correct horse battery staple";
const TEST_PREFS: &str = r#"{"themeStyle":"dark","languageCode":"fr","country":"FR"}"#;

// -----------------------------------------------------------------------------
// Fixture helpers
// -----------------------------------------------------------------------------

async fn open_db(path: &Path) -> DatabaseConnection {
    let _plain = plain_connections();
    let url = format!("sqlite://{}?mode=rwc", path.display());
    db::init_db(&url).await.expect("init_db")
}

/// On the static build, the first test to open a signed-in library registers
/// cr-sqlite for the whole test process. The plain connections of the tests
/// must not inherit it: they would write cr-sqlite's own tables into the
/// database under test, and would need `crsql_finalize()` before closing.
#[cfg(feature = "crsqlite-static")]
fn plain_connections() -> rust_lib_app::infrastructure::crsqlite_static::Suspension {
    rust_lib_app::infrastructure::crsqlite_static::suspend()
}

/// Nothing to keep off: without the static build, cr-sqlite is loaded only
/// on the connections that ask for it.
#[cfg(not(feature = "crsqlite-static"))]
fn plain_connections() -> NothingRegistered {
    NothingRegistered
}

#[cfg(not(feature = "crsqlite-static"))]
struct NothingRegistered;

/// That registration is process-wide, and the tests share one process: a
/// test that opens a signed-in library needs it in force, so it must not run
/// while another test's restore has it suspended.
static CR_SQLITE_REGISTRATION: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// For a test that never needs cr-sqlite: every connection it opens is a
/// plain one, those a pool opens later included.
async fn cr_sqlite_registration_shared() -> impl Sized {
    let lock = CR_SQLITE_REGISTRATION.read().await;
    // In this order: the suspension must end before the lock is released.
    (plain_connections(), lock)
}

/// For a test that opens a signed-in library. Nothing is suspended for it:
/// the registration stays as the product left it, which is what the tests of
/// a process that started signed in look at.
#[cfg(feature = "account_sync")]
async fn cr_sqlite_registration_exclusive() -> tokio::sync::RwLockWriteGuard<'static, ()> {
    CR_SQLITE_REGISTRATION.write().await
}

async fn seed_book(db: &DatabaseConnection, title: &str) -> String {
    let now = chrono::Utc::now().to_rfc3339();
    let m = book::ActiveModel {
        title: Set(title.to_string()),
        reading_status: Set("to_read".to_string()),
        owned: Set(true),
        private: Set(false),
        created_at: Set(now.clone()),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("seed book");
    m.id
}

/// Insert a synthetic identity row so Replace + restore_identity = false has
/// something to delete (otherwise we cannot tell the wipe ran).
async fn seed_crypto_keys(db: &DatabaseConnection) {
    db.execute(Statement::from_sql_and_values(
        db.get_database_backend(),
        "INSERT INTO crypto_keys (user_id, key_type, public_key, encrypted_secret, salt) \
         VALUES (0, 'ed25519', X'00', X'01', X'02'), (0, 'catalog', X'00', X'01', X'02')",
        [],
    ))
    .await
    .expect("seed crypto_keys rows");
}

/// Live (not revoked) rows of one key type.
async fn count_live_keys(db: &DatabaseConnection, key_type: &str) -> i64 {
    db.query_one(Statement::from_sql_and_values(
        db.get_database_backend(),
        "SELECT COUNT(*) AS n FROM crypto_keys WHERE user_id = 0 AND key_type = ? AND revoked_at IS NULL",
        [key_type.into()],
    ))
    .await
    .expect("count live keys")
    .and_then(|r| r.try_get::<i64>("", "n").ok())
    .unwrap_or(0)
}

async fn count_crypto_keys(db: &DatabaseConnection) -> i64 {
    let row = db
        .query_one(Statement::from_string(
            db.get_database_backend(),
            "SELECT COUNT(*) AS n FROM crypto_keys WHERE user_id = 0",
        ))
        .await
        .expect("count crypto_keys")
        .expect("at least one row");
    row.try_get::<i64>("", "n").unwrap()
}

/// Build a fixture archive in `tmp` and return its path. Source DB stays
/// closed so subsequent tests can re-open the same file if needed.
async fn make_test_archive(
    tmp: &TempDir,
    name: &str,
    secret: &[u8],
    library_uuid: &str,
    include_identity: Option<([u8; 32], [u8; 32])>,
    extra_books: &[&str],
) -> PathBuf {
    let source_path = tmp.path().join(format!("{name}-source.sqlite"));
    let db = open_db(&source_path).await;
    seed_book(&db, "Martin Eden").await;
    for t in extra_books {
        seed_book(&db, t).await;
    }
    if include_identity.is_none() {
        seed_crypto_keys(&db).await;
    }

    let archive = tmp.path().join(format!("{name}.bgbackup"));
    let cover_dir = tmp.path().join(format!("{name}-covers-src"));
    std::fs::create_dir_all(&cover_dir).unwrap();

    write_backup(
        &db,
        &archive,
        secret,
        UnlockKind::Passphrase,
        library_uuid,
        include_identity,
        TEST_PREFS,
        &cover_dir,
    )
    .await
    .expect("write_backup");

    db.close().await.unwrap();
    archive
}

/// Open a connection on `db_path`, return it. Caller closes when done. Used
/// by tests that want to inspect the live DB after a restore.
async fn open_existing(path: &Path) -> DatabaseConnection {
    let _plain = plain_connections();
    let url = format!("sqlite://{}?mode=rwc", path.display());
    sea_orm::Database::connect(&url).await.expect("connect")
}

/// Initialize a clean live DB at `path`, then close the connection so the
/// reader can rename the file freely.
async fn make_live_db(path: &Path) -> DatabaseConnection {
    open_db(path).await
}

/// Patch a single entry inside an existing zip archive. Used to fabricate
/// "schema_version too new" and "format_version unknown" archives without
/// re-running the writer.
fn rewrite_zip_entry(archive: &Path, entry_name: &str, new_bytes: &[u8]) {
    let bytes = std::fs::read(archive).unwrap();
    let mut zin = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    let mut out = std::io::Cursor::new(Vec::new());
    {
        let mut zout = zip::ZipWriter::new(&mut out);
        for i in 0..zin.len() {
            let mut entry = zin.by_index(i).unwrap();
            let name = entry.name().to_string();
            let opts =
                zip::write::SimpleFileOptions::default().compression_method(entry.compression());
            zout.start_file(&name, opts).unwrap();
            if name == entry_name {
                zout.write_all(new_bytes).unwrap();
            } else {
                let mut buf = Vec::with_capacity(entry.size() as usize);
                entry.read_to_end(&mut buf).unwrap();
                zout.write_all(&buf).unwrap();
            }
        }
        zout.finish().unwrap();
    }
    std::fs::write(archive, out.into_inner()).unwrap();
}

// -----------------------------------------------------------------------------
// read_manifest / verify_signature
// -----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn read_manifest_returns_summary_without_secret() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "rm", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;
    // No secret passed; this MUST succeed.
    let manifest = read_manifest(&archive).expect("read_manifest");
    assert_eq!(manifest.format_version, "1");
    assert_eq!(manifest.library_uuid, TEST_LIBRARY_UUID);
    assert_eq!(manifest.unlock_kind, UnlockKind::Passphrase);
    assert_eq!(manifest.counts.books, 1);
    assert!(!manifest.identity_included);
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_signature_ok_with_correct_secret() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "vs", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;
    verify_signature(&archive, TEST_SECRET).expect("must verify");
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_signature_bad_signature_for_wrong_secret() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "vsw", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;
    let err = verify_signature(&archive, b"not the right secret").expect_err("must fail");
    assert!(
        matches!(err, BackupError::BadSignature),
        "expected BadSignature, got {err:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_signature_bad_signature_for_mutated_archive() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "vsm", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;
    // Flip a single byte inside the encrypted db.sqlite entry. The HMAC is
    // computed over the encrypted bytes so this MUST fail.
    let bytes = std::fs::read(&archive).unwrap();
    let mut zin = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    let mut db_bytes = Vec::new();
    zin.by_name("db.sqlite")
        .unwrap()
        .read_to_end(&mut db_bytes)
        .unwrap();
    db_bytes[40] ^= 0x01;
    rewrite_zip_entry(&archive, "db.sqlite", &db_bytes);
    let err = verify_signature(&archive, TEST_SECRET).expect_err("must fail");
    assert!(
        matches!(err, BackupError::BadSignature | BackupError::Crypto(_)),
        "expected BadSignature, got {err:?}"
    );
}

// -----------------------------------------------------------------------------
// Replace mode
// -----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn replace_round_trip_keeps_books_and_creates_rollback() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(
        &tmp,
        "rep",
        TEST_SECRET,
        TEST_LIBRARY_UUID,
        None,
        &["Of Mice and Men", "The Sun Also Rises"],
    )
    .await;

    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    seed_book(&live, "Pre-existing book on the live device").await;
    live.close().await.unwrap();

    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();
    // Pre-existing local cover that should be wiped by Replace.
    std::fs::write(cover_dir.join("stale.png"), b"stale-bytes").unwrap();

    let summary = restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Replace,
        false,
        None,
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect("restore");

    assert_eq!(summary.mode, RestoreMode::Replace);
    assert_eq!(
        summary.books_after, 3,
        "archive's 3 books, not the pre-existing one"
    );
    assert!(summary.rollback_path.is_some());
    assert!(!summary.identity_restored);
    assert!(
        !summary.same_device,
        "no local UUID passed -> cross-device path"
    );
    assert_eq!(summary.restored_library_uuid, None);

    // Rollback file actually exists on disk.
    let rollback = PathBuf::from(summary.rollback_path.as_ref().unwrap());
    assert!(rollback.is_file(), "rollback file must exist");

    // Cover dir was wiped of pre-existing files.
    assert!(
        !cover_dir.join("stale.png").exists(),
        "Replace must wipe pre-existing local covers"
    );

    // Counts in the live DB match the archive.
    let live_after = open_existing(&live_db_path).await;
    let books_in_live = book::Entity::find().count(&live_after).await.unwrap();
    assert_eq!(books_in_live, 3);
    live_after.close().await.unwrap();
}

/// Archives written before the export dialog grew a passphrase-length floor
/// were unlocked by secrets as short as a single character. The floor is a
/// WRITE-side guard only: the reader must keep accepting those archives
/// forever, otherwise the update makes existing backups unrecoverable.
#[tokio::test(flavor = "multi_thread")]
async fn restore_accepts_a_legacy_short_secret() {
    let _registration = cr_sqlite_registration_shared().await;
    const SHORT_SECRET: &[u8] = b"a";

    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(
        &tmp,
        "short",
        SHORT_SECRET,
        TEST_LIBRARY_UUID,
        None,
        &["Of Mice and Men"],
    )
    .await;

    // The manifest preview and the signature check must both accept it.
    read_manifest(&archive).expect("read_manifest");
    verify_signature(&archive, SHORT_SECRET).expect("a one-character secret must still verify");

    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    live.close().await.unwrap();
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    let summary = restore_backup(
        &archive,
        SHORT_SECRET,
        RestoreMode::Replace,
        false,
        None,
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect("a short secret must not block the restore path");

    assert_eq!(summary.books_after, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn replace_with_identity_repopulates_crypto_keys() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let identity = ([7u8; 32], [11u8; 32]);
    let archive = make_test_archive(
        &tmp,
        "id",
        TEST_SECRET,
        TEST_LIBRARY_UUID,
        Some(identity),
        &[],
    )
    .await;

    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    live.close().await.unwrap();

    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    let summary = restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Replace,
        true,
        None,
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect("restore");

    assert!(summary.identity_restored);
    assert_eq!(
        summary.restored_library_uuid.as_deref(),
        Some(TEST_LIBRARY_UUID)
    );

    let live_after = open_existing(&live_db_path).await;
    let n = count_crypto_keys(&live_after).await;
    assert_eq!(n, 2, "ed25519 + x25519 rows after identity restore");
    live_after.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn replace_without_identity_clears_crypto_keys() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    // Backup has no identity.bin; it still carries a (synthetic) crypto_keys
    // row in its db.sqlite (seeded inside `make_test_archive` when
    // include_identity is None). After Replace + restore_identity=false the
    // restored DB must end up with crypto_keys cleared so the next launch
    // generates a fresh identity.
    let archive = make_test_archive(&tmp, "noid", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;
    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    live.close().await.unwrap();
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    let summary = restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Replace,
        false,
        None,
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect("restore");
    assert!(!summary.identity_restored);
    assert_eq!(summary.restored_library_uuid, None);

    let live_after = open_existing(&live_db_path).await;
    let n = count_crypto_keys(&live_after).await;
    assert_eq!(
        n, 0,
        "crypto_keys must be cleared after Replace + no identity"
    );
    live_after.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn replace_same_device_preserves_crypto_keys() {
    let _registration = cr_sqlite_registration_shared().await;
    // Regression: ADR-037 §5 same-device path. The user restores an
    // auto-backup produced by THIS device; identity_included is false but
    // the local library_uuid still matches the manifest. Wiping crypto_keys
    // would gratuitously reset the device's working identity and trigger
    // the post-restore "Vérification de sécurité" recovery dialog. The
    // fix: when caller passes the matching local UUID, keep crypto_keys
    // and signal "keep" via library_uuid_action so the Flutter caller
    // does not touch its own storage either.
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(
        &tmp,
        "same-device",
        TEST_SECRET,
        TEST_LIBRARY_UUID,
        None,
        &[],
    )
    .await;
    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    live.close().await.unwrap();
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    let summary = restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Replace,
        false,
        Some(TEST_LIBRARY_UUID.to_string()),
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect("restore");

    assert!(
        summary.same_device,
        "matching local UUID should be detected as same-device"
    );
    assert!(!summary.identity_restored);
    assert_eq!(summary.restored_library_uuid, None);

    let live_after = open_existing(&live_db_path).await;
    let n = count_crypto_keys(&live_after).await;
    assert!(
        n > 0,
        "same-device Replace must preserve the archive's crypto_keys row \
         instead of wiping it ({n} rows kept)"
    );
    assert_eq!(
        count_live_keys(&live_after, "ed25519").await,
        1,
        "the identity row stays live"
    );
    // The archive's catalog version is older than what readers have seen:
    // the catalog key is retired so the next push starts a new history.
    assert_eq!(
        count_live_keys(&live_after, "catalog").await,
        0,
        "same-device Replace must retire the archive's catalog key (ADR-072)"
    );
    live_after.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn replace_cross_device_uuid_mismatch_still_clears() {
    let _registration = cr_sqlite_registration_shared().await;
    // Belt-and-suspenders for the same-device fix: passing a local UUID
    // that does not match the archive's must keep the legacy clear path.
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "cross", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;
    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    live.close().await.unwrap();
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    let summary = restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Replace,
        false,
        Some("00000000-0000-0000-0000-deadbeefdead".to_string()),
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect("restore");

    assert!(
        !summary.same_device,
        "different local UUID must NOT be flagged as same-device"
    );
    let live_after = open_existing(&live_db_path).await;
    let n = count_crypto_keys(&live_after).await;
    assert_eq!(
        n, 0,
        "cross-device Replace must still wipe crypto_keys (legacy path)"
    );
    live_after.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn replace_blank_local_uuid_is_not_same_device() {
    let _registration = cr_sqlite_registration_shared().await;
    // ADR-042 §13.3: an absent / blank local library_uuid must NEVER be read as
    // a same-device match. The wizard now passes the device's peeked uuid
    // read-only (auth.peekLibraryUuid), so a transiently-dark store surfaces a
    // blank value here instead of a freshly minted junk uuid. A blank value is
    // normalized to "absent": it must behave exactly like `None`, i.e. NOT
    // same-device (clean-install clear path), never a false same-device that
    // would silently preserve a foreign identity.
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "blank", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;
    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    live.close().await.unwrap();
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    let summary = restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Replace,
        false,
        // Whitespace-only: normalized to "absent", must behave like `None`.
        Some("   ".to_string()),
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect("restore");

    assert!(
        !summary.same_device,
        "blank local uuid must not be flagged as same-device"
    );
    let live_after = open_existing(&live_db_path).await;
    let n = count_crypto_keys(&live_after).await;
    assert_eq!(
        n, 0,
        "blank local uuid must clear crypto_keys like an absent uuid"
    );
    live_after.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn replace_returns_bad_signature_for_wrong_secret() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "wrong", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;
    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    live.close().await.unwrap();
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    let err = restore_backup(
        &archive,
        b"definitely wrong",
        RestoreMode::Replace,
        false,
        None,
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect_err("must fail");
    assert!(
        matches!(err, BackupError::BadSignature),
        "expected BadSignature, got {err:?}"
    );
    // Live DB must still exist at its original path (pre-check failure
    // never touches the disk swap).
    assert!(live_db_path.is_file(), "live DB must remain at db_path");
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_too_new_returns_clear_error() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "stn", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;

    // Patch the manifest to claim a schema_version far in the future.
    let bytes = std::fs::read(&archive).unwrap();
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    let mut manifest_bytes = Vec::new();
    zip.by_name(ENTRY_MANIFEST)
        .unwrap()
        .read_to_end(&mut manifest_bytes)
        .unwrap();
    let mut manifest: ManifestSummary = serde_json::from_slice(&manifest_bytes).unwrap();
    manifest.schema_version = 9_999;
    let new_manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    rewrite_zip_entry(&archive, ENTRY_MANIFEST, &new_manifest_bytes);

    // Pre-checks must reject this BEFORE asking for the secret to validate.
    // The HMAC check will fail too because we mutated the manifest, but the
    // schema check runs first inside `restore_backup_inner`.
    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    live.close().await.unwrap();
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    let err = restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Replace,
        false,
        None,
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect_err("must fail");
    assert!(
        matches!(err, BackupError::SchemaTooNew { archive: 9_999, .. }),
        "expected SchemaTooNew, got {err:?}"
    );
    assert!(live_db_path.is_file(), "live DB must remain intact");
}

#[tokio::test(flavor = "multi_thread")]
async fn format_version_unknown_returns_clear_error() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "fv", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;

    let bytes = std::fs::read(&archive).unwrap();
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    let mut manifest_bytes = Vec::new();
    zip.by_name(ENTRY_MANIFEST)
        .unwrap()
        .read_to_end(&mut manifest_bytes)
        .unwrap();
    let mut manifest: ManifestSummary = serde_json::from_slice(&manifest_bytes).unwrap();
    manifest.format_version = "2".to_string();
    let new_manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    rewrite_zip_entry(&archive, ENTRY_MANIFEST, &new_manifest_bytes);

    let err = read_manifest(&archive).expect_err("must fail");
    assert!(
        matches!(err, BackupError::FormatVersionUnknown(ref v) if v == "2"),
        "expected FormatVersionUnknown(\"2\"), got {err:?}"
    );
}

// -----------------------------------------------------------------------------
// Merge mode
// -----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn merge_does_not_touch_crypto_keys_or_existing_books() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(
        &tmp,
        "mrg",
        TEST_SECRET,
        TEST_LIBRARY_UUID,
        None,
        &["Archive Book"],
    )
    .await;

    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    seed_book(&live, "Live Existing Book").await;
    seed_crypto_keys(&live).await;
    let crypto_before = count_crypto_keys(&live).await;
    let books_before = book::Entity::find().count(&live).await.unwrap();
    live.close().await.unwrap();

    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();
    std::fs::write(cover_dir.join("preserved.png"), b"keep me").unwrap();

    let summary = restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Merge,
        false,
        None,
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect("merge restore");

    assert_eq!(summary.mode, RestoreMode::Merge);
    assert!(
        summary.rollback_path.is_none(),
        "Merge does not create rollback"
    );
    assert_eq!(
        summary.restored_library_uuid, None,
        "Merge keeps existing UUID"
    );

    let live_after = open_existing(&live_db_path).await;
    let books_after = book::Entity::find().count(&live_after).await.unwrap();
    // import_data_upsert reuses primary keys, so archive books with the
    // same id as live books overwrite them. The acceptance criterion is
    // "archive books are present after merge"; live-only IDs that don't
    // collide also stay. With our minimal fixture (live id=1, archive
    // id=1+2) the upsert ends with 2 rows; we assert the archive content
    // is fully represented.
    assert!(
        books_after >= 2,
        "Merge must include all archive books (got {books_before} live -> {books_after} after merge)"
    );
    let crypto_after = count_crypto_keys(&live_after).await;
    assert_eq!(
        crypto_after, crypto_before,
        "Merge must NOT touch crypto_keys"
    );
    live_after.close().await.unwrap();

    // Pre-existing local cover preserved.
    assert!(
        cover_dir.join("preserved.png").exists(),
        "Merge must preserve existing covers"
    );
}

// -----------------------------------------------------------------------------
// Rollback GC and restore_from_rollback
// -----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn purge_expired_rollbacks_keeps_recent_and_drops_old() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let live = tmp.path().join("bibliogenius.db");
    std::fs::write(&live, b"live").unwrap();

    // Recent rollback (1 minute ago) and an old one (>24h ago).
    let now = chrono::Utc::now();
    let recent = format_ts(now - chrono::Duration::minutes(1));
    let old = format_ts(now - chrono::Duration::hours(48));
    let recent_path = tmp
        .path()
        .join(format!("bibliogenius.db.rollback-{recent}"));
    let old_path = tmp.path().join(format!("bibliogenius.db.rollback-{old}"));
    std::fs::write(&recent_path, b"recent").unwrap();
    std::fs::write(&old_path, b"old").unwrap();

    purge_expired_rollbacks(&live);

    assert!(recent_path.is_file(), "recent rollback must be kept");
    assert!(!old_path.is_file(), "expired rollback must be purged");
}

#[tokio::test(flavor = "multi_thread")]
async fn list_available_rollbacks_returns_recent() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let live = tmp.path().join("bibliogenius.db");
    std::fs::write(&live, b"live").unwrap();
    let now = chrono::Utc::now();
    let recent = format_ts(now - chrono::Duration::hours(2));
    let recent_path = tmp
        .path()
        .join(format!("bibliogenius.db.rollback-{recent}"));
    std::fs::write(&recent_path, b"recent body").unwrap();

    let infos = list_available_rollbacks(&live);
    assert_eq!(infos.len(), 1);
    let info = &infos[0];
    assert_eq!(info.path, recent_path.to_string_lossy());
    assert!(info.age_seconds >= 2 * 3600 - 60); // tolerate some clock drift
    assert!(info.size_bytes > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn restore_from_rollback_swaps_back_and_creates_replaced_sibling() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let live = tmp.path().join("bibliogenius.db");
    let new_live = make_live_db(&live).await;
    seed_book(&new_live, "Restored from an archive").await;
    seed_book(&new_live, "Restored too").await;
    new_live.close().await.unwrap();

    // Pretend a previous Replace deposited this rollback file.
    let stamp = format_ts(chrono::Utc::now() - chrono::Duration::minutes(5));
    let rollback = tmp.path().join(format!("bibliogenius.db.rollback-{stamp}"));
    let previous = make_live_db(&rollback).await;
    seed_book(&previous, "Library before the restore").await;
    previous.close().await.unwrap();

    restore_from_rollback(&rollback, &live)
        .await
        .expect("rollback restore");

    // Live now holds the previous library.
    let db = open_existing(&live).await;
    assert_eq!(book::Entity::find().count(&db).await.unwrap(), 1);
    db.close().await.unwrap();
    // The previously-current "new" live got moved out as a `.replaced-<ts>`.
    let entries: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("bibliogenius.db.replaced-"))
        .collect();
    assert_eq!(entries.len(), 1, "exactly one .replaced-<ts> sibling");
}

fn format_ts(t: chrono::DateTime<chrono::Utc>) -> String {
    t.format("%Y%m%dT%H%M%SZ").to_string()
}

// -----------------------------------------------------------------------------
// Tail: cheap structural checks
// -----------------------------------------------------------------------------

#[test]
fn rollback_ttl_is_24_hours() {
    // Sanity: ADR-037 §5 anchors the TTL at 24h.
    assert_eq!(
        Duration::from_secs(backup::ROLLBACK_TTL_SECONDS as u64),
        Duration::from_secs(24 * 3600)
    );
}

// -----------------------------------------------------------------------------
// Restore and the account (ADR-042 §14, ADR-044)
//
// A backup is a full copy of the database: it carries the account session, the
// cr-sqlite clocks and the replicated tables. Putting it back on a device that
// is signed in rewinds that device's clock under the floors its peers hold, and
// its later changes are discarded by them without a trace. A merge writes
// into replicated tables through a connection they refuse. So every restore
// is refused while the device is signed in, and the database a Replace or a
// rollback puts in place always comes out signed out.
// -----------------------------------------------------------------------------

/// Mark `db` as signed in to an account. The trousseau is never opened by the
/// restore pipeline, so its bytes are placeholders.
async fn seed_account_session(db: &DatabaseConnection) {
    db.execute(Statement::from_string(
        db.get_database_backend(),
        "INSERT INTO account_session (id, account_id, email, device_id, encrypted_bundle, salt) \
         VALUES (0, 'acct-1', 'reader@example.org', 'device-a', x'00', x'00')"
            .to_owned(),
    ))
    .await
    .expect("seed account session");
}

async fn has_account_session(db: &DatabaseConnection) -> bool {
    db.query_one(Statement::from_string(
        db.get_database_backend(),
        "SELECT 1 FROM account_session WHERE id = 0".to_owned(),
    ))
    .await
    .unwrap()
    .is_some()
}

async fn count_rows(db: &DatabaseConnection, table: &str) -> i64 {
    db.query_one(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT COUNT(*) AS n FROM {table}"),
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get::<i64>("", "n")
    .unwrap()
}

/// A library signed in to an account, as it is after the restart that follows
/// an enrollment: session stored, replicated tables promoted to CRRs. Retire
/// the connection with `finalize_and_close`.
#[cfg(feature = "account_sync")]
async fn open_signed_in_db(path: &Path) -> DatabaseConnection {
    let plain = open_db(path).await;
    seed_crypto_keys(&plain).await;
    seed_account_session(&plain).await;
    plain.close().await.unwrap();
    // The session row flips the next open into sync mode.
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let db = db::init_db_account_sync(&url)
        .await
        .expect("open in sync mode");
    assert!(
        rust_lib_app::infrastructure::crsqlite_crr::crrs_present(&db)
            .await
            .unwrap()
    );
    db
}

/// A library that was opened signed in, then signed out, as a device that
/// started signed in leaves it. On the static build cr-sqlite stays registered
/// for the whole process from then on, sign-out included.
#[cfg(all(feature = "account_sync", feature = "crsqlite-static"))]
async fn make_live_db_signed_out_after_a_signed_in_start(path: &Path) {
    use rust_lib_app::infrastructure::crsqlite_crr::{finalize_and_close, teardown_crrs};

    let live = open_signed_in_db(path).await;
    teardown_crrs(&live).await.unwrap();
    rust_lib_app::services::account_session_service::clear(&live)
        .await
        .unwrap();
    finalize_and_close(live).await.unwrap();
}

#[cfg(all(feature = "account_sync", feature = "crsqlite-static"))]
async fn count_cr_sqlite_tables(path: &Path) -> i64 {
    let db = open_existing(path).await;
    let n = count_rows(&db, "sqlite_master WHERE name LIKE 'crsql%'").await;
    db.close().await.unwrap();
    n
}

/// The connections a restore opens must be plain ones even in a process that
/// has cr-sqlite registered: loaded on them, it writes its own tables into
/// the restored library.
#[cfg(all(feature = "account_sync", feature = "crsqlite-static"))]
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_in_a_process_that_started_signed_in_opens_plain_connections() {
    let _registration = cr_sqlite_registration_exclusive().await;

    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "plain", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;
    let live_db_path = tmp.path().join("live.sqlite");
    make_live_db_signed_out_after_a_signed_in_start(&live_db_path).await;
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Replace,
        false,
        Some(TEST_LIBRARY_UUID.to_string()),
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect("replace");

    assert_eq!(
        count_cr_sqlite_tables(&live_db_path).await,
        0,
        "cr-sqlite must not be loaded on the connections of a restore"
    );
}

/// Same process, a merge: it reads the archive on a read-only connection,
/// which cr-sqlite cannot load on at all.
#[cfg(all(feature = "account_sync", feature = "crsqlite-static"))]
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_in_a_process_that_started_signed_in_goes_through() {
    let _registration = cr_sqlite_registration_exclusive().await;

    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "merge", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;
    let live_db_path = tmp.path().join("live.sqlite");
    make_live_db_signed_out_after_a_signed_in_start(&live_db_path).await;
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Merge,
        false,
        Some(TEST_LIBRARY_UUID.to_string()),
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect("merge");

    let db = open_existing(&live_db_path).await;
    assert_eq!(book::Entity::find().count(&db).await.unwrap(), 1);
    db.close().await.unwrap();
}

/// Same process, a rollback: the file put back must not receive cr-sqlite's
/// tables from the connections that inspect it.
#[cfg(all(feature = "account_sync", feature = "crsqlite-static"))]
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_in_a_process_that_started_signed_in_opens_plain_connections() {
    let _registration = cr_sqlite_registration_exclusive().await;

    let tmp = TempDir::new().unwrap();
    let live_db_path = tmp.path().join("bibliogenius.db");
    make_live_db_signed_out_after_a_signed_in_start(&live_db_path).await;
    let rollback = tmp.path().join("bibliogenius.db.rollback-20260101T000000Z");
    let previous = make_live_db(&rollback).await;
    seed_book(&previous, "Martin Eden").await;
    previous.close().await.unwrap();

    restore_from_rollback(&rollback, &live_db_path)
        .await
        .expect("rollback restore");

    assert_eq!(
        count_cr_sqlite_tables(&live_db_path).await,
        0,
        "cr-sqlite must not be loaded on the connections of a rollback"
    );
}

fn siblings_with_prefix(dir: &Path, prefix: &str) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(prefix))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn replace_is_refused_while_signed_in() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "guard", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;

    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    seed_book(&live, "Kept on the live device").await;
    seed_account_session(&live).await;
    live.close().await.unwrap();

    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();
    std::fs::write(cover_dir.join("kept.png"), b"kept-bytes").unwrap();

    let err = restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Replace,
        false,
        Some(TEST_LIBRARY_UUID.to_string()),
        &live_db_path,
        &cover_dir,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BackupError::AccountSignedIn), "got {err}");

    // Nothing moved: same library, same session, same covers, no rollback file.
    let db = open_existing(&live_db_path).await;
    assert_eq!(book::Entity::find().count(&db).await.unwrap(), 1);
    assert!(has_account_session(&db).await);
    db.close().await.unwrap();
    assert!(cover_dir.join("kept.png").exists());
    assert!(siblings_with_prefix(tmp.path(), "live.sqlite.rollback-").is_empty());
}

/// The app signs the device out when it is told `AccountSignedIn`. A secret
/// that does not open the archive must be reported first: it would otherwise
/// cost the user their session for a restore that cannot go through.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_secret_is_reported_before_the_account() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "order", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;

    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    seed_account_session(&live).await;
    live.close().await.unwrap();
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    for mode in [RestoreMode::Replace, RestoreMode::Merge] {
        let err = restore_backup(
            &archive,
            b"not the secret of this archive",
            mode,
            false,
            Some(TEST_LIBRARY_UUID.to_string()),
            &live_db_path,
            &cover_dir,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, BackupError::BadSignature), "got {err}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn merge_is_refused_while_signed_in() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let archive = make_test_archive(&tmp, "merge", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;

    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    seed_account_session(&live).await;
    live.close().await.unwrap();
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    let err = restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Merge,
        false,
        Some(TEST_LIBRARY_UUID.to_string()),
        &live_db_path,
        &cover_dir,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BackupError::AccountSignedIn), "got {err}");

    let db = open_existing(&live_db_path).await;
    assert_eq!(book::Entity::find().count(&db).await.unwrap(), 0);
    assert!(has_account_session(&db).await);
    db.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn replace_from_a_signed_in_archive_comes_out_signed_out() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();

    let source_path = tmp.path().join("source.sqlite");
    let source = open_db(&source_path).await;
    seed_book(&source, "Martin Eden").await;
    seed_crypto_keys(&source).await;
    seed_account_session(&source).await;
    source
        .execute(Statement::from_string(
            source.get_database_backend(),
            "INSERT INTO account_pending_lane \
             (account_id, opaque_id, device_id, entity_type, entity_uuid, changeset, hlc) \
             VALUES ('acct-1', 'oid-1', 'device-b', 'book', 'book-1', x'AB', 7)"
                .to_owned(),
        ))
        .await
        .expect("seed pending lane");
    let archive = tmp.path().join("signed-in.bgbackup");
    let src_covers = tmp.path().join("covers-src");
    std::fs::create_dir_all(&src_covers).unwrap();
    write_backup(
        &source,
        &archive,
        TEST_SECRET,
        UnlockKind::Passphrase,
        TEST_LIBRARY_UUID,
        None,
        TEST_PREFS,
        &src_covers,
    )
    .await
    .expect("write_backup");
    source.close().await.unwrap();

    let live_db_path = tmp.path().join("live.sqlite");
    make_live_db(&live_db_path).await.close().await.unwrap();
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Replace,
        false,
        Some(TEST_LIBRARY_UUID.to_string()),
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect("replace");

    let db = open_existing(&live_db_path).await;
    assert_eq!(book::Entity::find().count(&db).await.unwrap(), 1);
    assert!(
        !has_account_session(&db).await,
        "the restored library must not carry the archive's account session"
    );
    assert_eq!(
        count_rows(&db, "account_pending_lane").await,
        0,
        "lanes waiting to be applied belong to the session that is gone"
    );
    db.close().await.unwrap();
}

/// The real case: the archive was made by a device whose replicated tables are
/// cr-sqlite CRRs. Restored, they must be plain tables again, writable by a
/// connection that never loaded the extension.
#[cfg(feature = "account_sync")]
#[tokio::test(flavor = "multi_thread")]
async fn replace_from_a_replicated_archive_comes_out_as_plain_tables() {
    let _registration = cr_sqlite_registration_exclusive().await;
    use rust_lib_app::infrastructure::crsqlite_crr::{crrs_present, finalize_and_close};

    let tmp = TempDir::new().unwrap();

    let source = open_signed_in_db(&tmp.path().join("source.sqlite")).await;
    seed_book(&source, "Martin Eden").await;

    let archive = tmp.path().join("replicated.bgbackup");
    let src_covers = tmp.path().join("covers-src");
    std::fs::create_dir_all(&src_covers).unwrap();
    write_backup(
        &source,
        &archive,
        TEST_SECRET,
        UnlockKind::Passphrase,
        TEST_LIBRARY_UUID,
        None,
        TEST_PREFS,
        &src_covers,
    )
    .await
    .expect("write_backup");
    finalize_and_close(source).await.unwrap();

    let live_db_path = tmp.path().join("live.sqlite");
    make_live_db(&live_db_path).await.close().await.unwrap();
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Replace,
        false,
        Some(TEST_LIBRARY_UUID.to_string()),
        &live_db_path,
        &cover_dir,
    )
    .await
    .expect("replace");

    // A plain connection: no extension loaded.
    let db = open_existing(&live_db_path).await;
    assert!(!has_account_session(&db).await);
    assert!(
        !crrs_present(&db).await.unwrap(),
        "the restored tables must not be replicated any more"
    );
    assert_eq!(book::Entity::find().count(&db).await.unwrap(), 1);
    seed_book(&db, "Written after the restore, without cr-sqlite").await;
    assert_eq!(book::Entity::find().count(&db).await.unwrap(), 2);
    db.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn rollback_is_refused_while_signed_in() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();
    let live_db_path = tmp.path().join("bibliogenius.db");
    let live = make_live_db(&live_db_path).await;
    seed_book(&live, "Current library").await;
    seed_account_session(&live).await;
    live.close().await.unwrap();

    let stamp = format_ts(chrono::Utc::now() - chrono::Duration::minutes(5));
    let rollback = tmp.path().join(format!("bibliogenius.db.rollback-{stamp}"));
    make_live_db(&rollback).await.close().await.unwrap();

    let err = restore_from_rollback(&rollback, &live_db_path)
        .await
        .unwrap_err();
    assert!(matches!(err, BackupError::AccountSignedIn), "got {err}");

    assert!(rollback.exists(), "the rollback file stays where it was");
    assert!(siblings_with_prefix(tmp.path(), "bibliogenius.db.replaced-").is_empty());
    let db = open_existing(&live_db_path).await;
    assert_eq!(book::Entity::find().count(&db).await.unwrap(), 1);
    db.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn rollback_to_a_signed_in_library_comes_out_signed_out() {
    let _registration = cr_sqlite_registration_shared().await;
    // A rollback file set aside by a version that did not sign out first.
    let tmp = TempDir::new().unwrap();
    let live_db_path = tmp.path().join("bibliogenius.db");
    make_live_db(&live_db_path).await.close().await.unwrap();

    let stamp = format_ts(chrono::Utc::now() - chrono::Duration::minutes(5));
    let rollback = tmp.path().join(format!("bibliogenius.db.rollback-{stamp}"));
    let previous = make_live_db(&rollback).await;
    seed_book(&previous, "Library before the restore").await;
    seed_account_session(&previous).await;
    previous.close().await.unwrap();

    restore_from_rollback(&rollback, &live_db_path)
        .await
        .expect("rollback restore");

    let db = open_existing(&live_db_path).await;
    assert_eq!(book::Entity::find().count(&db).await.unwrap(), 1);
    assert!(!has_account_session(&db).await);
    db.close().await.unwrap();
}

/// A rollback file whose tables are still replicated: what an earlier version
/// set aside when it replaced the library of a signed-in device.
#[cfg(feature = "account_sync")]
#[tokio::test(flavor = "multi_thread")]
async fn rollback_to_a_replicated_library_comes_out_as_plain_tables() {
    let _registration = cr_sqlite_registration_exclusive().await;
    use rust_lib_app::infrastructure::crsqlite_crr::{crrs_present, finalize_and_close};

    let tmp = TempDir::new().unwrap();
    let live_db_path = tmp.path().join("bibliogenius.db");
    make_live_db(&live_db_path).await.close().await.unwrap();

    let stamp = format_ts(chrono::Utc::now() - chrono::Duration::minutes(5));
    let rollback = tmp.path().join(format!("bibliogenius.db.rollback-{stamp}"));
    let previous = open_signed_in_db(&rollback).await;
    seed_book(&previous, "Library before the restore").await;
    finalize_and_close(previous).await.unwrap();

    restore_from_rollback(&rollback, &live_db_path)
        .await
        .expect("rollback restore");

    let db = open_existing(&live_db_path).await;
    assert!(!has_account_session(&db).await);
    assert!(!crrs_present(&db).await.unwrap());
    seed_book(&db, "Written after the rollback, without cr-sqlite").await;
    assert_eq!(book::Entity::find().count(&db).await.unwrap(), 2);
    db.close().await.unwrap();
}

/// The merge on a device that is really signed in: its tables are CRRs. It
/// used to report a success that added nothing. It is refused, and goes
/// through once the device has signed out.
#[cfg(feature = "account_sync")]
#[tokio::test(flavor = "multi_thread")]
async fn merge_into_a_replicated_library_waits_for_the_sign_out() {
    let _registration = cr_sqlite_registration_exclusive().await;
    use rust_lib_app::infrastructure::crsqlite_crr::{finalize_and_close, teardown_crrs};

    let tmp = TempDir::new().unwrap();
    let archive =
        make_test_archive(&tmp, "merge-crr", TEST_SECRET, TEST_LIBRARY_UUID, None, &[]).await;

    let live_db_path = tmp.path().join("live.sqlite");
    let live = open_signed_in_db(&live_db_path).await;
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();
    let merge = || {
        restore_backup(
            &archive,
            TEST_SECRET,
            RestoreMode::Merge,
            false,
            Some(TEST_LIBRARY_UUID.to_string()),
            &live_db_path,
            &cover_dir,
        )
    };

    let err = merge().await.unwrap_err();
    assert!(matches!(err, BackupError::AccountSignedIn), "got {err}");

    // A sign-out whose teardown failed: the session is gone, the tables are
    // still replicated. The merge would be refused row by row.
    live.execute(Statement::from_string(
        live.get_database_backend(),
        "DELETE FROM account_session".to_owned(),
    ))
    .await
    .unwrap();
    let err = merge().await.unwrap_err();
    assert!(
        matches!(err, BackupError::TablesStillReplicated),
        "got {err}"
    );

    // The sign-out, complete.
    teardown_crrs(&live).await.unwrap();
    merge().await.expect("merge once signed out");
    assert_eq!(
        book::Entity::find().count(&live).await.unwrap(),
        1,
        "the archive's book must reach the library"
    );
    finalize_and_close(live).await.unwrap();
}

/// A build without cr-sqlite cannot demote replicated tables: it must say so
/// and leave the live library alone, not put in place a database it cannot
/// write to.
#[cfg(not(any(feature = "crsqlite", feature = "crsqlite-static")))]
#[tokio::test(flavor = "multi_thread")]
async fn replace_from_a_replicated_archive_is_refused_without_cr_sqlite() {
    let _registration = cr_sqlite_registration_shared().await;
    let tmp = TempDir::new().unwrap();

    let source_path = tmp.path().join("source.sqlite");
    let source = open_db(&source_path).await;
    seed_book(&source, "Martin Eden").await;
    seed_crypto_keys(&source).await;
    // The companion table is how a replicated table is recognised.
    source
        .execute(Statement::from_string(
            source.get_database_backend(),
            "CREATE TABLE books__crsql_clock (id INTEGER)".to_owned(),
        ))
        .await
        .unwrap();
    let archive = tmp.path().join("replicated.bgbackup");
    let src_covers = tmp.path().join("covers-src");
    std::fs::create_dir_all(&src_covers).unwrap();
    write_backup(
        &source,
        &archive,
        TEST_SECRET,
        UnlockKind::Passphrase,
        TEST_LIBRARY_UUID,
        None,
        TEST_PREFS,
        &src_covers,
    )
    .await
    .expect("write_backup");
    source.close().await.unwrap();

    let live_db_path = tmp.path().join("live.sqlite");
    let live = make_live_db(&live_db_path).await;
    seed_book(&live, "Kept on the live device").await;
    seed_book(&live, "Kept too").await;
    live.close().await.unwrap();
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    let err = restore_backup(
        &archive,
        TEST_SECRET,
        RestoreMode::Replace,
        false,
        Some(TEST_LIBRARY_UUID.to_string()),
        &live_db_path,
        &cover_dir,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, BackupError::ReplicatedTablesUnsupported),
        "got {err}"
    );

    let db = open_existing(&live_db_path).await;
    assert_eq!(book::Entity::find().count(&db).await.unwrap(), 2);
    db.close().await.unwrap();
    assert!(siblings_with_prefix(tmp.path(), "live.sqlite.rollback-").is_empty());
}
