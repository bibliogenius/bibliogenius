//! Two installations that never agreed to register on the hub (ADR-073),
//! paired on the same network: everything a user does between them works
//! over the LAN, and the hub does not see a single request.
//!
//! What this file covers, at the level of the core: pairing without relay
//! credentials, reading the other's catalog, a photographed cover through
//! the local cover proxy, a book change seen at the next sync, a loan asked,
//! accepted and returned, a peer gone offline then back. What it does not
//! cover: the FFI call that closes the gate, mDNS on a real Wi-Fi, the
//! consent dialog. Those stay for a check on real devices.
//!
//! Needs the `it-loopback` feature (peers on 127.0.0.1), not Docker:
//!
//!   cargo test --features it-loopback --test lan_only_pairing
//!
//! One process, one gate, one `HUB_URL`: every test is serial.

#[allow(dead_code)]
#[path = "../two_instances_hub/harness.rs"]
mod harness;

use std::time::{Duration, Instant};

use harness::Instance;
use rust_lib_app::models::book::Book;
use rust_lib_app::models::{copy, installation_profile, p2p_outgoing_request, relay_config};
use rust_lib_app::services::book_service;
use rust_lib_app::services::catalog_notification::schedule_catalog_changed_notification;
use rust_lib_app::services::hub_gate;
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use serde_json::{Value, json};
use serial_test::serial;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Long enough for the tasks a change spawns (peer notices) to have left.
const BACKGROUND_SENDS: Duration = Duration::from_millis(800);

/// A hub that answers 200 to everything and remembers what it was asked.
async fn fake_hub() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "messages": [] })))
        .mount(&server)
        .await;
    // SAFETY: every test of this file is serial.
    unsafe { std::env::set_var("HUB_URL", server.uri()) };
    server
}

async fn requests_seen(hub: &MockServer) -> Vec<String> {
    hub.received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect()
}

/// A small real JPEG on disk, as the app stores a photographed cover: the
/// book's `cover_url` is the absolute path of the file.
fn photographed_cover(dir: &tempfile::TempDir) -> String {
    let path = dir.path().join("cover.jpg");
    image::RgbImage::from_pixel(16, 24, image::Rgb([120, 40, 200]))
        .save(&path)
        .expect("write cover");
    path.to_string_lossy().into_owned()
}

async fn call(method: reqwest::Method, url: String, body: Option<Value>) -> (u16, Value) {
    let mut request = reqwest::Client::new().request(method, &url);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request
        .send()
        .await
        .unwrap_or_else(|e| panic!("{url}: {e}"));
    let status = response.status().as_u16();
    let json = response.json().await.unwrap_or(Value::Null);
    (status, json)
}

/// Pulls `peer_id`'s catalog on `reader`, the app's "sync" on a peer.
async fn sync(reader: &Instance, peer_id: i32) -> (u16, Value) {
    call(
        reqwest::Method::POST,
        format!("{}/api/peers/{peer_id}/sync", reader.url()),
        None,
    )
    .await
}

/// What `reader` caches of `peer_id`'s catalog.
async fn peer_books(reader: &Instance, peer_id: i32) -> Vec<Value> {
    let (status, json) = call(
        reqwest::Method::GET,
        format!("{}/api/peers/{peer_id}/books", reader.url()),
        None,
    )
    .await;
    assert_eq!(status, 200, "[{}] peer books: {json}", reader.name);
    json.as_array().cloned().unwrap_or_default()
}

fn find_title<'a>(books: &'a [Value], title: &str) -> Option<&'a Value> {
    books.iter().find(|b| b["title"].as_str() == Some(title))
}

/// Gives `instance` a relay mailbox on `hub`, as a registered installation
/// holds one, without asking the hub (the fake one must stay untouched).
/// Returns the mailbox uuid.
async fn give_a_mailbox(instance: &Instance, hub: &MockServer) -> String {
    let mailbox_uuid = uuid::Uuid::new_v4().to_string();
    relay_config::ActiveModel {
        id: Set(1),
        relay_url: Set(hub.uri()),
        mailbox_uuid: Set(mailbox_uuid.clone()),
        read_token: Set("read-token".to_string()),
        write_token: Set("write-token".to_string()),
        created_at: Set(chrono::Utc::now().to_rfc3339()),
    }
    .insert(&instance.db)
    .await
    .expect("insert relay config");
    mailbox_uuid
}

