//! The reading route of hub covers (ADR-077, "Reader"), through the real
//! router: `GET /peers/hub-cover?url={hub cover address}`.
//!
//! What the image cache of the app relies on: 200 only with a JPEG, 404
//! only when the hub answers 404, another error for every "cannot be read
//! for now", and a validity of 24 hours whatever the hub announces. The
//! route talks to the configured hub only, through the hub gate (ADR-073),
//! and is served to the local app alone.
//!
//! The fallback to the paired peer needs a peer on this machine, which
//! `validate_url` refuses outside the `it-loopback` feature: those tests
//! run with `cargo test --features it-loopback --test hub_cover_route_test`.
//!
//! Serial: `HUB_URL` and the hub gate are process-wide.

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use rust_lib_app::api::api_router_with_state;
use rust_lib_app::crypto::catalog_key::CatalogKey;
use rust_lib_app::crypto::cover_blob::CoverKey;
use rust_lib_app::db;
use rust_lib_app::infrastructure::AppState;
use rust_lib_app::services::hub_gate;
use sea_orm::ConnectionTrait;
use serial_test::serial;
use tower::ServiceExt;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LOOPBACK: &str = "127.0.0.1:54321";
const LAN_PEER: &str = "192.168.1.50:54321";

const OWNER: &str = "0197f2a4-0000-7000-8000-00000000aaaa";
const BOOK: &str = "0197f2a4-1111-7222-8333-444455556666";
const JPEG: &[u8] = &[
    0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0xff, 0xd9,
];

/// A reader registered on the hub, the hub gate open, the hub at `server`.
async fn reader_state(server: &MockServer) -> AppState {
    hub_gate::set_open(true);
    unsafe { std::env::set_var("HUB_URL", server.uri()) };
    let db = db::init_db("sqlite::memory:").await.expect("init_db");
    db.execute_unprepared(
        "INSERT INTO hub_directory_config (id, node_id, write_token, created_at, updated_at)
         VALUES (1, 'reader-node', 'reader-token', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .await
    .expect("hub config");
    AppState::new(db)
}

fn cover_address(server: &MockServer) -> String {
    format!(
        "{}/api/directory/{OWNER}/covers/{BOOK}?v=20261211103000",
        server.uri()
    )
}

struct Answer {
    status: StatusCode,
    content_type: Option<String>,
    cache_control: Option<String>,
    body: Vec<u8>,
}

async fn ask_from(state: &AppState, address: &str, caller: &str) -> Answer {
    let encoded: String = url::form_urlencoded::byte_serialize(address.as_bytes()).collect();
    let mut request = Request::builder()
        .uri(format!("/peers/hub-cover?url={encoded}"))
        .body(Body::empty())
        .expect("request");
    let caller: SocketAddr = caller.parse().expect("caller address");
    request.extensions_mut().insert(ConnectInfo(caller));
    let response = api_router_with_state(state.clone())
        .oneshot(request)
        .await
        .expect("response");
    let text = |name: header::HeaderName| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    Answer {
        status: response.status(),
        content_type: text(header::CONTENT_TYPE),
        cache_control: text(header::CACHE_CONTROL),
        body: axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body")
            .to_vec(),
    }
}

async fn ask(state: &AppState, address: &str) -> Answer {
    ask_from(state, address, LOOPBACK).await
}

async fn mount_cover(server: &MockServer, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(format!("/api/directory/{OWNER}/covers/{BOOK}")))
        .respond_with(response)
        .mount(server)
        .await;
}

async fn mount_following(server: &MockServer, wrap: Option<String>) {
    Mock::given(method("GET"))
        .and(path("/api/directory/follows"))
        .and(query_param("direction", "following"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "items": [{
                "id": 1,
                "follower_node_id": "reader-node",
                "followed_node_id": OWNER,
                "status": "active",
                "created_at": "2026-01-01T00:00:00Z",
                "resolved_at": null,
                "encrypted_contact": null,
                "encrypted_catalog_key": wrap,
            }] })),
        )
        .mount(server)
        .await;
}

fn blob(key: &CatalogKey) -> Vec<u8> {
    CoverKey::derive(key)
        .expect("cover key")
        .encrypt(OWNER, BOOK, JPEG)
        .expect("encrypt")
}

