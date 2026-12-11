//! Sealed hub borrow requests (ADR-076), against a fake hub.
//!
//! What leaves the device: a request toward a lender that declares it can
//! open one carries neither the ISBN nor the title in any field; every other
//! lender gets the clear request of before; an unreadable profile sends
//! nothing. What comes back: the core opens each party's copy, marks what it
//! cannot open, refuses a duplicate before any POST, and answers the
//! duplicates of an incoming request together.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use rust_lib_app::db;
use rust_lib_app::services::hub_borrow_seal::{
    BorrowRole, borrow_context, open_borrow_copy, seal_borrow_request,
};
use rust_lib_app::services::hub_directory_service::{
    HubDirectoryError, HubDirectoryService, RegisterParams,
};
use sea_orm::DatabaseConnection;
use serial_test::serial;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};
use x25519_dalek::{PublicKey, StaticSecret};

const ME: &str = "node-requester";
const LENDER: &str = "node-lender";
const ISBN: &str = "9782070360024";
const TITLE: &str = "L'Etranger, a title worth hiding";

fn keypair() -> (StaticSecret, [u8; 32]) {
    let secret = StaticSecret::random_from_rng(rand::rngs::OsRng);
    let public = PublicKey::from(&secret).to_bytes();
    (secret, public)
}

/// A library registered on `hub` under `node_id`.
async fn registered(hub: &MockServer, node_id: &str) -> (DatabaseConnection, HubDirectoryService) {
    rust_lib_app::services::hub_gate::set_open(true);
    let db = db::init_db("sqlite::memory:").await.expect("db");
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };

    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "node_id": node_id,
            "display_name": "Me",
            "description": null,
            "book_count": 0,
            "location_country": null,
            "requires_approval": true,
            "last_seen_at": null,
            "write_token": "tok",
        })))
        .mount(hub)
        .await;

    let svc = HubDirectoryService::new();
    svc.register_or_update(
        &db,
        RegisterParams {
            node_id: node_id.to_string(),
            display_name: "Me".to_string(),
            accept_from: "everyone".to_string(),
            ..Default::default()
        },
    )
    .await
    .expect("registered");
    hub.reset().await;
    (db, svc)
}

fn lender_profile(sealed_borrow: Option<bool>, key: Option<String>) -> serde_json::Value {
    serde_json::json!({
        "node_id": LENDER,
        "display_name": "Lender",
        "description": null,
        "book_count": 3,
        "location_country": null,
        "requires_approval": false,
        "allow_borrowing": true,
        "last_seen_at": null,
        "x25519_public_key": key,
        "sealed_borrow": sealed_borrow,
    })
}

async fn mount_profile(hub: &MockServer, profile: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path(format!("/api/directory/{LENDER}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(profile))
        .mount(hub)
        .await;
}

async fn mount_list(hub: &MockServer, which: &str, items: Vec<serde_json::Value>) {
    Mock::given(method("GET"))
        .and(path(format!("/api/directory/borrow/{which}")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "items": items })),
        )
        .mount(hub)
        .await;
}

/// The hub's create answer: the row it stored, with the requester's copy.
async fn mount_create_echo(hub: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/api/directory/borrow"))
        .respond_with(|req: &Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            let sealed = body.get("sealed_for_requester").cloned();
            ResponseTemplate::new(201).set_body_json(row(
                1,
                ME,
                body.get("isbn").and_then(|v| v.as_str()).unwrap_or(""),
                body.get("book_title")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
                sealed.and_then(|v| v.as_str().map(str::to_string)),
            ))
        })
        .mount(hub)
        .await;
}

fn row(
    id: i64,
    requester: &str,
    isbn: &str,
    title: &str,
    sealed_payload: Option<String>,
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "requester_node_id": requester,
        "lender_node_id": LENDER,
        "isbn": isbn,
        "book_title": title,
        "status": "pending",
        "created_at": format!("2026-12-0{id}T10:00:00+00:00"),
        "resolved_at": null,
        "expires_at": "2099-01-01T00:00:00+00:00",
        "sealed_payload": sealed_payload,
    })
}