/// The pairing on the LAN, the borrower scanning the lender. Returns the
/// borrower's row id of the lender.
async fn pair(borrower: &Instance, lender: &Instance, lender_has_a_mailbox: bool) -> i32 {
    let lender_id = borrower.pair_with(lender).await;
    let lender_row = borrower
        .peer_row(lender.node_id())
        .await
        .expect("the borrower stored the lender");
    assert_eq!(lender_row.connection_status, "accepted");
    assert!(lender_row.key_exchange_done, "keys exchanged");
    assert_eq!(
        lender_row.mailbox_id.is_some() && lender_row.relay_write_token.is_some(),
        lender_has_a_mailbox,
        "the lender's relay credentials are kept exactly when it has some"
    );
    let borrower_row = lender
        .peer_row(borrower.node_id())
        .await
        .expect("the lender stored the borrower");
    assert_eq!(borrower_row.connection_status, "accepted");
    lender_id
}

/// A change in the borrower's own library: the core tells its peers, by
/// relay when it holds their mailbox.
async fn borrower_changes_a_book(borrower: &Instance) {
    book_service::create_book(
        &borrower.db,
        Book {
            title: "La Peste".to_string(),
            isbn: Some("9782070360420".to_string()),
            owned: Some(true),
            ..Default::default()
        },
    )
    .await
    .expect("create book on the borrower");
    schedule_catalog_changed_notification(borrower.state.clone());
    tokio::time::sleep(BACKGROUND_SENDS).await;
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn two_unregistered_devices_pair_share_lend_and_reconnect_without_the_hub() {
    let hub = fake_hub().await;
    // The app's answer for an installation that never agreed.
    hub_gate::set_open(false);
    assert!(hub_gate::refused());

    let mut lender = Instance::start("lender").await;
    let borrower = Instance::start("borrower").await;
    let lender_id = pair(&borrower, &lender, false).await;
    borrower_changes_a_book(&borrower).await;
    share_lend_and_reconnect(&mut lender, &borrower, lender_id).await;

    let seen = requests_seen(&hub).await;
    assert!(seen.is_empty(), "the hub was contacted: {seen:?}");
}

/// The borrower never agreed; the lender is registered, so the pairing
/// handed over its mailbox. The credentials stay inert while the gate is
/// closed (ADR-073, implementation note 8): everything goes over the LAN.
///
/// Only the change notice has an open-gate twin below. The sync and the
/// loan messages try the peer directly first whatever the gate, so their
/// silence here shows they stay on the LAN, not that the gate stopped them.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_mailbox_of_a_registered_peer_stays_unused_while_the_gate_is_closed() {
    let hub = fake_hub().await;
    hub_gate::set_open(false);

    let mut lender = Instance::start("lender").await;
    let borrower = Instance::start("borrower").await;
    give_a_mailbox(&lender, &hub).await;
    let lender_id = pair(&borrower, &lender, true).await;
    borrower_changes_a_book(&borrower).await;
    share_lend_and_reconnect(&mut lender, &borrower, lender_id).await;

    let seen = requests_seen(&hub).await;
    assert!(seen.is_empty(), "the hub was contacted: {seen:?}");
}

/// The twin of the test above with the gate open: the same change notice
/// reaches the lender's mailbox on the hub, so the silence above is the
/// gate's doing, not a path that never sends.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_same_change_notice_reaches_the_hub_once_the_gate_is_open() {
    let hub = fake_hub().await;
    hub_gate::set_open(true);

    let lender = Instance::start("lender").await;
    let borrower = Instance::start("borrower").await;
    let mailbox = give_a_mailbox(&lender, &hub).await;
    pair(&borrower, &lender, true).await;
    borrower_changes_a_book(&borrower).await;

    let seen = requests_seen(&hub).await;
    hub_gate::set_open(false);
    let deposit = format!("POST /api/relay/mailbox/{mailbox}/messages");
    assert!(
        seen.contains(&deposit),
        "with the gate open, the change notice was deposited in the lender's mailbox: {seen:?}"
    );
}