async fn requests_seen(server: &MockServer) -> usize {
    server.received_requests().await.expect("recording").len()
}

#[tokio::test]
#[serial]
async fn a_clear_jpeg_is_served_with_a_validity_of_24_hours() {
    let hub = MockServer::start().await;
    let state = reader_state(&hub).await;
    // Whatever the hub announces.
    mount_cover(
        &hub,
        ResponseTemplate::new(200)
            .set_body_bytes(JPEG)
            .insert_header("Cache-Control", "no-cache")
            .insert_header("Content-Type", "application/octet-stream"),
    )
    .await;

    let answer = ask(&state, &cover_address(&hub)).await;

    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, JPEG);
    assert_eq!(answer.content_type.as_deref(), Some("image/jpeg"));
    assert_eq!(
        answer.cache_control.as_deref(),
        Some("public, max-age=86400")
    );
}

#[tokio::test]
#[serial]
async fn an_encrypted_cover_is_served_decrypted_to_the_reader_that_holds_the_wrap() {
    let hub = MockServer::start().await;
    let state = reader_state(&hub).await;
    state
        .identity_service
        .init("reader-library-uuid")
        .await
        .expect("identity");
    let (_, x25519_hex) = state
        .identity_service
        .get_public_keys_hex()
        .expect("public keys");
    let mut reader_public = [0u8; 32];
    hex::decode_to_slice(&x25519_hex, &mut reader_public).expect("public key");
    let key = CatalogKey::generate();
    mount_following(&hub, Some(key.wrap_for(&reader_public).expect("wrap"))).await;
    let stored = blob(&key);
    mount_cover(&hub, ResponseTemplate::new(200).set_body_bytes(stored)).await;

    let answer = ask(&state, &cover_address(&hub)).await;

    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, JPEG);
    assert_eq!(answer.content_type.as_deref(), Some("image/jpeg"));
    assert_eq!(
        answer.cache_control.as_deref(),
        Some("public, max-age=86400")
    );
}

#[tokio::test]
#[serial]
async fn an_encrypted_cover_without_a_key_is_an_error_that_is_not_a_404() {
    let hub = MockServer::start().await;
    let state = reader_state(&hub).await;
    mount_following(&hub, None).await;
    let stored = blob(&CatalogKey::generate());
    mount_cover(
        &hub,
        ResponseTemplate::new(200).set_body_bytes(stored.clone()),
    )
    .await;

    let answer = ask(&state, &cover_address(&hub)).await;

    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    // The ciphertext never reaches the image cache.
    assert_ne!(answer.body, stored);
}