async fn posted_bodies(hub: &MockServer) -> Vec<serde_json::Value> {
    hub.received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/api/directory/borrow")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_request_to_a_capable_lender_leaves_sealed() {
    let hub = MockServer::start().await;
    let (db, svc) = registered(&hub, ME).await;
    let (lender_secret, lender_public) = keypair();
    let (my_secret, _) = keypair();
    mount_profile(
        &hub,
        lender_profile(Some(true), Some(hex::encode(lender_public))),
    )
    .await;
    mount_list(&hub, "outgoing", vec![]).await;
    mount_create_echo(&hub).await;

    let created = svc
        .create_borrow_request(&db, LENDER, ISBN, TITLE, Some(&my_secret))
        .await
        .expect("sent");

    let bodies = posted_bodies(&hub).await;
    assert_eq!(bodies.len(), 1);
    let raw = bodies[0].to_string();
    assert!(!raw.contains(ISBN), "the ISBN left in clear");
    assert!(!raw.contains("Etranger"), "the title left in clear");
    assert!(bodies[0].get("isbn").is_none() && bodies[0].get("book_title").is_none());

    let for_lender = bodies[0]["sealed_for_lender"].as_str().unwrap();
    let opened = open_borrow_copy(&lender_secret, for_lender, BorrowRole::Lender, ME, LENDER)
        .expect("the lender opens its copy");
    assert_eq!((opened.isbn.as_str(), opened.title.as_str()), (ISBN, TITLE));
    let for_me = bodies[0]["sealed_for_requester"].as_str().unwrap();
    assert!(open_borrow_copy(&my_secret, for_me, BorrowRole::Requester, ME, LENDER).is_some());

    // The create answer is opened with the requester's own key.
    assert!(created.sealed && !created.unreadable);
    assert_eq!(
        (created.isbn.as_str(), created.book_title.as_str()),
        (ISBN, TITLE)
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn every_other_lender_gets_the_clear_request() {
    let (_, good_key) = keypair();
    let cases = [
        (
            "no capability",
            lender_profile(None, Some(hex::encode(good_key))),
        ),
        (
            "capability off",
            lender_profile(Some(false), Some(hex::encode(good_key))),
        ),
        ("no key", lender_profile(Some(true), None)),
        (
            "malformed key",
            lender_profile(Some(true), Some("zz".repeat(32))),
        ),
        (
            "short key",
            lender_profile(Some(true), Some("ab".repeat(16))),
        ),
        (
            "low-order key",
            lender_profile(Some(true), Some("00".repeat(32))),
        ),
    ];
    for (case, profile) in cases {
        let hub = MockServer::start().await;
        let (db, svc) = registered(&hub, ME).await;
        let (my_secret, _) = keypair();
        mount_profile(&hub, profile).await;
        mount_list(&hub, "outgoing", vec![]).await;
        mount_create_echo(&hub).await;

        let created = svc
            .create_borrow_request(&db, LENDER, ISBN, TITLE, Some(&my_secret))
            .await
            .unwrap_or_else(|e| panic!("{case}: {e}"));

        let bodies = posted_bodies(&hub).await;
        assert_eq!(bodies[0]["isbn"], ISBN, "{case}");
        assert_eq!(bodies[0]["book_title"], TITLE, "{case}");
        assert!(bodies[0].get("sealed_for_lender").is_none(), "{case}");
        assert!(!created.sealed, "{case}");
        assert_eq!(created.isbn, ISBN, "{case}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_unreadable_profile_sends_nothing() {
    let hub = MockServer::start().await;
    let (db, svc) = registered(&hub, ME).await;
    let (my_secret, _) = keypair();
    Mock::given(method("GET"))
        .and(path(format!("/api/directory/{LENDER}")))
        .respond_with(ResponseTemplate::new(500))
        .mount(&hub)
        .await;
    mount_list(&hub, "outgoing", vec![]).await;
    mount_create_echo(&hub).await;

    let result = svc
        .create_borrow_request(&db, LENDER, ISBN, TITLE, Some(&my_secret))
        .await;

    assert!(result.is_err());
    assert!(posted_bodies(&hub).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_capable_lender_without_a_local_identity_gets_nothing() {
    let hub = MockServer::start().await;
    let (db, svc) = registered(&hub, ME).await;
    let (_, lender_public) = keypair();
    mount_profile(
        &hub,
        lender_profile(Some(true), Some(hex::encode(lender_public))),
    )
    .await;
    mount_list(&hub, "outgoing", vec![]).await;
    mount_create_echo(&hub).await;

    let result = svc
        .create_borrow_request(&db, LENDER, ISBN, TITLE, None)
        .await;

    assert!(result.is_err());
    assert!(posted_bodies(&hub).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_duplicate_is_refused_before_any_post() {
    let hub = MockServer::start().await;
    let (db, svc) = registered(&hub, ME).await;
    let (my_secret, my_public) = keypair();
    let (_, lender_public) = keypair();
    let earlier = seal_borrow_request(ME, LENDER, &lender_public, &my_public, ISBN, TITLE).unwrap();
    mount_list(
        &hub,
        "outgoing",
        vec![row(1, ME, "", "", Some(earlier.for_requester))],
    )
    .await;
    mount_profile(
        &hub,
        lender_profile(Some(true), Some(hex::encode(lender_public))),
    )
    .await;
    mount_create_echo(&hub).await;

    // Same book, hyphenated: still a duplicate. A clear row counts too.
    let result = svc
        .create_borrow_request(&db, LENDER, "978-2-07-036002-4", TITLE, Some(&my_secret))
        .await;
    assert!(
        matches!(result, Err(HubDirectoryError::BorrowDuplicate)),
        "{result:?}"
    );
    assert!(posted_bodies(&hub).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_clear_pending_request_also_counts_as_a_duplicate_until_it_expires() {
    let hub = MockServer::start().await;
    let (db, svc) = registered(&hub, ME).await;
    let (my_secret, _) = keypair();
    let mut expired = row(2, ME, "9782070360031", "Other", None);
    expired["expires_at"] = serde_json::json!("2020-01-01T00:00:00+00:00");
    mount_list(
        &hub,
        "outgoing",
        vec![row(1, ME, ISBN, TITLE, None), expired],
    )
    .await;
    mount_profile(&hub, lender_profile(None, None)).await;
    mount_create_echo(&hub).await;

    let duplicate = svc
        .create_borrow_request(&db, LENDER, ISBN, TITLE, Some(&my_secret))
        .await;
    assert!(matches!(duplicate, Err(HubDirectoryError::BorrowDuplicate)));

    // The other book's request has expired: it no longer blocks.
    svc.create_borrow_request(&db, LENDER, "9782070360031", "Other", Some(&my_secret))
        .await
        .expect("an expired request is not a duplicate");
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_pending_bound_comes_back_as_its_code() {
    let hub = MockServer::start().await;
    let (db, svc) = registered(&hub, ME).await;
    let (my_secret, _) = keypair();
    mount_list(&hub, "outgoing", vec![]).await;
    mount_profile(&hub, lender_profile(None, None)).await;
    Mock::given(method("POST"))
        .and(path("/api/directory/borrow"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "error": "Too many requests are waiting for an answer from this library.",
            "code": "borrow_pending_limit",
        })))
        .mount(&hub)
        .await;

    let result = svc
        .create_borrow_request(&db, LENDER, ISBN, TITLE, Some(&my_secret))
        .await;

    assert!(matches!(result, Err(HubDirectoryError::BorrowPendingLimit)));
    assert_eq!(result.unwrap_err().to_string(), "borrow_pending_limit");
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn lists_open_sealed_rows_and_mark_what_they_cannot() {
    let hub = MockServer::start().await;
    let (db, svc) = registered(&hub, ME).await;
    let (my_secret, my_public) = keypair();
    let (_, lender_public) = keypair();
    let (_, stranger_public) = keypair();

    let good = seal_borrow_request(ME, LENDER, &lender_public, &my_public, ISBN, TITLE).unwrap();
    let for_someone_else =
        seal_borrow_request(ME, LENDER, &lender_public, &stranger_public, ISBN, TITLE).unwrap();
    let oversized = BASE64.encode(vec![7u8; 7000]);
    mount_list(
        &hub,
        "outgoing",
        vec![
            row(1, ME, "", "", Some(good.for_requester.clone())),
            row(2, ME, "9782070360031", "Clear Title", None),
            row(3, ME, "", "", Some(for_someone_else.for_requester)),
            // A sealed row never falls back on clear fields.
            row(4, ME, "9782070360048", "Planted", Some(good.for_requester)),
            row(5, ME, "", "", Some(oversized)),
            // A sealed row whose copy is missing.
            row(6, ME, "", "", None),
        ],
    )
    .await;

    let rows = svc
        .outgoing_borrow_requests(&db, Some(&my_secret))
        .await
        .unwrap();
    let state: Vec<_> = rows
        .iter()
        .map(|r| {
            (
                r.id,
                r.sealed,
                r.unreadable,
                r.isbn.as_str(),
                r.book_title.as_str(),
            )
        })
        .collect();
    assert_eq!(
        state,
        vec![
            (1, true, false, ISBN, TITLE),
            (2, false, false, "9782070360031", "Clear Title"),
            (3, true, true, "", ""),
            (4, true, true, "", ""),
            (5, true, true, "", ""),
            (6, true, true, "", ""),
        ]
    );
    assert!(rows.iter().all(|r| r.sealed_payload.is_none()));
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn incoming_duplicates_show_as_one_and_are_answered_together() {
    let hub = MockServer::start().await;
    let (db, svc) = registered(&hub, LENDER).await;
    let (lender_secret, lender_public) = keypair();
    let (_, other_public) = keypair();
    let seal_for = |isbn: &str| {
        seal_borrow_request("node-r", LENDER, &lender_public, &other_public, isbn, TITLE)
            .unwrap()
            .for_lender
    };
    let rows = vec![
        // The hub lists the most recent first.
        row(3, "node-r", "", "", Some(seal_for("978-2-07-036002-4"))),
        row(2, "node-r", ISBN, TITLE, None),
        row(1, "node-r", "", "", Some(seal_for(ISBN))),
        // Another book from the same requester stays apart.
        row(4, "node-r", "", "", Some(seal_for("9782070360031"))),
    ];
    mount_list(&hub, "incoming", rows).await;
    Mock::given(method("PATCH"))
        .respond_with(|req: &Request| {
            let id: i64 = req.url.path().rsplit('/').next().unwrap().parse().unwrap();
            let mut answered = row(id, "node-r", ISBN, TITLE, None);
            answered["status"] = serde_json::json!("accepted");
            ResponseTemplate::new(200).set_body_json(answered)
        })
        .mount(&hub)
        .await;

    let shown = svc
        .incoming_borrow_requests(&db, Some(&lender_secret))
        .await
        .unwrap();
    let ids: Vec<i64> = shown.iter().map(|r| r.id).collect();
    assert_eq!(ids, vec![1, 4], "the oldest of the three stands for them");

    svc.resolve_borrow_request(&db, 1, "accept", Some(&lender_secret))
        .await
        .unwrap();
    let mut patched: Vec<String> = hub
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method.as_str() == "PATCH")
        .map(|r| r.url.path().to_string())
        .collect();
    patched.sort();
    assert_eq!(
        patched,
        vec![
            "/api/directory/borrow/1",
            "/api/directory/borrow/2",
            "/api/directory/borrow/3"
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_unreadable_request_can_be_refused_not_accepted() {
    let hub = MockServer::start().await;
    let (db, svc) = registered(&hub, LENDER).await;
    let (lender_secret, _) = keypair();
    let (_, rotated_public) = keypair();
    let sealed_for_old_key = seal_borrow_request(
        "node-r",
        LENDER,
        &rotated_public,
        &rotated_public,
        ISBN,
        TITLE,
    )
    .unwrap()
    .for_lender;
    mount_list(
        &hub,
        "incoming",
        vec![row(1, "node-r", "", "", Some(sealed_for_old_key))],
    )
    .await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(row(1, "node-r", "", "", None)))
        .mount(&hub)
        .await;

    let accepted = svc
        .resolve_borrow_request(&db, 1, "accept", Some(&lender_secret))
        .await;
    assert!(matches!(accepted, Err(HubDirectoryError::BorrowUnreadable)));

    svc.resolve_borrow_request(&db, 1, "reject", Some(&lender_secret))
        .await
        .expect("refusing stays possible");
    let patches = hub
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method.as_str() == "PATCH")
        .count();
    assert_eq!(patches, 1);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_acceptance_the_core_cannot_check_is_not_sent() {
    // The request is missing from the lender's list: it cannot be opened,
    // so it cannot be accepted. Refusing it still goes through.
    let hub = MockServer::start().await;
    let (db, svc) = registered(&hub, LENDER).await;
    let (lender_secret, _) = keypair();
    mount_list(&hub, "incoming", vec![]).await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(row(7, "node-r", "", "", None)))
        .mount(&hub)
        .await;

    let accepted = svc
        .resolve_borrow_request(&db, 7, "accept", Some(&lender_secret))
        .await;
    assert!(matches!(accepted, Err(HubDirectoryError::BorrowUnreadable)));
    svc.resolve_borrow_request(&db, 7, "reject", Some(&lender_secret))
        .await
        .expect("refusing stays possible");

    // The list cannot be read: the acceptance is not sent either.
    hub.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&hub)
        .await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(row(7, "node-r", "", "", None)))
        .mount(&hub)
        .await;
    let accepted = svc
        .resolve_borrow_request(&db, 7, "accept", Some(&lender_secret))
        .await;
    assert!(accepted.is_err());
    let patches = hub
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method.as_str() == "PATCH")
        .count();
    assert_eq!(patches, 0);
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn the_hub_cannot_mark_a_clear_request_unreadable() {
    // `sealed` and `unreadable` are the core's verdict: the same keys in the
    // hub's answer are ignored, so a clear request keeps its Accept.
    let hub = MockServer::start().await;
    let (db, svc) = registered(&hub, LENDER).await;
    let (lender_secret, _) = keypair();
    let mut forged = row(1, "node-r", ISBN, TITLE, None);
    forged["unreadable"] = serde_json::json!(true);
    forged["sealed"] = serde_json::json!(true);
    mount_list(&hub, "incoming", vec![forged]).await;

    let rows = svc
        .incoming_borrow_requests(&db, Some(&lender_secret))
        .await
        .expect("incoming");
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].unreadable && !rows[0].sealed, "{:?}", rows[0]);
    assert_eq!(rows[0].isbn, ISBN);
}

#[test]
fn the_context_names_the_role_and_both_libraries() {
    assert_eq!(
        borrow_context(BorrowRole::Lender, "r", "l"),
        "bg-borrow-v1|lender|r|l"
    );
    assert_eq!(
        borrow_context(BorrowRole::Requester, "r", "l"),
        "bg-borrow-v1|requester|r|l"
    );
}