/// The owner's opt-in that lets paired libraries keep a copy of the
/// catalogue. Off by default: without it the sync after a pairing fetches
/// no catalogue at all.
async fn allow_library_caching(instance: &Instance) {
    let now = chrono::Utc::now().to_rfc3339();
    let modules = json!(["allow_library_caching"]).to_string();
    match installation_profile::Entity::find_by_id(1)
        .one(&instance.db)
        .await
        .expect("installation profile query")
    {
        Some(existing) => {
            let mut active: installation_profile::ActiveModel = existing.into();
            active.enabled_modules = Set(modules);
            active.updated_at = Set(now);
            active.update(&instance.db).await.expect("update profile");
        }
        None => {
            installation_profile::ActiveModel {
                id: Set(1),
                profile_type: Set("individual".to_string()),
                enabled_modules: Set(modules),
                theme: Set(None),
                avatar_config: Set(None),
                api_keys: Set(None),
                created_at: Set(now.clone()),
                updated_at: Set(now),
            }
            .insert(&instance.db)
            .await
            .expect("insert profile");
        }
    }
}

/// The core starts a first sync on its own right after a pairing. Both
/// sides hold each other's keys by then, so the lender's catalogue must
/// travel end-to-end encrypted, not through its public `GET /api/books`.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_sync_that_follows_a_pairing_reads_the_catalogue_encrypted() {
    let _hub = fake_hub().await;
    hub_gate::set_open(false);
    let logs = harness::logs();

    let lender = Instance::start("lender").await;
    let borrower = Instance::start("borrower").await;
    allow_library_caching(&lender).await;
    book_service::create_book(
        &lender.db,
        Book {
            title: "Martin Eden".to_string(),
            isbn: Some("9782264024848".to_string()),
            owned: Some(true),
            ..Default::default()
        },
    )
    .await
    .expect("create book on the lender");

    logs.clear();
    let lender_id = pair(&borrower, &lender, false).await;

    logs.wait_for(
        "E2EE: Received 'book_sync_request' from peer",
        Duration::from_secs(5),
    )
    .await;
    logs.wait_for("Background sync completed", Duration::from_secs(5))
        .await;

    let books = peer_books(&borrower, lender_id).await;
    assert!(
        find_title(&books, "Martin Eden").is_some(),
        "the lender's book reached the borrower's cache: {books:?}"
    );
    assert!(
        logs.line_with("List books request").is_none(),
        "the lender's public catalogue route was read although the encrypted lane answered:\n{}",
        logs.text()
    );
}

/// Browsing a paired library whose address is given in another spelling
/// than the stored one (a trailing slash here) still finds the peer row, so
/// the pages must travel encrypted like any other page of a known peer.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn browsing_a_known_peer_by_another_spelling_of_its_address_stays_encrypted() {
    let _hub = fake_hub().await;
    hub_gate::set_open(false);
    let logs = harness::logs();

    let lender = Instance::start("lender").await;
    let borrower = Instance::start("borrower").await;
    book_service::create_book(
        &lender.db,
        Book {
            title: "Martin Eden".to_string(),
            isbn: Some("9782264024848".to_string()),
            owned: Some(true),
            ..Default::default()
        },
    )
    .await
    .expect("create book on the lender");
    pair(&borrower, &lender, false).await;
    tokio::time::sleep(BACKGROUND_SENDS).await;

    logs.clear();
    let (status, page) = call(
        reqwest::Method::POST,
        format!("{}/api/peers/proxy_search", borrower.url()),
        Some(json!({
            "peer_url": format!("{}/", lender.url()),
            "query": "",
            "page": 0,
            "limit": 50,
        })),
    )
    .await;

    assert_eq!(status, 200, "browse: {page}");
    let books = page["books"].as_array().cloned().unwrap_or_default();
    assert!(
        find_title(&books, "Martin Eden").is_some(),
        "the lender's book is on the page: {page}"
    );
    assert!(
        logs.line_with("E2EE: Received 'library_browse_request' from peer")
            .is_some(),
        "the page was not asked on the encrypted lane:\n{}",
        logs.text()
    );
    assert!(
        logs.line_with("List books request").is_none(),
        "the lender's public catalogue route was read:\n{}",
        logs.text()
    );
}

