//! A paired library asks for the owner's current relay credentials over the
//! encrypted endpoint, on the local network: the public `/api/config` route
//! no longer serves them, since a plaintext request cannot tell who asks.
//! Only a library the owner accepted gets them. The requester asks directly
//! only: the relay is what stopped working when it needs them.

use axum::extract::{Json, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use sea_orm::{ActiveModelTrait, Set};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::api::peer::{
    refresh_peer_relay_credentials_sealed_first, refresh_relay_credentials_at_sync,
};
use crate::api::setup::ConfigResponse;
use crate::models::peer;
use crate::services::relay_test_support::{
    Device, Pair, ask_bruno_by_relay, ask_bruno_directly, message, paired, set_alice_status,
    set_connection_validation,
};

const REQUEST: &str = "relay_credentials_request";
const RESPONSE: &str = "relay_credentials_response";

/// What Bruno's mailbox answers to: the three values a peer deposits with.
fn credentials_of(device: &Device) -> Value {
    json!({
        "relay_url": device.hub_url,
        "mailbox_id": device.mailbox,
        "write_token": format!("write-{}", device.mailbox),
    })
}

/// Serves Bruno's encrypted endpoint, and nothing else, on a local port.
/// Returns its base URL.
async fn serve_encrypted_endpoint(bruno: &Device) -> String {
    let app = axum::Router::new()
        .route(
            "/api/e2ee/message",
            axum::routing::post(crate::api::e2ee::receive_encrypted_message),
        )
        .with_state(bruno.state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    url
}

/// Alice's row of Bruno, moved to `url` and holding credentials of a mailbox
/// that no longer exists, flagged as such.
async fn bruno_row_gone_stale(p: &Pair, url: &str) -> peer::Model {
    let row = p.alice.peer_row(p.bruno_on_alice).await.expect("bruno row");
    let mut active: peer::ActiveModel = row.into();
    active.url = Set(url.to_string());
    active.mailbox_id = Set(Some("00000000-0000-0000-0000-000000000000".to_string()));
    active.relay_write_token = Set(Some("stale".to_string()));
    active.relay_write_token_invalid_at = Set(Some(chrono::Utc::now().to_rfc3339()));
    active.update(&p.alice.db).await.expect("stale row")
}

fn stored_credentials(row: &peer::Model) -> Value {
    json!({
        "relay_url": row.relay_url,
        "mailbox_id": row.mailbox_id,
        "write_token": row.relay_write_token,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_library_gets_the_relay_credentials() {
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;

    let (status, answer) = ask_bruno_directly(&p, REQUEST, json!({})).await;

    assert_eq!(status, StatusCode::OK);
    let answer = answer.expect("a sealed answer");
    assert_eq!(answer.message_type, RESPONSE);
    assert_eq!(answer.payload, credentials_of(&p.bruno));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_answer_never_carries_the_read_token() {
    let p = paired().await;

    let (_, answer) = ask_bruno_directly(&p, REQUEST, json!({})).await;

    let payload = answer.expect("a sealed answer").payload.to_string();
    assert!(!payload.contains(&format!("read-{}", p.bruno.mailbox)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_library_waiting_for_approval_gets_no_credentials() {
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;
    set_alice_status(&p, "pending").await;

    let (status, answer) = ask_bruno_directly(&p, REQUEST, json!({})).await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(answer.is_none(), "got {answer:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_library_whose_pairing_ended_gets_no_credentials() {
    let p = paired().await;
    let alice_row = p.bruno.peer_row(p.alice_on_bruno).await.expect("alice row");
    crate::services::hub_catalog_readers::record_pairing_end(
        &p.bruno.db,
        alice_row.library_uuid.as_deref(),
        alice_row.public_key.as_deref(),
    )
    .await
    .expect("end the pairing");

    let (status, answer) = ask_bruno_directly(&p, REQUEST, json!({})).await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(answer.is_none(), "got {answer:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_library_gets_no_credentials() {
    let p = paired().await;
    let stranger = Device::new(&p.hub).await;
    let envelope = stranger.seal(&p.bruno, &message(REQUEST, json!({}), 0));

    let response = crate::api::e2ee::receive_encrypted_message(
        State(p.bruno.state.clone()),
        None,
        Json(envelope),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(response.headers().get("x-e2ee").is_none(), "nothing sealed");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_request_gets_no_answer_through_the_relay() {
    let p = paired().await;

    let answer = ask_bruno_by_relay(&p, REQUEST, json!({})).await;

    assert!(answer.is_none(), "got {answer:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_row_is_refreshed_over_the_encrypted_endpoint() {
    let p = paired().await;
    // Only the encrypted endpoint is served: a plaintext read would fail.
    let url = serve_encrypted_endpoint(&p.bruno).await;
    let stale = bruno_row_gone_stale(&p, &url).await;

    let refreshed = refresh_peer_relay_credentials_sealed_first(&p.alice.state, &stale).await;

    let (relay_url, mailbox_id, write_token) = refreshed.expect("fresh credentials");
    assert_eq!(
        json!({ "relay_url": relay_url, "mailbox_id": mailbox_id, "write_token": write_token }),
        credentials_of(&p.bruno)
    );
    let row = p.alice.peer_row(p.bruno_on_alice).await.expect("bruno row");
    assert_eq!(stored_credentials(&row), credentials_of(&p.bruno));
    assert_eq!(row.relay_write_token_invalid_at, None, "the flag is lifted");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_requester_keeps_its_row() {
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;
    set_alice_status(&p, "pending").await;
    let url = serve_encrypted_endpoint(&p.bruno).await;
    // No library uuid: the hub directory is not asked either.
    let mut stale: peer::ActiveModel = bruno_row_gone_stale(&p, &url).await.into();
    stale.library_uuid = Set(None);
    let stale = stale.update(&p.alice.db).await.expect("no uuid");

    let refreshed = refresh_peer_relay_credentials_sealed_first(&p.alice.state, &stale).await;

    assert!(refreshed.is_none(), "got credentials from a refusal");
    let row = p.alice.peer_row(p.bruno_on_alice).await.expect("bruno row");
    assert_eq!(stored_credentials(&row), stored_credentials(&stale));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_on_an_older_version_is_still_read_in_plaintext() {
    // An older version does not know the request and still serves its
    // credentials on `/api/config`.
    let p = paired().await;
    let bruno_row = p.alice.peer_row(p.bruno_on_alice).await.expect("bruno row");
    let older = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/e2ee/message"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": format!("Unknown message type: {REQUEST}"),
        })))
        .expect(1)
        .mount(&older)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/config"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 1,
            "library_name": "Bruno",
            "library_uuid": bruno_row.library_uuid,
            "ed25519_public_key": bruno_row.public_key,
            "library_description": null,
            "profile_type": "individual",
            "enabled_modules": [],
            "theme": "default",
            "share_location": false,
            "show_borrowed_books": false,
            "relay_url": p.bruno.hub_url,
            "mailbox_id": p.bruno.mailbox,
            "relay_write_token": format!("write-{}", p.bruno.mailbox),
        })))
        .expect(1)
        .mount(&older)
        .await;
    let stale = bruno_row_gone_stale(&p, &older.uri()).await;

    let refreshed = refresh_peer_relay_credentials_sealed_first(&p.alice.state, &stale).await;

    assert!(refreshed.is_some(), "the plaintext read still serves it");
    let row = p.alice.peer_row(p.bruno_on_alice).await.expect("bruno row");
    assert_eq!(stored_credentials(&row), credentials_of(&p.bruno));
}

/// What Bruno answers on `/api/config`, with or without relay credentials.
fn config_of_bruno(p: &Pair, bruno_row: &peer::Model, with_credentials: bool) -> ConfigResponse {
    let mut config = json!({
        "id": 1,
        "library_name": "Bruno",
        "library_uuid": bruno_row.library_uuid,
        "ed25519_public_key": bruno_row.public_key,
        "library_description": null,
        "profile_type": "individual",
        "enabled_modules": [],
        "theme": "default",
        "share_location": false,
        "show_borrowed_books": false,
    });
    if with_credentials {
        config["relay_url"] = json!(p.bruno.hub_url);
        config["mailbox_id"] = json!(p.bruno.mailbox);
        config["relay_write_token"] = json!(format!("write-{}", p.bruno.mailbox));
    }
    serde_json::from_value(config).expect("config")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sync_asks_a_peer_whose_config_hides_its_credentials() {
    let p = paired().await;
    let url = serve_encrypted_endpoint(&p.bruno).await;
    let stale = bruno_row_gone_stale(&p, &url).await;
    let config = config_of_bruno(&p, &stale, false);

    refresh_relay_credentials_at_sync(&p.alice.state, &stale, &config, &url).await;

    let row = p.alice.peer_row(p.bruno_on_alice).await.expect("bruno row");
    assert_eq!(stored_credentials(&row), credentials_of(&p.bruno));
    assert_eq!(row.relay_write_token_invalid_at, None, "the flag is lifted");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sync_copies_the_credentials_an_older_peer_still_serves() {
    let p = paired().await;
    // Nothing listens at that address: the config alone must do.
    let stale = bruno_row_gone_stale(&p, "http://127.0.0.1:9").await;
    let config = config_of_bruno(&p, &stale, true);

    refresh_relay_credentials_at_sync(&p.alice.state, &stale, &config, &stale.url).await;

    let row = p.alice.peer_row(p.bruno_on_alice).await.expect("bruno row");
    assert_eq!(stored_credentials(&row), credentials_of(&p.bruno));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sync_leaves_the_row_alone_when_the_peer_gives_nothing() {
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;
    set_alice_status(&p, "pending").await;
    let url = serve_encrypted_endpoint(&p.bruno).await;
    let stale = bruno_row_gone_stale(&p, &url).await;
    let config = config_of_bruno(&p, &stale, false);

    refresh_relay_credentials_at_sync(&p.alice.state, &stale, &config, &url).await;

    let row = p.alice.peer_row(p.bruno_on_alice).await.expect("bruno row");
    assert_eq!(stored_credentials(&row), stored_credentials(&stale));
    assert!(row.relay_write_token_invalid_at.is_some(), "still flagged");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_silent_on_the_encrypted_endpoint_is_not_read_in_plaintext() {
    // The peer is away or too slow: one wait on its address, not two. The
    // hub directory is not asked here, the row has no library uuid.
    let p = paired().await;
    let slow = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/e2ee/message"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(5)))
        .mount(&slow)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/config"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&slow)
        .await;
    let mut stale: peer::ActiveModel = bruno_row_gone_stale(&p, &slow.uri()).await.into();
    stale.library_uuid = Set(None);
    let stale = stale.update(&p.alice.db).await.expect("no uuid");

    let refreshed = refresh_peer_relay_credentials_sealed_first(&p.alice.state, &stale).await;

    assert!(refreshed.is_none());
}