#[tokio::test]
#[serial]
async fn only_a_404_of_the_hub_is_answered_404() {
    for (hub_status, expected) in [
        (404, StatusCode::NOT_FOUND),
        (403, StatusCode::SERVICE_UNAVAILABLE),
        (500, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let hub = MockServer::start().await;
        let state = reader_state(&hub).await;
        mount_cover(&hub, ResponseTemplate::new(hub_status)).await;

        let answer = ask(&state, &cover_address(&hub)).await;

        assert_eq!(answer.status, expected, "hub status {hub_status}");
    }
}

#[tokio::test]
#[serial]
async fn a_hub_that_does_not_answer_is_not_a_404() {
    let hub = MockServer::start().await;
    let state = reader_state(&hub).await;
    // Nothing listens on this port. (A dropped mock server keeps listening
    // and answers 404.)
    let nowhere = "http://127.0.0.1:1";
    unsafe { std::env::set_var("HUB_URL", nowhere) };

    let answer = ask(
        &state,
        &format!("{nowhere}/api/directory/{OWNER}/covers/{BOOK}"),
    )
    .await;

    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
#[serial]
async fn without_a_configured_hub_the_answer_is_not_a_404() {
    let hub = MockServer::start().await;
    let state = reader_state(&hub).await;
    let address = cover_address(&hub);
    unsafe { std::env::remove_var("HUB_URL") };

    let answer = ask(&state, &address).await;

    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(requests_seen(&hub).await, 0);
}

#[tokio::test]
#[serial]
async fn a_body_that_is_not_a_jpeg_is_never_answered_200() {
    let hub = MockServer::start().await;
    let state = reader_state(&hub).await;
    mount_cover(
        &hub,
        ResponseTemplate::new(200).set_body_bytes(b"<html>maintenance</html>".to_vec()),
    )
    .await;

    let answer = ask(&state, &cover_address(&hub)).await;

    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
#[serial]
async fn an_address_outside_the_configured_hub_is_refused_and_nothing_is_sent() {
    let hub = MockServer::start().await;
    let elsewhere = MockServer::start().await;
    let state = reader_state(&hub).await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(JPEG))
        .mount(&elsewhere)
        .await;
    mount_cover(&hub, ResponseTemplate::new(200).set_body_bytes(JPEG)).await;

    for address in [
        // The same route on another server.
        format!("{}/api/directory/{OWNER}/covers/{BOOK}", elsewhere.uri()),
        // Another route of the hub, and identifiers that leave the route.
        format!("{}/api/directory/{OWNER}/catalog", hub.uri()),
        format!(
            "{}/api/directory/{OWNER}/covers/..%2F..%2Ffollows",
            hub.uri()
        ),
        format!(
            "{}/api/directory/{OWNER}/covers/{BOOK}%3Fdirection=following",
            hub.uri()
        ),
        "file:///etc/hosts".to_string(),
    ] {
        let answer = ask(&state, &address).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{address}");
    }
    assert_eq!(requests_seen(&elsewhere).await, 0);
    assert_eq!(requests_seen(&hub).await, 0);

    // Counter-proof: the cover address of the hub is served.
    assert_eq!(
        ask(&state, &cover_address(&hub)).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
#[serial]
async fn nothing_is_asked_of_the_hub_while_its_gate_is_closed() {
    let hub = MockServer::start().await;
    let state = reader_state(&hub).await;
    mount_cover(&hub, ResponseTemplate::new(200).set_body_bytes(JPEG)).await;

    hub_gate::set_open(false);
    let answer = ask(&state, &cover_address(&hub)).await;
    hub_gate::set_open(true);

    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(requests_seen(&hub).await, 0);

    // Counter-proof: the same request once the gate is open.
    assert_eq!(
        ask(&state, &cover_address(&hub)).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
#[serial]
async fn the_route_is_not_served_to_a_caller_on_the_network() {
    // It decrypts with this reader's keys: a stranger on the local network
    // must not be able to use it.
    let hub = MockServer::start().await;
    let state = reader_state(&hub).await;
    mount_cover(&hub, ResponseTemplate::new(200).set_body_bytes(JPEG)).await;

    let answer = ask_from(&state, &cover_address(&hub), LAN_PEER).await;

    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(requests_seen(&hub).await, 0);

    // Counter-proof: the local app is served.
    assert_eq!(
        ask_from(&state, &cover_address(&hub), LOOPBACK)
            .await
            .status,
        StatusCode::OK
    );
}

/// The fallback to the paired peer on the local network (ADR-077 D6).
#[cfg(feature = "it-loopback")]
mod paired_peer_fallback {
    use super::*;
    use rust_lib_app::models::peer;
    use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};

    /// What the owner's device serves at `/api/books/{id}/cover`.
    const PEER_JPEG: &[u8] = &[0xff, 0xd8, 0xff, 0xdb, 0x01, 0x02, 0xff, 0xd9];

    async fn pair_with(db: &DatabaseConnection, library_uuid: &str, url: &str) {
        pair_as(db, library_uuid, url, "accepted").await;
    }

    async fn pair_as(db: &DatabaseConnection, library_uuid: &str, url: &str, status: &str) {
        let now = chrono::Utc::now().to_rfc3339();
        peer::ActiveModel {
            name: Set("Owner".to_string()),
            url: Set(url.to_string()),
            library_uuid: Set(Some(library_uuid.to_string())),
            connection_status: Set(status.to_string()),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert peer");
    }

    async fn owner_device(response: ResponseTemplate) -> MockServer {
        let device = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/api/books/{BOOK}/cover")))
            .respond_with(response)
            .mount(&device)
            .await;
        device
    }

    /// A hub that holds the cover encrypted, for a reader with no wrap.
    async fn hub_with_an_unreadable_cover() -> (MockServer, AppState) {
        let hub = MockServer::start().await;
        let state = reader_state(&hub).await;
        mount_following(&hub, None).await;
        mount_cover(
            &hub,
            ResponseTemplate::new(200).set_body_bytes(blob(&CatalogKey::generate())),
        )
        .await;
        (hub, state)
    }

    #[tokio::test]
    #[serial]
    async fn without_a_key_the_cover_comes_from_the_paired_peer() {
        let (hub, state) = hub_with_an_unreadable_cover().await;
        let device = owner_device(ResponseTemplate::new(200).set_body_bytes(PEER_JPEG)).await;
        pair_with(state.db(), OWNER, &device.uri()).await;

        let answer = ask(&state, &cover_address(&hub)).await;

        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(answer.body, PEER_JPEG);
        assert_eq!(answer.content_type.as_deref(), Some("image/jpeg"));
        assert_eq!(
            answer.cache_control.as_deref(),
            Some("public, max-age=86400")
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_peer_that_is_another_library_is_not_asked() {
        let (hub, state) = hub_with_an_unreadable_cover().await;
        let device = owner_device(ResponseTemplate::new(200).set_body_bytes(PEER_JPEG)).await;
        pair_with(state.db(), "another-library", &device.uri()).await;

        let answer = ask(&state, &cover_address(&hub)).await;

        assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(requests_seen(&device).await, 0);
    }

    #[tokio::test]
    #[serial]
    async fn a_withdrawn_cover_is_not_asked_of_the_peer() {
        let hub = MockServer::start().await;
        let state = reader_state(&hub).await;
        mount_cover(&hub, ResponseTemplate::new(404)).await;
        let device = owner_device(ResponseTemplate::new(200).set_body_bytes(PEER_JPEG)).await;
        pair_with(state.db(), OWNER, &device.uri()).await;

        let answer = ask(&state, &cover_address(&hub)).await;

        assert_eq!(answer.status, StatusCode::NOT_FOUND);
        assert_eq!(requests_seen(&device).await, 0);
    }

    #[tokio::test]
    #[serial]
    async fn a_cover_the_hub_gives_is_not_asked_of_the_peer() {
        let hub = MockServer::start().await;
        let state = reader_state(&hub).await;
        mount_cover(&hub, ResponseTemplate::new(200).set_body_bytes(JPEG)).await;
        let device = owner_device(ResponseTemplate::new(200).set_body_bytes(PEER_JPEG)).await;
        pair_with(state.db(), OWNER, &device.uri()).await;

        let answer = ask(&state, &cover_address(&hub)).await;

        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(answer.body, JPEG);
        assert_eq!(requests_seen(&device).await, 0);
    }

    #[tokio::test]
    #[serial]
    async fn a_hub_that_fails_is_replaced_by_the_paired_peer() {
        let hub = MockServer::start().await;
        let state = reader_state(&hub).await;
        mount_cover(&hub, ResponseTemplate::new(500)).await;
        let device = owner_device(ResponseTemplate::new(200).set_body_bytes(PEER_JPEG)).await;
        pair_with(state.db(), OWNER, &device.uri()).await;

        let answer = ask(&state, &cover_address(&hub)).await;

        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(answer.body, PEER_JPEG);
    }

    #[tokio::test]
    #[serial]
    async fn a_hub_that_does_not_answer_is_replaced_by_the_paired_peer() {
        let hub = MockServer::start().await;
        let state = reader_state(&hub).await;
        let device = owner_device(ResponseTemplate::new(200).set_body_bytes(PEER_JPEG)).await;
        pair_with(state.db(), OWNER, &device.uri()).await;
        let nowhere = "http://127.0.0.1:1";
        unsafe { std::env::set_var("HUB_URL", nowhere) };

        let answer = ask(
            &state,
            &format!("{nowhere}/api/directory/{OWNER}/covers/{BOOK}"),
        )
        .await;

        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(answer.body, PEER_JPEG);
    }

    #[tokio::test]
    #[serial]
    async fn a_reader_that_declined_the_hub_still_gets_the_cover_from_the_paired_peer() {
        // The main case of D6: the hub gate is closed, the owner's answers
        // still name the hub address of its covers.
        let hub = MockServer::start().await;
        let state = reader_state(&hub).await;
        mount_cover(&hub, ResponseTemplate::new(200).set_body_bytes(JPEG)).await;
        let device = owner_device(ResponseTemplate::new(200).set_body_bytes(PEER_JPEG)).await;
        pair_with(state.db(), OWNER, &device.uri()).await;

        hub_gate::set_open(false);
        let answer = ask(&state, &cover_address(&hub)).await;
        hub_gate::set_open(true);

        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(answer.body, PEER_JPEG);
        assert_eq!(requests_seen(&hub).await, 0);
    }

    #[tokio::test]
    #[serial]
    async fn a_pairing_that_was_not_accepted_is_not_asked() {
        let (hub, state) = hub_with_an_unreadable_cover().await;
        let device = owner_device(ResponseTemplate::new(200).set_body_bytes(PEER_JPEG)).await;
        pair_as(state.db(), OWNER, &device.uri(), "pending").await;

        let answer = ask(&state, &cover_address(&hub)).await;

        assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(requests_seen(&device).await, 0);
    }

    #[tokio::test]
    #[serial]
    async fn a_peer_answer_larger_than_a_cover_is_refused() {
        let mut too_large = PEER_JPEG.to_vec();
        too_large.resize(512 * 1024 + 1, 0);
        let mut at_the_cap = too_large.clone();
        at_the_cap.pop();
        for (body, expected) in [
            (at_the_cap, StatusCode::OK),
            (too_large, StatusCode::SERVICE_UNAVAILABLE),
        ] {
            let (hub, state) = hub_with_an_unreadable_cover().await;
            let device = owner_device(ResponseTemplate::new(200).set_body_bytes(body)).await;
            pair_with(state.db(), OWNER, &device.uri()).await;

            let answer = ask(&state, &cover_address(&hub)).await;

            assert_eq!(answer.status, expected);
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_peer_that_did_not_answer_is_left_alone_for_the_next_covers() {
        use sea_orm::IntoActiveModel;
        let (hub, state) = hub_with_an_unreadable_cover().await;
        // Nothing listens at the address of the peer.
        pair_with(state.db(), OWNER, "http://127.0.0.1:1").await;
        assert_eq!(
            ask(&state, &cover_address(&hub)).await.status,
            StatusCode::SERVICE_UNAVAILABLE
        );

        // The same peer, now at an address that answers: not tried again
        // within the minute.
        let device = owner_device(ResponseTemplate::new(200).set_body_bytes(PEER_JPEG)).await;
        let mut row = peer::Entity::find()
            .one(state.db())
            .await
            .expect("query")
            .expect("peer row")
            .into_active_model();
        row.url = Set(device.uri());
        row.update(state.db()).await.expect("update peer");

        let answer = ask(&state, &cover_address(&hub)).await;

        assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(requests_seen(&device).await, 0);
    }

    #[tokio::test]
    #[serial]
    async fn a_peer_that_gives_no_jpeg_leaves_the_cover_unreadable() {
        for response in [
            ResponseTemplate::new(404),
            ResponseTemplate::new(200).set_body_bytes(b"<html>hello</html>".to_vec()),
        ] {
            let (hub, state) = hub_with_an_unreadable_cover().await;
            let device = owner_device(response).await;
            pair_with(state.db(), OWNER, &device.uri()).await;

            let answer = ask(&state, &cover_address(&hub)).await;

            assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(requests_seen(&device).await, 1);
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_peer_known_as_unreachable_is_not_tried() {
        let (hub, state) = hub_with_an_unreadable_cover().await;
        let device = owner_device(ResponseTemplate::new(200).set_body_bytes(PEER_JPEG)).await;
        pair_with(state.db(), OWNER, &device.uri()).await;
        let row = peer::Entity::find()
            .one(state.db())
            .await
            .expect("query")
            .expect("peer row");
        state.mark_peer_direct_failed(row.id);

        let answer = ask(&state, &cover_address(&hub)).await;

        assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(requests_seen(&device).await, 0);
    }
}
