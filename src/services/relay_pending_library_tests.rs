//! A library still waiting for the owner's approval gets no book, neither
//! directly nor through the relay. It is told so in an answer the owner
//! sealed, so that nobody else can make it believe it (an address taken over
//! on the local network, for one). Loan requests and their follow-up stay
//! open: the owner already sees and decides those.

use axum::extract::{Json, Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use sea_orm::{ActiveModelTrait, Set};
use serde_json::{Value, json};

use crate::crypto::envelope::ClearMessage;
use crate::services::relay_test_support::{
    Pair, TITLE, ask_bruno_by_relay, ask_bruno_directly, message, paired, set_alice_status,
    set_connection_validation,
};

/// Every message that serves the catalogue.
const CATALOGUE_REQUESTS: [&str; 7] = [
    "book_sync_request",
    "search_request",
    "library_manifest_request",
    "library_page_request",
    "library_search_request",
    "library_browse_request",
    "catalog_delta_request",
];

/// The catalogue requests that come back through the relay with their answer
/// (`library_browse_request` is answered directly only).
const RELAYED_CATALOGUE_REQUESTS: [&str; 6] = [
    "book_sync_request",
    "search_request",
    "library_manifest_request",
    "library_page_request",
    "library_search_request",
    "catalog_delta_request",
];

fn pending_answer() -> Value {
    json!({ "error": "connection_pending" })
}

fn response_type(request_type: &str) -> String {
    request_type.replace("_request", "_response")
}

/// A payload every catalogue handler accepts.
fn catalogue_payload() -> Value {
    json!({ "query": TITLE, "page": 0, "limit": 50, "since": 0 })
}

/// Alice asked Bruno to connect, Bruno validates connections and has not
/// answered yet. Bruno has one public book.
async fn alice_waits_for_bruno() -> Pair {
    let p = paired().await;
    set_connection_validation(&p.bruno, true).await;
    set_alice_status(&p, "pending").await;
    p.bruno.add_book("available").await;
    p
}

fn books_of(answer: &ClearMessage) -> Vec<Value> {
    answer
        .payload
        .get("books")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pending_library_gets_no_book_through_the_relay() {
    let p = alice_waits_for_bruno().await;

    for request in RELAYED_CATALOGUE_REQUESTS {
        let answer = ask_bruno_by_relay(&p, request, catalogue_payload())
            .await
            .unwrap_or_else(|| panic!("{request}: Alice must be told, not left waiting"));
        assert_eq!(answer.message_type, response_type(request), "{request}");
        assert_eq!(answer.payload, pending_answer(), "{request}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pending_library_gets_no_book_on_the_direct_path() {
    let p = alice_waits_for_bruno().await;

    for request in CATALOGUE_REQUESTS {
        let (status, answer) = ask_bruno_directly(&p, request, catalogue_payload()).await;
        assert_eq!(status, StatusCode::OK, "{request}");
        let answer = answer.unwrap_or_else(|| panic!("{request}: the refusal must be sealed"));
        assert_eq!(answer.message_type, response_type(request), "{request}");
        assert_eq!(answer.payload, pending_answer(), "{request}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pending_library_browsing_through_the_relay_gets_no_book() {
    // Browsing is answered directly only: through the relay it gets no
    // answer at all, and must not get one with books.
    let p = alice_waits_for_bruno().await;

    let answer = ask_bruno_by_relay(&p, "library_browse_request", catalogue_payload()).await;

    assert!(
        answer.as_ref().is_none_or(|a| books_of(a).is_empty()),
        "got {answer:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_library_once_accepted_gets_the_catalogue() {
    let p = alice_waits_for_bruno().await;
    set_alice_status(&p, "accepted").await;

    let relayed = ask_bruno_by_relay(&p, "book_sync_request", json!({}))
        .await
        .expect("relayed answer");
    let (_, direct) = ask_bruno_directly(&p, "book_sync_request", json!({})).await;
    let direct = direct.expect("direct answer");

    assert_eq!(books_of(&relayed).len(), 1, "relay: {:?}", relayed.payload);
    assert_eq!(books_of(&direct).len(), 1, "direct: {:?}", direct.payload);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_connection_validation_a_new_pairing_syncs_at_once() {
    let p = paired().await;
    set_connection_validation(&p.bruno, false).await;
    p.bruno.add_book("available").await;

    let answer = ask_bruno_by_relay(&p, "book_sync_request", json!({}))
        .await
        .expect("answer");

    assert_eq!(books_of(&answer).len(), 1, "{:?}", answer.payload);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_left_pending_is_served_once_validation_is_off() {
    // Turning validation off accepts the waiting libraries; should that bulk
    // acceptance miss one, the owner's setting still decides, as for loans.
    let p = alice_waits_for_bruno().await;
    set_connection_validation(&p.bruno, false).await;

    let answer = ask_bruno_by_relay(&p, "book_sync_request", json!({}))
        .await
        .expect("answer");

    assert_eq!(books_of(&answer).len(), 1, "{:?}", answer.payload);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pending_library_can_still_ask_for_a_loan() {
    let p = alice_waits_for_bruno().await;
    let request = p
        .alice
        .ask_for_book(p.bruno_on_alice, "alice-request", 0)
        .await;

    p.alice.deposit(&p.bruno, &request).await;
    p.bruno.poll().await;

    assert_eq!(
        p.bruno.incoming().await,
        vec![(Some("alice-request".to_string()), "pending".to_string())],
        "the owner must see the request"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pending_library_keeps_its_name_and_loan_follow_up() {
    let p = alice_waits_for_bruno().await;

    let avatar = ask_bruno_by_relay(&p, "avatar_sync_request", json!({}))
        .await
        .expect("avatar answer");
    let (_, status) = ask_bruno_directly(
        &p,
        "request_status_query",
        json!({ "requester_request_id": "alice-request" }),
    )
    .await;
    let status = status.expect("status answer");

    assert_ne!(avatar.payload, pending_answer());
    assert!(
        avatar.payload.get("library_name").is_some(),
        "{:?}",
        avatar.payload
    );
    assert_eq!(status.payload.get("status"), Some(&json!("not_found")));
}

#[tokio::test(flavor = "multi_thread")]
async fn accepting_a_pending_library_sends_it_the_credentials_and_the_notice() {
    let p = alice_waits_for_bruno().await;
    let before = p.hub.envelopes(&p.alice).len();

    let status = crate::api::peer::update_peer_status(
        State(p.bruno.state.clone()),
        Path(p.alice_on_bruno),
        Json(serde_json::from_value(json!({ "status": "active" })).expect("payload")),
    )
    .await
    .into_response()
    .status();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        notices_to_alice_since(&p, before).await,
        vec!["relay_credential_update", "catalog_changed"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn turning_validation_off_sends_waiting_libraries_the_credentials_and_the_notice() {
    let p = alice_waits_for_bruno().await;
    let before = p.hub.envelopes(&p.alice).len();
    set_connection_validation(&p.bruno, false).await;

    let status = crate::api::peer::auto_approve_all_peers(State(p.bruno.state.clone()))
        .await
        .into_response()
        .status();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        notices_to_alice_since(&p, before).await,
        vec!["relay_credential_update", "catalog_changed"]
    );
}

/// The messages Bruno left for Alice after the first `before` ones. Notices
/// leave in the background: waits up to five seconds for the two of them.
async fn notices_to_alice_since(p: &Pair, before: usize) -> Vec<String> {
    let mut waited = 0;
    while p.hub.envelopes(&p.alice).len() < before + 2 && waited < 50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        waited += 1;
    }
    p.alice
        .read_from(&p.hub, &p.bruno, before)
        .into_iter()
        .map(|m| m.message_type)
        .collect()
}

/// A book of Bruno's in Alice's copy of his catalogue.
async fn alice_caches_a_book_of_bruno(p: &Pair) {
    crate::models::peer_book::ActiveModel {
        peer_id: Set(p.bruno_on_alice),
        remote_book_id: Set("copied-before-the-update".to_string()),
        title: Set(TITLE.to_string()),
        synced_at: Set(chrono::Utc::now().to_rfc3339()),
        owned: Set(true),
        ..Default::default()
    }
    .insert(&p.alice.db)
    .await
    .expect("cache book");
}

async fn alice_cached_books_of_bruno(p: &Pair) -> u64 {
    use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
    crate::models::peer_book::Entity::find()
        .filter(crate::models::peer_book::Column::PeerId.eq(p.bruno_on_alice))
        .count(&p.alice.db)
        .await
        .expect("count cache")
}

/// Alice asks Bruno for his catalogue through the relay and collects the answer.
async fn alice_syncs_bruno_by_relay(p: &Pair) {
    let request = p.alice.request("book_sync_request", json!({}), 0);
    p.alice.deposit(&p.bruno, &request).await;
    p.bruno.poll().await;
    p.alice.poll().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_library_forgets_the_catalogue_it_copied() {
    let p = alice_waits_for_bruno().await;
    alice_caches_a_book_of_bruno(&p).await;

    alice_syncs_bruno_by_relay(&p).await;

    assert_eq!(alice_cached_books_of_bruno(&p).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_library_keeps_its_copy_of_the_catalogue() {
    let p = alice_waits_for_bruno().await;
    set_alice_status(&p, "accepted").await;
    alice_caches_a_book_of_bruno(&p).await;

    alice_syncs_bruno_by_relay(&p).await;

    assert_eq!(alice_cached_books_of_bruno(&p).await, 1);
}

async fn alice_delta_cursor_of_bruno(p: &Pair) -> Option<i32> {
    p.alice
        .peer_row(p.bruno_on_alice)
        .await
        .expect("bruno row")
        .last_delta_cursor
}

async fn set_alice_delta_cursor_of_bruno(p: &Pair, cursor: i32) {
    crate::services::peer_delta_sync::set_peer_last_delta_cursor(
        &p.alice.db,
        p.bruno_on_alice,
        cursor.into(),
    )
    .await
    .expect("set cursor");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_library_starts_over_once_accepted() {
    // The copy is gone: once accepted, the next delta sync must start from
    // the beginning, not from where the old copy stopped.
    let p = alice_waits_for_bruno().await;
    alice_caches_a_book_of_bruno(&p).await;
    set_alice_delta_cursor_of_bruno(&p, 42).await;

    alice_syncs_bruno_by_relay(&p).await;

    assert_eq!(alice_delta_cursor_of_bruno(&p).await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delta_sync_refused_for_approval_leaves_no_cursor() {
    let p = alice_waits_for_bruno().await;
    set_alice_delta_cursor_of_bruno(&p, 42).await;

    // Alice's delta sync waits for Bruno's answer through the relay while
    // both devices collect their mail.
    let sync = tokio::spawn({
        let state = p.alice.state.clone();
        let bruno = p.bruno_on_alice;
        async move { crate::services::peer_delta_sync::fetch_and_apply_peer_delta(&state, bruno).await }
    });
    while !sync.is_finished() {
        p.bruno.poll().await;
        p.alice.poll().await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    assert_eq!(
        sync.await.expect("task"),
        Ok(crate::services::peer_delta_sync::DeltaSyncOutcome::ConnectionPending)
    );
    assert_eq!(alice_delta_cursor_of_bruno(&p).await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_refusal_nobody_waits_for_leaves_the_cache_alone() {
    // Sealed before Bruno accepted Alice, collected after: the catalogue
    // Alice copied since then is valid.
    let p = paired().await;
    alice_caches_a_book_of_bruno(&p).await;
    let late = message(
        "book_sync_response",
        pending_answer(),
        10 * crate::services::relay_test_support::MINUTE,
    );

    p.bruno.deposit(&p.alice, &late).await;
    p.alice.poll().await;

    assert_eq!(alice_cached_books_of_bruno(&p).await, 1);
}
