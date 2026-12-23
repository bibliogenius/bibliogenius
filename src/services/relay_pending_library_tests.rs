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

/// Bruno ended the pairing with Alice, Alice asked again, and Bruno has not
/// answered: her row is back, waiting, under the mark of the ended pairing.
/// Bruno has one public book.
async fn alice_asks_again_after_bruno_ended_the_pairing(validation: bool) -> Pair {
    let p = paired().await;
    set_connection_validation(&p.bruno, validation).await;
    set_alice_status(&p, "pending").await;
    crate::services::hub_catalog_readers::record_pairing_end(
        &p.bruno.db,
        Some(p.alice.uuid.as_str()),
        Some(p.alice.ed_hex.as_str()),
    )
    .await
    .expect("pairing end");
    p.bruno.add_book("available").await;
    p
}

#[tokio::test(flavor = "multi_thread")]
async fn a_library_asking_again_after_an_ended_pairing_is_told_it_waits_directly() {
    // With or without connection validation: the owner ended this pairing,
    // only the owner lets the library back in.
    for validation in [true, false] {
        let p = alice_asks_again_after_bruno_ended_the_pairing(validation).await;

        for request in CATALOGUE_REQUESTS {
            let (status, answer) = ask_bruno_directly(&p, request, catalogue_payload()).await;
            assert_eq!(status, StatusCode::OK, "{request}, validation {validation}");
            let answer = answer.unwrap_or_else(|| panic!("{request}: the answer must be sealed"));
            assert_eq!(answer.message_type, response_type(request), "{request}");
            assert_eq!(answer.payload, pending_answer(), "{request}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_library_asking_again_after_an_ended_pairing_is_told_it_waits_through_the_relay() {
    for validation in [true, false] {
        let p = alice_asks_again_after_bruno_ended_the_pairing(validation).await;

        for request in RELAYED_CATALOGUE_REQUESTS {
            let answer = ask_bruno_by_relay(&p, request, catalogue_payload())
                .await
                .unwrap_or_else(|| panic!("{request}, validation {validation}: no answer"));
            assert_eq!(answer.message_type, response_type(request), "{request}");
            assert_eq!(answer.payload, pending_answer(), "{request}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn after_an_ended_pairing_nothing_but_the_catalogue_is_answered() {
    for validation in [true, false] {
        let p = alice_asks_again_after_bruno_ended_the_pairing(validation).await;

        for request in [
            "loan_request",
            "avatar_sync_request",
            "request_status_query",
            "relay_credentials_request",
        ] {
            let (status, answer) = ask_bruno_directly(&p, request, json!({})).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{request}");
            assert!(answer.is_none(), "{request}: got {answer:?}");
        }
        let relayed = ask_bruno_by_relay(&p, "avatar_sync_request", json!({})).await;
        assert!(relayed.is_none(), "got {relayed:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ex_peer_whose_row_reads_accepted_stays_refused() {
    // The mark still stands on an accepted row: the owner did not accept it.
    let p = alice_asks_again_after_bruno_ended_the_pairing(true).await;
    set_alice_status(&p, "accepted").await;

    let (status, answer) = ask_bruno_directly(&p, "book_sync_request", json!({})).await;
    let relayed = ask_bruno_by_relay(&p, "book_sync_request", json!({})).await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(answer.is_none(), "got {answer:?}");
    assert!(relayed.is_none(), "got {relayed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn answering_an_ex_peer_through_the_relay_keeps_its_stored_mailbox() {
    // The answer goes where the request asks; what Bruno stores of a library
    // he has not let back in does not follow it.
    let p = alice_asks_again_after_bruno_ended_the_pairing(true).await;
    let row = p.bruno.peer_row(p.alice_on_bruno).await.expect("alice row");
    let mut active: crate::models::peer::ActiveModel = row.into();
    active.mailbox_id = Set(Some("stored-before".to_string()));
    active.update(&p.bruno.db).await.expect("update alice row");

    let answer = ask_bruno_by_relay(&p, "book_sync_request", json!({})).await;

    assert_eq!(answer.expect("answer").payload, pending_answer());
    let row = p.bruno.peer_row(p.alice_on_bruno).await.expect("alice row");
    assert_eq!(row.mailbox_id.as_deref(), Some("stored-before"));
}

/// A book of the library `node_id` in Alice's copy of the hub catalogues.
/// Those rows belong to no peer: they are written with the foreign key off,
/// as the hub catalogue cache does.
async fn alice_caches_a_hub_book_of(p: &Pair, node_id: &str) {
    use sea_orm::ConnectionTrait;
    p.alice
        .db
        .execute_unprepared("PRAGMA foreign_keys = OFF")
        .await
        .expect("foreign keys off");
    crate::models::peer_book::ActiveModel {
        peer_id: Set(0),
        node_id: Set(Some(node_id.to_string())),
        remote_book_id: Set(format!("hub-copy-{node_id}")),
        title: Set(TITLE.to_string()),
        synced_at: Set(chrono::Utc::now().to_rfc3339()),
        owned: Set(true),
        ..Default::default()
    }
    .insert(&p.alice.db)
    .await
    .expect("cache hub book");
    p.alice
        .db
        .execute_unprepared("PRAGMA foreign_keys = ON")
        .await
        .expect("foreign keys on");
}

async fn alice_hub_books_of(p: &Pair, node_id: &str) -> u64 {
    use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
    crate::models::peer_book::Entity::find()
        .filter(crate::models::peer_book::Column::PeerId.eq(0))
        .filter(crate::models::peer_book::Column::NodeId.eq(node_id))
        .count(&p.alice.db)
        .await
        .expect("count hub copy")
}

/// Alice is registered on the hub of the pair, so she can ask it who
/// publishes what. The hub address is process-wide, hence `#[serial]` on
/// every test that calls this.
async fn alice_can_ask_the_hub(p: &Pair) {
    use sea_orm::ConnectionTrait;
    p.alice
        .db
        .execute_unprepared(
            "INSERT INTO hub_directory_config (id, node_id, write_token, created_at, updated_at)
             VALUES (1, 'alice-node', 'alice-token', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .await
        .expect("register alice on the hub");
    unsafe { std::env::set_var("HUB_URL", &p.alice.hub_url) };
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial]
async fn a_waiting_library_forgets_the_hub_copy_of_that_catalogue_only() {
    const OTHER: &str = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    let p = alice_waits_for_bruno().await;
    alice_can_ask_the_hub(&p).await;
    p.hub.publish_profile(&p.bruno.uuid, &p.bruno.x_hex).await;
    alice_caches_a_hub_book_of(&p, &p.bruno.uuid).await;
    alice_caches_a_hub_book_of(&p, OTHER).await;

    alice_syncs_bruno_by_relay(&p).await;

    assert_eq!(alice_hub_books_of(&p, &p.bruno.uuid).await, 0);
    assert_eq!(alice_hub_books_of(&p, OTHER).await, 1);
}

/// The library uuid of a peer is only what it declared: the hub copy filed
/// under it goes only when the hub publishes that peer's pinned key there.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial]
async fn a_hub_copy_published_under_another_key_is_kept() {
    let p = alice_waits_for_bruno().await;
    alice_can_ask_the_hub(&p).await;
    p.hub.publish_profile(&p.bruno.uuid, &p.alice.x_hex).await;
    alice_caches_a_hub_book_of(&p, &p.bruno.uuid).await;

    alice_syncs_bruno_by_relay(&p).await;

    assert_eq!(alice_hub_books_of(&p, &p.bruno.uuid).await, 1);
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial]
async fn a_hub_copy_the_hub_does_not_vouch_for_is_kept() {
    let p = alice_waits_for_bruno().await;
    alice_can_ask_the_hub(&p).await;
    alice_caches_a_hub_book_of(&p, &p.bruno.uuid).await;

    alice_syncs_bruno_by_relay(&p).await;

    assert_eq!(alice_hub_books_of(&p, &p.bruno.uuid).await, 1);
}

/// Bruno ends the pairing: his notice reaches Alice through the relay.
async fn bruno_leaves_alice(p: &Pair) {
    let disconnect = message("peer_disconnect", json!({}), 0);
    p.bruno.deposit(&p.alice, &disconnect).await;
    p.alice.poll().await;
    assert!(
        p.alice.peer_row(p.bruno_on_alice).await.is_none(),
        "the notice removes the peer"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial]
async fn a_library_left_by_its_peer_forgets_the_hub_copy_of_that_catalogue_only() {
    const OTHER: &str = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    let p = paired().await;
    alice_can_ask_the_hub(&p).await;
    p.hub.publish_profile(&p.bruno.uuid, &p.bruno.x_hex).await;
    alice_caches_a_hub_book_of(&p, &p.bruno.uuid).await;
    alice_caches_a_hub_book_of(&p, OTHER).await;

    bruno_leaves_alice(&p).await;

    assert_eq!(alice_hub_books_of(&p, &p.bruno.uuid).await, 0);
    assert_eq!(alice_hub_books_of(&p, OTHER).await, 1);
}

/// Same rule as for a waiting library: a peer that leaves cannot have the
/// copy of a catalogue removed by naming a library that is not its own.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial]
async fn a_peer_leaving_under_a_uuid_the_hub_gives_another_key_keeps_that_copy() {
    let p = paired().await;
    alice_can_ask_the_hub(&p).await;
    p.hub.publish_profile(&p.bruno.uuid, &p.alice.x_hex).await;
    alice_caches_a_hub_book_of(&p, &p.bruno.uuid).await;

    bruno_leaves_alice(&p).await;

    assert_eq!(alice_hub_books_of(&p, &p.bruno.uuid).await, 1);
}

async fn alice_refuses_bruno(p: &Pair) {
    let status = crate::api::peer::update_peer_status(
        State(p.alice.state.clone()),
        Path(p.bruno_on_alice),
        Json(serde_json::from_value(json!({ "status": "rejected" })).expect("payload")),
    )
    .await
    .into_response()
    .status();
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial]
async fn refusing_a_library_forgets_the_hub_copy_of_its_catalogue() {
    let p = paired().await;
    alice_can_ask_the_hub(&p).await;
    p.hub.publish_profile(&p.bruno.uuid, &p.bruno.x_hex).await;
    alice_caches_a_hub_book_of(&p, &p.bruno.uuid).await;

    alice_refuses_bruno(&p).await;

    assert_eq!(alice_hub_books_of(&p, &p.bruno.uuid).await, 0);
}

/// A requester only declared its uuid: refusing one that named a library
/// the hub gives another key leaves the copy of that library alone.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial]
async fn refusing_a_library_under_a_uuid_the_hub_gives_another_key_keeps_that_copy() {
    let p = paired().await;
    alice_can_ask_the_hub(&p).await;
    p.hub.publish_profile(&p.bruno.uuid, &p.alice.x_hex).await;
    alice_caches_a_hub_book_of(&p, &p.bruno.uuid).await;

    alice_refuses_bruno(&p).await;

    assert_eq!(alice_hub_books_of(&p, &p.bruno.uuid).await, 1);
}

/// The same notice on the direct path, signed with the key the two libraries share.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial]
async fn a_signed_notice_that_a_peer_left_forgets_the_hub_copy_of_its_catalogue() {
    let p = paired().await;
    alice_can_ask_the_hub(&p).await;
    p.hub.publish_profile(&p.bruno.uuid, &p.bruno.x_hex).await;
    alice_caches_a_hub_book_of(&p, &p.bruno.uuid).await;
    let timestamp = chrono::Utc::now().to_rfc3339();
    let hmac = crate::crypto::key_exchange::compute_disconnect_hmac(
        p.bruno
            .state
            .crypto_service()
            .expect("crypto")
            .identity()
            .x25519_static_secret(),
        &p.alice.x25519,
        &p.bruno.uuid,
        &timestamp,
    );

    let status = crate::api::peer::receive_disconnect_notification(
        State(p.alice.state.clone()),
        Json(
            serde_json::from_value(json!({
                "peer_url": "",
                "library_uuid": p.bruno.uuid,
                "timestamp": timestamp,
                "hmac": hex::encode(hmac),
            }))
            .expect("payload"),
        ),
    )
    .await
    .into_response()
    .status();

    assert_eq!(status, StatusCode::OK);
    assert!(p.alice.peer_row(p.bruno_on_alice).await.is_none());
    assert_eq!(alice_hub_books_of(&p, &p.bruno.uuid).await, 0);
}