/// Catalog, photographed cover, book change, loan cycle, and a peer gone
/// offline then back, on two paired instances.
async fn share_lend_and_reconnect(lender: &mut Instance, borrower: &Instance, lender_id: i32) {
    // 2 and 3. A book with a photographed cover on the lender, seen by the
    // borrower with its cover.
    let covers = tempfile::tempdir().expect("covers dir");
    let book = book_service::create_book(
        &lender.db,
        Book {
            title: "L'Etranger".to_string(),
            isbn: Some("9782070360024".to_string()),
            author: Some("Albert Camus".to_string()),
            cover_url: Some(photographed_cover(&covers)),
            owned: Some(true),
            ..Default::default()
        },
    )
    .await
    .expect("create book");
    let book_id = book.id.clone().expect("book id");
    schedule_catalog_changed_notification(lender.state.clone());
    tokio::time::sleep(BACKGROUND_SENDS).await;

    let (status, answer) = sync(borrower, lender_id).await;
    assert_eq!(status, 200, "first sync: {answer}");
    let books = peer_books(borrower, lender_id).await;
    let seen = find_title(&books, "L'Etranger")
        .unwrap_or_else(|| panic!("the lender's book in the borrower's cache: {books:?}"));
    let cached_cover = seen["cover_url"].as_str().unwrap_or_default().to_string();
    assert!(
        cached_cover.contains(&format!("/api/books/{book_id}/cover")),
        "the cover is addressed on the lender, not on the hub: {cached_cover:?}"
    );

    let cover = reqwest::Client::new()
        .get(format!("{}/api/peers/cover-proxy", borrower.url()))
        .query(&[("peer_url", lender.url()), ("book_id", book_id.clone())])
        .send()
        .await
        .expect("cover proxy");
    assert_eq!(
        cover.status().as_u16(),
        200,
        "cover through the local proxy"
    );
    assert_eq!(
        cover
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/jpeg")
    );
    assert!(!cover.bytes().await.expect("cover bytes").is_empty());

    // 4. A change on the lender, seen at the borrower's next sync.
    book_service::update_book(
        &lender.db,
        &book_id,
        Book {
            title: "L'Etranger (poche)".to_string(),
            ..book.clone()
        },
    )
    .await
    .expect("update book");
    schedule_catalog_changed_notification(lender.state.clone());
    tokio::time::sleep(BACKGROUND_SENDS).await;
    let (status, answer) = sync(borrower, lender_id).await;
    assert_eq!(status, 200, "sync after the change: {answer}");
    let books = peer_books(borrower, lender_id).await;
    assert!(
        find_title(&books, "L'Etranger (poche)").is_some(),
        "the new title reached the borrower: {books:?}"
    );

    // 5. A loan: asked, accepted, returned.
    let (status, answer) = call(
        reqwest::Method::POST,
        format!("{}/api/peers/{lender_id}/request", borrower.url()),
        Some(json!({
            "book_isbn": "9782070360024",
            "book_title": "L'Etranger (poche)",
            "book_id": book_id,
        })),
    )
    .await;
    assert!(status < 300, "loan request sent: {status} {answer}");

    let (status, incoming) = call(
        reqwest::Method::GET,
        format!("{}/api/peers/requests", lender.url()),
        None,
    )
    .await;
    assert_eq!(status, 200, "lender's requests: {incoming}");
    let incoming = incoming
        .as_array()
        .or_else(|| incoming["requests"].as_array())
        .cloned()
        .unwrap_or_default();
    let request = incoming
        .iter()
        .find(|r| r["status"].as_str() == Some("pending"))
        .unwrap_or_else(|| panic!("a pending request on the lender: {incoming:?}"));
    let request_id = request["id"].as_str().expect("request id").to_string();

    let (status, answer) = call(
        reqwest::Method::PUT,
        format!("{}/api/peers/requests/{request_id}", lender.url()),
        Some(json!({ "status": "accepted" })),
    )
    .await;
    assert!(status < 300, "loan accepted: {status} {answer}");
    tokio::time::sleep(BACKGROUND_SENDS).await;

    let outgoing = p2p_outgoing_request::Entity::find()
        .all(&borrower.db)
        .await
        .expect("outgoing requests");
    assert!(
        outgoing.iter().any(|r| r.status == "accepted"),
        "the borrower learnt the loan was accepted: {outgoing:?}"
    );
    let borrowed = copy::Entity::find()
        .all(&borrower.db)
        .await
        .expect("borrower copies");
    let borrowed = borrowed
        .iter()
        .find(|c| c.status == "borrowed")
        .unwrap_or_else(|| panic!("a borrowed copy on the borrower: {borrowed:?}"));

    let (status, answer) = call(
        reqwest::Method::POST,
        format!("{}/api/peers/return_book", borrower.url()),
        Some(json!({ "copy_id": borrowed.id })),
    )
    .await;
    assert_eq!(status, 200, "return: {answer}");
    assert_eq!(
        answer["lender_notified"],
        json!(true),
        "the lender was told on the LAN: {answer}"
    );

    // 7. The lender goes to sleep: the sync fails cleanly, then works again
    // at once when it is back, without waiting for a retry window.
    lender.go_offline();
    let started = Instant::now();
    let (status, _) = sync(borrower, lender_id).await;
    assert!(
        status >= 400,
        "a sync with the lender offline fails: {status}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the failure came quickly: {:?}",
        started.elapsed()
    );
    lender.come_back_online().await;
    let (status, answer) = sync(borrower, lender_id).await;
    assert_eq!(status, 200, "sync right after the lender is back: {answer}");
    tokio::time::sleep(BACKGROUND_SENDS).await;
}

