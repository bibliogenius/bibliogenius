//! What the pairing request of the local network (`POST /peers/incoming`)
//! gives of our relay credentials. The route is unauthenticated and answers
//! in plaintext: when the owner validates connections, or ended the pairing,
//! the answer carries none of them. An accepted library receives them sealed
//! in its own mailbox instead, where only its keys open them. A recreated
//! mailbox is announced under the same rule.

use std::time::Duration;

use axum::extract::{Json, Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use sea_orm::{ActiveModelTrait, Set};
use serde_json::{Value, json};

use crate::api::peer::{IncomingConnectionRequest, register_connection_request};
use crate::models::peer;
use crate::services::relay_test_support::{
    Device, FakeHub, Pair, paired, set_alice_status, set_connection_validation,
};

const UPDATE: &str = "relay_credential_update";
const CREDENTIAL_FIELDS: [&str; 3] = ["relay_url", "mailbox_id", "relay_write_token"];

/// Long enough for a notice sent in the background to reach the fake hub.
const BACKGROUND_SENDS: Duration = Duration::from_millis(500);

/// What the app of `requester` posts when it pairs on the local network.
fn pairing_request(requester: &Device) -> Value {
    json!({
        "name": "Requester",
        "url": "http://192.168.1.60:8000",
        "library_uuid": requester.uuid,
        "ed25519_public_key": requester.ed_hex,
        "x25519_public_key": requester.x_hex,
        "relay_url": requester.hub_url,
        "mailbox_id": requester.mailbox,
        "relay_write_token": format!("write-{}", requester.mailbox),
    })
}

/// Posts `request` to `owner`; its address answers with `served_key`.
async fn post(owner: &Device, request: Value, served_key: Option<&str>) -> Value {
    let request: IncomingConnectionRequest = serde_json::from_value(request).expect("request");
    let served = served_key.map(str::to_string);
    let response = register_connection_request(owner.state.clone(), request, move |_url| {
        let served = served.clone();
        async move { served }
    })
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    serde_json::from_slice(&body).expect("json")
}

/// The honest case: the address of `requester` serves its own key.
async fn pair(owner: &Device, requester: &Device) -> Value {
    post(owner, pairing_request(requester), Some(&requester.ed_hex)).await
}

fn assert_no_credentials(answer: &Value) {
    for field in CREDENTIAL_FIELDS {
        assert_eq!(
            answer.get(field).unwrap_or(&Value::Null),
            &Value::Null,
            "{field}"
        );
    }
    assert!(answer["ed25519_public_key"].is_string(), "keys still given");
    assert!(answer["x25519_public_key"].is_string(), "keys still given");
}

fn assert_credentials_of(owner: &Device, answer: &Value) {
    assert_eq!(answer["relay_url"], json!(owner.hub_url));
    assert_eq!(answer["mailbox_id"], json!(owner.mailbox));
    assert_eq!(
        answer["relay_write_token"],
        json!(format!("write-{}", owner.mailbox))
    );
}

async fn end_pairing(owner: &Device, other: &Device) {
    crate::services::hub_catalog_readers::record_pairing_end(
        &owner.db,
        Some(&other.uuid),
        Some(&other.ed_hex),
    )
    .await
    .expect("end the pairing");
}

async fn owner_and_newcomer() -> (FakeHub, Device, Device) {
    let hub = FakeHub::start().await;
    let owner = Device::new(&hub).await;
    let newcomer = Device::new(&hub).await;
    (hub, owner, newcomer)
}

/// Waits up to five seconds for `count` messages in the mailbox of `device`.
async fn wait_for_messages(hub: &FakeHub, device: &Device, count: usize) {
    for _ in 0..50 {
        if hub.waiting(device) >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The only message left for Alice is Bruno's credentials, sealed for her.
async fn assert_alice_was_sent_the_credentials(p: &Pair) {
    wait_for_messages(&p.hub, &p.alice, 1).await;
    tokio::time::sleep(BACKGROUND_SENDS).await;
    let messages = p.alice.read_from(&p.hub, &p.bruno, 0);
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert_eq!(messages[0].message_type, UPDATE);
    assert_eq!(
        messages[0].payload,
        json!({
            "relay_url": p.bruno.hub_url,
            "mailbox_id": p.bruno.mailbox,
            "write_token": format!("write-{}", p.bruno.mailbox),
        })
    );
}

// --- A library not known yet ---

#[tokio::test(flavor = "multi_thread")]
async fn a_newcomer_gets_no_credentials_while_it_waits() {
    let (hub, owner, newcomer) = owner_and_newcomer().await;
    set_connection_validation(&owner, true).await;

    let answer = pair(&owner, &newcomer).await;

    assert_eq!(answer["connection_status"], "pending");
    assert_no_credentials(&answer);
    tokio::time::sleep(BACKGROUND_SENDS).await;
    assert_eq!(hub.waiting(&newcomer), 0, "nothing sent either");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_newcomer_gets_the_credentials_without_validation() {
    let (_hub, owner, newcomer) = owner_and_newcomer().await;

    let answer = pair(&owner, &newcomer).await;

    assert_eq!(answer["connection_status"], "accepted");
    assert_credentials_of(&owner, &answer);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ex_peer_gets_no_credentials_even_without_validation() {
    let (_hub, owner, ex_peer) = owner_and_newcomer().await;
    end_pairing(&owner, &ex_peer).await;

    let first = pair(&owner, &ex_peer).await;
    // Its first request left a waiting row: it is a known library now.
    let second = pair(&owner, &ex_peer).await;

    assert_eq!(first["connection_status"], "pending");
    assert_no_credentials(&first);
    assert_no_credentials(&second);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ex_peer_found_by_its_address_alone_gets_no_credentials() {
    // The request names nobody: only the row it lands on tells who it is.
    let (_hub, owner, ex_peer) = owner_and_newcomer().await;
    end_pairing(&owner, &ex_peer).await;
    pair(&owner, &ex_peer).await;

    let answer = post(
        &owner,
        json!({ "name": "Nobody", "url": "http://192.168.1.60:8000" }),
        None,
    )
    .await;

    assert_no_credentials(&answer);
}

// --- A library already known ---

#[tokio::test(flavor = "multi_thread")]
async fn a_known_library_gets_the_credentials_without_validation() {
    let p = paired().await;

    let answer = pair(&p.bruno, &p.alice).await;

    assert_credentials_of(&p.bruno, &answer);
    tokio::time::sleep(BACKGROUND_SENDS).await;
    assert_eq!(p.hub.waiting(&p.alice), 0, "the answer was enough");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_library_asking_again_gets_no_credentials() {
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;
    set_alice_status(&p, "pending").await;

    let answer = pair(&p.bruno, &p.alice).await;

    assert_no_credentials(&answer);
    tokio::time::sleep(BACKGROUND_SENDS).await;
    assert_eq!(p.hub.waiting(&p.alice), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_library_pairing_again_gets_them_sealed_in_its_mailbox() {
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;

    let answer = pair(&p.bruno, &p.alice).await;

    assert_no_credentials(&answer);
    assert_eq!(
        p.hub.waiting(&p.alice),
        0,
        "not before Alice could store our keys from the answer"
    );
    assert_alice_was_sent_the_credentials(&p).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resend_that_did_not_leave_can_be_tried_again() {
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;
    let mut without_a_usable_mailbox = pairing_request(&p.alice);
    without_a_usable_mailbox["mailbox_id"] = json!("not-a-mailbox");
    post(&p.bruno, without_a_usable_mailbox, Some(&p.alice.ed_hex)).await;
    tokio::time::sleep(BACKGROUND_SENDS).await;

    pair(&p.bruno, &p.alice).await;

    assert_alice_was_sent_the_credentials(&p).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_key_exchange_on_a_known_row_sends_nothing() {
    // The keys come from the request itself: nothing proves whose they are.
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;
    let row = p.bruno.peer_row(p.alice_on_bruno).await.expect("alice row");
    let mut active: peer::ActiveModel = row.into();
    active.public_key = Set(None);
    active.x25519_public_key = Set(None);
    active.key_exchange_done = Set(false);
    active.update(&p.bruno.db).await.expect("row without keys");

    let answer = pair(&p.bruno, &p.alice).await;

    assert_no_credentials(&answer);
    tokio::time::sleep(BACKGROUND_SENDS).await;
    assert_eq!(p.hub.waiting(&p.alice), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn naming_an_accepted_library_gives_a_stranger_nothing() {
    // Anyone on the network can read a library's uuid and keys.
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;
    let uuid_only = json!({
        "name": "Stranger",
        "url": "http://192.168.1.66:8000",
        "library_uuid": p.alice.uuid,
    });

    let by_uuid = post(&p.bruno, uuid_only, None).await;
    let by_keys = post(&p.bruno, pairing_request(&p.alice), None).await;

    assert_no_credentials(&by_uuid);
    assert_no_credentials(&by_keys);
    tokio::time::sleep(BACKGROUND_SENDS).await;
    assert_eq!(p.hub.waiting(&p.alice), 0, "nothing proved, nothing sent");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_cannot_make_us_write_to_a_relay_of_its_choice() {
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;
    let elsewhere = FakeHub::start().await;
    let decoy = Device::new(&elsewhere).await;
    let mut request = pairing_request(&p.alice);
    request["relay_url"] = json!(decoy.hub_url);
    request["mailbox_id"] = json!(decoy.mailbox);

    let answer = post(&p.bruno, request, Some(&p.alice.ed_hex)).await;

    assert_no_credentials(&answer);
    tokio::time::sleep(BACKGROUND_SENDS).await;
    assert_eq!(elsewhere.requests_seen().await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_requests_do_not_fill_the_mailbox() {
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;

    for _ in 0..5 {
        pair(&p.bruno, &p.alice).await;
    }

    assert_alice_was_sent_the_credentials(&p).await;
}

// --- Acceptance ---

#[tokio::test(flavor = "multi_thread")]
async fn a_library_without_the_credentials_has_them_once_accepted() {
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;
    set_alice_status(&p, "pending").await;
    // Alice paired nearby and was given nothing.
    let bruno_row = p.alice.peer_row(p.bruno_on_alice).await.expect("bruno row");
    let mut active: peer::ActiveModel = bruno_row.into();
    active.relay_url = Set(None);
    active.mailbox_id = Set(None);
    active.relay_write_token = Set(None);
    active.update(&p.alice.db).await.expect("no credentials");

    let status = crate::api::peer::update_peer_status(
        State(p.bruno.state.clone()),
        Path(p.alice_on_bruno),
        Json(serde_json::from_value(json!({ "status": "active" })).expect("payload")),
    )
    .await
    .into_response()
    .status();
    assert_eq!(status, StatusCode::OK);
    wait_for_messages(&p.hub, &p.alice, 2).await;
    p.alice.poll().await;

    let row = p.alice.peer_row(p.bruno_on_alice).await.expect("bruno row");
    assert_eq!(row.relay_url.as_deref(), Some(p.bruno.hub_url.as_str()));
    assert_eq!(row.mailbox_id.as_deref(), Some(p.bruno.mailbox.as_str()));
    assert_eq!(
        row.relay_write_token,
        Some(format!("write-{}", p.bruno.mailbox))
    );
}

// --- A mailbox recreated ---

#[tokio::test(flavor = "multi_thread")]
async fn a_recreated_mailbox_is_announced_to_accepted_libraries_only() {
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;
    set_alice_status(&p, "pending").await;
    let accepted = Device::new(&p.hub).await;
    p.bruno.knows(&accepted).await;
    let ex_peer = Device::new(&p.hub).await;
    p.bruno.knows(&ex_peer).await;
    end_pairing(&p.bruno, &ex_peer).await;

    crate::services::relay_poller::notify_peers_of_new_credentials(
        &p.bruno.state,
        &p.bruno.hub_url,
        &p.bruno.mailbox,
    )
    .await;

    assert_eq!(p.hub.waiting(&accepted), 1, "accepted");
    assert_eq!(p.hub.waiting(&p.alice), 0, "waiting for the owner");
    assert_eq!(p.hub.waiting(&ex_peer), 0, "pairing ended");
}