/// A peer is reached at its origin (ADR-026): whatever else its address
/// carries when it is scanned, typed or announced, the pairing, the catalog
/// preview and the loan request all land on the peer's own routes.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_address_carrying_more_than_its_origin_reaches_the_peer_at_its_origin() {
    let _hub = fake_hub().await;
    hub_gate::set_open(false);

    let lender = Instance::start("lender").await;
    let neighbour = Instance::start("neighbour").await;
    let borrower = Instance::start("borrower").await;
    let decorated = |instance: &Instance| format!("{}/a/b?c=d#e", instance.url());

    // Pairing from this device: the peer answers and is stored by its origin.
    let (status, answer) = call(
        reqwest::Method::POST,
        format!("{}/api/peers/connect", borrower.url()),
        Some(json!({ "name": "lender", "url": decorated(&lender) })),
    )
    .await;
    assert_eq!(status, 201, "connect: {answer}");
    let stored = borrower
        .peer_row(lender.node_id())
        .await
        .expect("the lender answered with its identity and was stored");
    assert_eq!(stored.url, lender.url());

    // A neighbour that is not paired: its catalog is previewed and a loan
    // asked, both on its own routes.
    book_service::create_book(
        &neighbour.db,
        Book {
            title: "La Peste".to_string(),
            isbn: Some("9782070360420".to_string()),
            author: Some("Albert Camus".to_string()),
            owned: Some(true),
            ..Default::default()
        },
    )
    .await
    .expect("create book");

    let (status, answer) = call(
        reqwest::Method::POST,
        format!("{}/api/peers/proxy_search", borrower.url()),
        Some(json!({ "peer_url": decorated(&neighbour), "query": "" })),
    )
    .await;
    assert_eq!(status, 200, "catalog preview: {answer}");
    let previewed = answer.as_array().cloned().unwrap_or_default();
    assert!(
        find_title(&previewed, "La Peste").is_some(),
        "the neighbour's book in the preview: {answer}"
    );

    let (status, answer) = call(
        reqwest::Method::POST,
        format!("{}/api/peers/request_by_url", borrower.url()),
        Some(json!({
            "peer_url": decorated(&neighbour),
            "book_isbn": "9782070360420",
            "book_title": "La Peste",
        })),
    )
    .await;
    assert_eq!(status, 200, "loan request: {answer}");
    let received = rust_lib_app::models::p2p_request::Entity::find()
        .all(&neighbour.db)
        .await
        .expect("neighbour requests");
    assert_eq!(received.len(), 1, "the neighbour received the request");
}

/// A neighbour that keeps its catalogue closed until paired answers with its
/// own error code. The proxy forwards it, so the app can say so instead of
/// showing an empty library; any other refusal stays a plain peer error.
///
/// The neighbour is played by a mock: between two instances on 127.0.0.1 the
/// catalogue is always open, since the gate recognises this device by its
/// loopback address.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_preview_of_a_closed_catalogue_says_why() {
    let _hub = fake_hub().await;
    hub_gate::set_open(false);
    let borrower = Instance::start("borrower").await;

    for (refusal, expected_status, expected_error) in [
        ("catalogue_not_shared", 403, "catalogue_not_shared"),
        ("something else", 502, "Peer returned an error"),
    ] {
        let neighbour = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({ "error": refusal })))
            .mount(&neighbour)
            .await;

        let (status, answer) = call(
            reqwest::Method::POST,
            format!("{}/api/peers/proxy_search", borrower.url()),
            Some(json!({
                "peer_url": neighbour.uri(),
                "query": "",
                "page": 0,
                "limit": 20,
            })),
        )
        .await;
        assert_eq!(status, expected_status, "{refusal}: {answer}");
        assert_eq!(answer["error"], expected_error, "{refusal}");
    }
}

/// A borrower paired with a lender that has one book, the borrower's copy
/// of it made, then the lender switching connection validation on without
/// accepting the borrower: the way a library paired under an older version
/// finds itself waiting. Returns the borrower's row id of the lender.
async fn borrower_waiting_for_lender(lender: &Instance, borrower: &Instance) -> i32 {
    let logs = harness::logs();
    allow_library_caching(lender).await;
    book_service::create_book(
        &lender.db,
        Book {
            title: "Martin Eden".to_string(),
            isbn: Some("9782264024848".to_string()),
            owned: Some(true),
            ..Default::default()
        },
    )
    .await
    .expect("create book on the lender");
    logs.clear();
    let lender_id = pair(borrower, lender, false).await;
    logs.wait_for("Background sync completed", Duration::from_secs(5))
        .await;
    assert_eq!(peer_books(borrower, lender_id).await.len(), 1, "copied");

    let mut profile: installation_profile::ActiveModel =
        installation_profile::Entity::find_by_id(1)
            .one(&lender.db)
            .await
            .expect("profile query")
            .expect("profile")
            .into();
    profile.enabled_modules =
        Set(json!(["allow_library_caching", "connection_validation"]).to_string());
    profile.update(&lender.db).await.expect("enable validation");
    let mut borrower_row: rust_lib_app::models::peer::ActiveModel = lender
        .peer_row(borrower.node_id())
        .await
        .expect("the lender stored the borrower")
        .into();
    borrower_row.connection_status = Set("pending".to_string());
    borrower_row
        .update(&lender.db)
        .await
        .expect("borrower pending");
    lender_id
}

/// A library that the owner has not accepted (yet) gets no book on the
/// encrypted lane, and forgets the copy it made before. The refusal comes
/// sealed by the owner: what an address answers in clear cannot empty the
/// cache.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_library_waiting_for_approval_forgets_the_catalogue() {
    let _hub = fake_hub().await;
    hub_gate::set_open(false);
    let logs = harness::logs();
    let lender = Instance::start("lender").await;
    let borrower = Instance::start("borrower").await;
    let lender_id = borrower_waiting_for_lender(&lender, &borrower).await;

    // The sync the app runs (`sync_by_url`): encrypted first.
    call(
        reqwest::Method::POST,
        format!("{}/api/peers/sync_by_url", borrower.url()),
        Some(json!({ "url": lender.url() })),
    )
    .await;

    assert!(
        peer_books(&borrower, lender_id).await.is_empty(),
        "the borrower still holds the lender's catalogue:\n{}",
        logs.text()
    );
    assert!(
        logs.line_with("List books request").is_none(),
        "the borrower fell back to the plaintext catalogue:\n{}",
        logs.text()
    );
}

/// The app is told why a library shows no book, on each route its screen of
/// that library calls: sync, page browse and search.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_app_learns_that_its_library_waits_for_approval() {
    let _hub = fake_hub().await;
    hub_gate::set_open(false);
    let lender = Instance::start("lender").await;
    let borrower = Instance::start("borrower").await;
    let lender_id = borrower_waiting_for_lender(&lender, &borrower).await;

    let calls = [
        ("sync_by_url", json!({ "url": lender.url() })),
        (
            "proxy_search",
            json!({ "peer_id": lender_id, "query": "", "page": 0, "limit": 20 }),
        ),
        (
            "proxy_search",
            json!({ "peer_id": lender_id, "query": "Martin" }),
        ),
    ];
    for (route, body) in calls {
        let (status, answer) = call(
            reqwest::Method::POST,
            format!("{}/api/peers/{route}", borrower.url()),
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, 403, "{route} {body}: {answer}");
        assert_eq!(answer["error"], "connection_pending", "{route} {body}");
    }
}

/// Only the owner can make the borrower forget its catalogue. An address
/// that answers `connection_pending` in clear (a 403, or a 200 without the
/// encrypted header) leaves the cache as it was.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_refusal_in_clear_leaves_the_cache_alone() {
    let _hub = fake_hub().await;
    hub_gate::set_open(false);
    let borrower = Instance::start("borrower").await;

    // Both kept alive: a port freed by the first would come back for the
    // second, and peer addresses are unique.
    let mut impostors = Vec::new();
    for (status, answer) in [(403, "403 in clear"), (200, "200 without the header")] {
        let impostor = MockServer::start().await;
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(status)
                    .set_body_json(json!({ "error": "connection_pending" })),
            )
            .mount(&impostor)
            .await;

        // A paired library, keys exchanged, whose address now answers for
        // someone else. Its copy of the catalogue holds one book.
        let keys = rust_lib_app::crypto::identity::NodeIdentity::generate();
        let now = chrono::Utc::now().to_rfc3339();
        let lender = rust_lib_app::models::peer::ActiveModel {
            name: Set(format!("lender {status}")),
            url: Set(impostor.uri()),
            public_key: Set(Some(hex::encode(keys.verifying_key().as_bytes()))),
            x25519_public_key: Set(Some(hex::encode(keys.x25519_public_key().as_bytes()))),
            key_exchange_done: Set(true),
            connection_status: Set("accepted".to_string()),
            created_at: Set(now.clone()),
            updated_at: Set(now.clone()),
            ..Default::default()
        }
        .insert(&borrower.db)
        .await
        .expect("insert lender");
        rust_lib_app::models::peer_book::ActiveModel {
            peer_id: Set(lender.id),
            remote_book_id: Set("copied".to_string()),
            title: Set("Martin Eden".to_string()),
            synced_at: Set(now),
            owned: Set(true),
            ..Default::default()
        }
        .insert(&borrower.db)
        .await
        .expect("cache book");

        call(
            reqwest::Method::POST,
            format!("{}/api/peers/proxy_search", borrower.url()),
            Some(json!({ "peer_id": lender.id, "query": "", "page": 0, "limit": 20 })),
        )
        .await;

        assert_eq!(peer_books(&borrower, lender.id).await.len(), 1, "{answer}");
        impostors.push(impostor);
    }
}
