//! Two backends against the disposable dev hub, with assertions on the
//! captured log lines, the local databases and the hub database. Today:
//! the smoke scenario (mailboxes, profiles, a clear push), the pairing
//! over the LAN, the ended-pairing mark and the ex-peer held back, the
//! encrypted catalog with its wraps, the wraps sent again after a real
//! 304, the rotation after a reader left and after the owner removed an
//! offline reader, and the withdrawal of a registration (ADR-073 D4): what
//! the hub keeps, the silence that follows, the LAN that keeps working,
//! registering again, a hub that does not answer, and the answer the hub
//! gives for a profile it already deleted; and a borrow request between the
//! two paired libraries, accepted over the LAN, accepted while the borrower
//! is offline (the confirmation through the relay), and refused at once for
//! a book already out; and a borrow request through the hub between a
//! follower and a library it is not paired with, sealed for the two of
//! them (ADR-076), whose acceptance records the loan on both devices, is
//! refused without an available copy, and records nothing for a request
//! sent in clear (ADR-078); and a cover photo sent encrypted (ADR-077),
//! read through the hub by the reader that holds the wrap while the owner
//! is off the local network, closed to it after a rotation, and named by
//! an answer that came back through the relay.
//!
//! Not part of `cargo test`: the target needs the `it-loopback` feature and
//! a hub started with `make it-up` in bibliogenius-hub.
//!
//!   cargo test --features it-loopback --test two_instances_hub
//!
//! Every test is serial: the hub is shared, and so is `HUB_URL`. Every test
//! runs on the multi-thread runtime: the E2EE nonce store blocks in place.

mod harness;

use std::time::Duration;

use harness::{Hub, Instance, Logs, entry, logs};
use rust_lib_app::services::catalog_notification::schedule_catalog_changed_notification;
use rust_lib_app::services::hub_borrow_loans::BorrowLoanLabels;
use rust_lib_app::services::hub_catalog_readers::pairing_ended;
use rust_lib_app::services::hub_directory_service::{HubDirectoryService, PushCatalogOutcome};
use rust_lib_app::services::hub_gate;
use rust_lib_app::services::hub_withdrawal::{HubRegistration, WithdrawalOutcome, withdraw};
use rust_lib_app::services::profile_notification::schedule_profile_changed_notification;
use sea_orm::{ConnectionTrait, Statement};
use serial_test::serial;

/// The relay answer wait of the tests: long enough for a deposit, short
/// enough that a message nobody answers does not stall the test.
const RELAY_WAIT: Duration = Duration::from_secs(2);

/// A clean hub and two fresh backends, the log capture emptied.
async fn two_libraries() -> (Hub, &'static Logs, Instance, Instance) {
    let hub = Hub::from_env();
    hub.require_ready().await;
    hub.reset().await;
    let logs = logs();
    logs.clear();
    let owner = Instance::start("owner").await;
    let reader = Instance::start("reader").await;
    (hub, logs, owner, reader)
}

/// Two libraries on the hub, each with a mailbox and a profile, the owner
/// listed with approval required, and paired with each other over the LAN
/// (the owner scanned the reader).
async fn paired_libraries() -> (Hub, &'static Logs, Instance, Instance) {
    let (hub, logs, owner, reader) = two_libraries().await;
    owner.setup_relay(&hub).await;
    reader.setup_relay(&hub).await;
    owner.register("Owner library", true, true).await;
    reader.register("Reader library", false, false).await;
    owner.pair_with(&reader).await;
    (hub, logs, owner, reader)
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn two_libraries_get_a_mailbox_and_a_profile_then_one_pushes_in_clear() {
    let (hub, logs, owner, reader) = two_libraries().await;
    for instance in [&owner, &reader] {
        let status = reqwest::get(format!("{}/api/health", instance.url()))
            .await
            .expect("backend answers")
            .status();
        assert!(status.is_success(), "[{}] health: {status}", instance.name);
    }

    owner.setup_relay(&hub).await;
    reader.setup_relay(&hub).await;
    logs.wait_for(
        "directory config preserved (hub unchanged)",
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(hub.psql("SELECT count(*) FROM relay_mailboxes").await, "2");

    owner.register("Owner library", true, true).await;
    reader.register("Reader library", false, false).await;
    let profiles = hub
        .psql(&format!(
            "SELECT node_id, is_listed, requires_approval FROM library_profiles
              WHERE node_id IN ('{}', '{}') ORDER BY display_name",
            owner.node_id(),
            reader.node_id()
        ))
        .await;
    assert_eq!(
        profiles,
        format!("{}|t|t\n{}|f|f", owner.node_id(), reader.node_id())
    );

    let (count, outcome) = owner
        .push(
            vec![
                entry("9782264024848", "Martin Eden"),
                entry("", "Untitled draft"),
            ],
            false,
        )
        .await;
    assert_eq!((count, outcome), (2, PushCatalogOutcome::Pushed));
    let line = logs
        .wait_for("hub catalog sync outcome", Duration::from_secs(2))
        .await;
    assert!(
        line.contains("outcome=Pushed") && line.contains("encrypted=false"),
        "{line}"
    );
    // C1: what the hub stores for a clear push.
    let stored = hub
        .psql(&format!(
            "SELECT coalesce(catalog_format, ''), (catalog_payload ILIKE '%Martin Eden%')
               FROM cached_catalogs WHERE node_id = '{}'",
            owner.node_id()
        ))
        .await;
    assert_eq!(stored, "|t", "no format, the title readable");
    let cfg = HubDirectoryService::get_config(&owner.db)
        .await
        .unwrap()
        .expect("registered");
    assert!(
        cfg.last_catalog_pushed_at.is_some(),
        "a confirmed push is remembered locally"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn pairing_over_the_lan_exchanges_keys_and_e2ee_messages() {
    let (_hub, logs, owner, reader) = paired_libraries().await;

    let reader_on_owner = owner
        .peer_row(reader.node_id())
        .await
        .expect("the owner stored the reader");
    assert_eq!(reader_on_owner.connection_status, "accepted");
    assert!(
        reader_on_owner.key_exchange_done,
        "keys exchanged on the owner"
    );
    assert_eq!(reader_on_owner.url, reader.url());
    let owner_on_reader = reader
        .peer_row(owner.node_id())
        .await
        .expect("the reader stored the owner");
    assert_eq!(owner_on_reader.connection_status, "accepted");
    assert!(
        owner_on_reader.key_exchange_done,
        "keys exchanged on the reader"
    );
    assert!(
        owner_on_reader.mailbox_id.is_some() && owner_on_reader.relay_write_token.is_some(),
        "the handshake carried the owner's relay credentials"
    );
    let created = logs
        .wait_for("Peer: Created new peer 'owner'", Duration::from_secs(1))
        .await;
    assert!(
        created.contains("e2ee=true") && created.contains("status=accepted"),
        "{created}"
    );

    // A real exchange under the exchanged keys, direct over the LAN.
    let reply = reader
        .send_e2ee(
            &owner_on_reader,
            "book_sync_request",
            serde_json::json!({}),
            RELAY_WAIT,
        )
        .await
        .expect("send")
        .expect("E2EE path taken")
        .expect("answered directly");
    assert_eq!(reply.message_type, "book_sync_response");
    // By row id: the background sync renames the row after the library
    // name the peer announces.
    let received = logs
        .wait_for(
            "E2EE: Received 'book_sync_request' from peer",
            Duration::from_secs(1),
        )
        .await;
    assert!(
        received.ends_with(&format!("({})", reader_on_owner.id)),
        "{received}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_ended_pairing_holds_the_ex_peer_back_until_the_owner_accepts_it_again() {
    let (_hub, logs, owner, reader) = paired_libraries().await;
    let reader_on_owner = owner.peer_row(reader.node_id()).await.expect("paired");
    let reader_short = &reader.library_uuid[..8];

    // The owner removes the reader: the mark is set with the row deleted,
    // the reader learns it over the LAN and drops the owner. The handler
    // notifies the reader before deleting locally; the reader then asks the
    // owner to confirm, and the deletion has taken the pool's single
    // connection long before that round trip lands.
    owner.delete_peer(reader_on_owner.id).await;
    let ended = logs
        .wait_for(
            &format!("pairing with {reader_short} ended"),
            Duration::from_secs(1),
        )
        .await;
    // Due because a departure is counted even for a library that never was
    // on the readers list (no wrap was ever handed out here): the row is
    // the mark alone, revoked with no pinned key.
    assert!(ended.contains("catalog key rotation due"), "{ended}");
    assert_eq!(
        owner.catalog_reader(reader.node_id()).await,
        Some((Some("pairing ended".to_string()), String::new())),
        "the mark is a revoked row without a key"
    );
    assert!(
        pairing_ended(&owner.db, Some(reader.node_id()), None)
            .await
            .unwrap(),
        "the mark is set"
    );
    assert!(
        owner.peer_row(reader.node_id()).await.is_none(),
        "the owner's row of the reader is gone"
    );
    logs.wait_for(
        "removed via disconnect notification",
        Duration::from_secs(5),
    )
    .await;
    assert!(
        reader.peer_row(owner.node_id()).await.is_none(),
        "the reader dropped the owner on the disconnect notice"
    );

    // The ex-peer pairs again on its own: it waits for the owner although
    // connection validation is off, and the mark stays.
    reader.pair_with(&owner).await;
    let created = logs
        .wait_for("Peer: Created new peer 'reader'", Duration::from_secs(1))
        .await;
    assert!(created.contains("status=pending"), "{created}");
    let reader_on_owner = owner.peer_row(reader.node_id()).await.expect("pending row");
    assert_eq!(reader_on_owner.connection_status, "pending");
    assert!(
        pairing_ended(&owner.db, Some(reader.node_id()), None)
            .await
            .unwrap(),
        "the mark survives the new request"
    );

    // Asking for the catalogue, it is told that it waits, in a sealed
    // answer without a book...
    let owner_on_reader = reader.peer_row(owner.node_id()).await.expect("owner row");
    let waiting = reader
        .send_e2ee(
            &owner_on_reader,
            "book_sync_request",
            serde_json::json!({}),
            RELAY_WAIT,
        )
        .await
        .expect("send")
        .expect("E2EE path taken")
        .expect("answered directly");
    assert_eq!(
        waiting.payload,
        serde_json::json!({ "error": "connection_pending" }),
        "{:?}",
        waiting.payload
    );
    // ...its other messages are refused on the LAN (403, no relay fallback)...
    let direct = reader
        .send_e2ee(
            &owner_on_reader,
            "avatar_sync_request",
            serde_json::json!({}),
            RELAY_WAIT,
        )
        .await;
    assert!(direct.is_err(), "refused: {direct:?}");
    logs.wait_for(
        &format!(
            "E2EE: refused avatar_sync_request from peer {} whose pairing was ended",
            reader_on_owner.id
        ),
        Duration::from_secs(1),
    )
    .await;
    // ...and dropped when they come through the relay.
    reader.state.mark_peer_direct_failed(owner_on_reader.id);
    let relayed = reader
        .send_e2ee(
            &owner_on_reader,
            "avatar_sync_request",
            serde_json::json!({}),
            RELAY_WAIT,
        )
        .await
        .expect("deposited in the owner's mailbox");
    assert!(matches!(relayed, Some(None)), "no answer comes back");
    owner.poll_relay().await;
    logs.wait_for(
        &format!(
            "Relay poller: dropped 'avatar_sync_request' from peer {} whose pairing was ended",
            reader_on_owner.id
        ),
        Duration::from_secs(1),
    )
    .await;

    // The owner accepts the request: the mark is lifted with it, and the
    // next message goes through.
    owner.accept_peer(reader_on_owner.id).await;
    logs.wait_for(
        "ended pairing restored by the owner",
        Duration::from_secs(1),
    )
    .await;
    assert!(
        !pairing_ended(&owner.db, Some(reader.node_id()), None)
            .await
            .unwrap(),
        "the mark is lifted"
    );
    reader.state.clear_peer_direct_failed(owner_on_reader.id);
    let reply = reader
        .send_e2ee(
            &owner_on_reader,
            "book_sync_request",
            serde_json::json!({}),
            RELAY_WAIT,
        )
        .await
        .expect("send")
        .expect("E2EE path taken")
        .expect("answered directly");
    assert_eq!(reply.message_type, "book_sync_response");
}

/// A two-entry catalog with one well-known title. Built once per test:
/// every call draws new book ids, and a catalog with other ids is another
/// catalog for the hub.
fn small_catalog() -> Vec<rust_lib_app::services::hub_directory_service::CatalogEntry> {
    vec![
        entry("9782264024848", "Martin Eden"),
        entry("9782070360024", "The Stranger"),
    ]
}

/// Waits until the hub shows `follower`'s follow of `followed` without a
/// wrap: a withdrawal runs in the background of the owner's gesture.
async fn wait_for_wrap_withdrawn(hub: &Hub, follower: &str, followed: &str) -> String {
    let started = std::time::Instant::now();
    loop {
        let (status, wrap) = hub
            .follow_state(follower, followed)
            .await
            .expect("the follow is still on the hub");
        if wrap.is_empty() {
            return status;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wrap was not withdrawn within 5 s"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn encrypted_push_wraps_the_reader_rewraps_after_a_real_304_and_rotates_when_it_leaves() {
    let (hub, logs, owner, reader) = paired_libraries().await;
    let reader_short = &reader.library_uuid[..8];
    let catalog = small_catalog();
    reader.follow(&owner).await;
    owner.approve_follow_from(reader.node_id()).await;

    // First encrypted push: the key is made, the paired follower joins the
    // readers list and receives its wrap, the hub stores a ciphertext.
    let (count, outcome) = owner.push(catalog.clone(), true).await;
    assert_eq!((count, outcome), (2, PushCatalogOutcome::Pushed));
    logs.wait_for(
        &format!("catalog reader {reader_short} let in ("),
        Duration::from_secs(1),
    )
    .await;
    let (format, key_id, payload) = hub
        .catalog_fingerprint(owner.node_id())
        .await
        .expect("a catalog on the hub");
    assert_eq!(format, "e2ee-v1");
    assert_eq!(key_id.len(), 32, "a 128-bit key id in the blob header");
    assert!(
        !hub.catalog_shows(owner.node_id(), "Martin Eden").await,
        "no title in clear on the hub"
    );
    let (status, wrap) = hub
        .follow_state(reader.node_id(), owner.node_id())
        .await
        .expect("the follow");
    assert_eq!(status, "active");
    assert!(!wrap.is_empty(), "the reader holds a wrap");
    let titles: Vec<String> = reader
        .read_catalog(&owner)
        .await
        .expect("the reader opens the catalog")
        .into_iter()
        .map(|e| e.title)
        .collect();
    assert!(titles.contains(&"Martin Eden".to_string()), "{titles:?}");

    // A12: the local push state is lost, the same catalog goes out again,
    // the hub answers 304 and the wraps are handed out once more.
    owner.forget_push_state().await;
    let (_, outcome) = owner.push(catalog.clone(), true).await;
    assert_eq!(outcome, PushCatalogOutcome::SkippedRemote, "a real 304");
    logs.wait_for("outcome=SkippedRemote", Duration::from_secs(1))
        .await;
    assert!(
        logs.line_with("catalog key wraps not delivered").is_none(),
        "the wraps went out"
    );
    let (_, key_id_after_304, payload_after_304) = hub
        .catalog_fingerprint(owner.node_id())
        .await
        .expect("still stored");
    assert_eq!(payload_after_304, payload, "the hub kept its ciphertext");
    assert_eq!(key_id_after_304, key_id, "same key");
    let (_, wrap_after_304) = hub
        .follow_state(reader.node_id(), owner.node_id())
        .await
        .expect("the follow");
    assert_ne!(wrap_after_304, wrap, "a fresh wrap of the same key");
    assert!(
        reader
            .read_catalog(&owner)
            .await
            .expect("the fresh wrap opens the kept ciphertext")
            .iter()
            .any(|e| e.title == "Martin Eden"),
        "the reader still reads after the owner lost its push state"
    );

    // A9: the reader unfollows; the next encrypted push rotates the key
    // first and the ex-reader cannot read the new ciphertext.
    reader.unfollow(&owner).await;
    let (_, outcome) = owner.push(catalog, true).await;
    assert_eq!(
        outcome,
        PushCatalogOutcome::Pushed,
        "a new key, a new digest"
    );
    let revoked = logs
        .wait_for(
            &format!("catalog reader {reader_short} revoked (follower left)"),
            Duration::from_secs(1),
        )
        .await;
    assert!(revoked.contains("key rotation due"), "{revoked}");
    logs.wait_for(
        "catalog key rotated after a reader left",
        Duration::from_secs(1),
    )
    .await;
    let (_, key_id_rotated, payload_rotated) = hub
        .catalog_fingerprint(owner.node_id())
        .await
        .expect("still stored");
    assert_ne!(key_id_rotated, key_id, "another key in the blob header");
    assert_ne!(payload_rotated, payload);
    assert!(
        hub.follow_state(reader.node_id(), owner.node_id())
            .await
            .is_none(),
        "the follow is gone from the hub"
    );
    // Back as a follower before any new push: the hub serves the new
    // ciphertext, and the reader holds no wrap of the key it is under.
    reader.follow(&owner).await;
    owner.approve_follow_from(reader.node_id()).await;
    assert_eq!(
        hub.follow_state(reader.node_id(), owner.node_id())
            .await
            .expect("the follow is back"),
        ("active".to_string(), String::new()),
        "no wrap until the next push"
    );
    assert!(
        reader.read_catalog(&owner).await.is_err(),
        "the ex-reader cannot open the ciphertext under the new key"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn removing_an_offline_reader_withdraws_its_wrap_and_rotates_without_its_help() {
    let (hub, logs, owner, reader) = paired_libraries().await;
    let reader_short = &reader.library_uuid[..8];
    let catalog = small_catalog();
    reader.follow(&owner).await;
    owner.approve_follow_from(reader.node_id()).await;
    let (_, outcome) = owner.push(catalog.clone(), true).await;
    assert_eq!(outcome, PushCatalogOutcome::Pushed);
    let (_, key_id, payload) = hub
        .catalog_fingerprint(owner.node_id())
        .await
        .expect("a catalog on the hub");
    let (_, wrap) = hub
        .follow_state(reader.node_id(), owner.node_id())
        .await
        .expect("the follow");
    assert!(!wrap.is_empty(), "the reader holds a wrap");

    // N1a: the reader is unreachable; the owner removes it. The wrap is
    // withdrawn at once, the departure is counted, and the follow the
    // reader cannot drop itself stays active on the hub.
    reader.go_offline();
    let reader_on_owner = owner.peer_row(reader.node_id()).await.expect("paired");
    owner.delete_peer(reader_on_owner.id).await;
    let ended = logs
        .wait_for(
            &format!("pairing with {reader_short} ended"),
            Duration::from_secs(1),
        )
        .await;
    assert!(ended.contains("catalog key rotation due"), "{ended}");
    let status = wait_for_wrap_withdrawn(&hub, reader.node_id(), owner.node_id()).await;
    assert_eq!(status, "active", "the reader never unfollowed");

    // The next encrypted push rotates and hands no wrap to the ex-reader.
    let (_, outcome) = owner.push(catalog, true).await;
    assert_eq!(outcome, PushCatalogOutcome::Pushed);
    logs.wait_for(
        "catalog key rotated after a reader left",
        Duration::from_secs(1),
    )
    .await;
    let (_, key_id_rotated, payload_rotated) = hub
        .catalog_fingerprint(owner.node_id())
        .await
        .expect("still stored");
    assert_ne!(key_id_rotated, key_id, "another key in the blob header");
    assert_ne!(payload_rotated, payload, "a new ciphertext");
    let (status, wrap_after) = hub
        .follow_state(reader.node_id(), owner.node_id())
        .await
        .expect("the follow");
    assert_eq!(status, "active");
    assert_eq!(wrap_after, "", "no wrap of the new key for the ex-reader");
    assert_eq!(
        logs.text()
            .matches(&format!("catalog reader {reader_short} let in ("))
            .count(),
        1,
        "let in once, at the first push, never again"
    );
}

// ── Withdrawing the registration (ADR-073 D4) ───────────────────────────

/// What the app names when the user withdraws: the library id and the
/// mailbox it reads on the device at that moment.
async fn named_registration(instance: &Instance) -> HubRegistration {
    HubRegistration {
        node_id: HubDirectoryService::get_config(&instance.db)
            .await
            .expect("registration readable")
            .map(|row| row.node_id),
        mailbox_uuid: instance.relay_config().await.map(|row| row.mailbox_uuid),
    }
}

/// The withdrawal the settings run through the FFI, on this instance.
async fn withdraw_registration(instance: &Instance, named: &HubRegistration) -> WithdrawalOutcome {
    withdraw(
        &instance.db,
        Some(instance.state.relay_poll_lock().as_ref()),
        &instance.svc,
        &instance.key_store,
        named,
    )
    .await
    .unwrap_or_else(|e| panic!("[{}] withdrawal failed: {e:?}", instance.name))
}

/// What the hub holds of `node_id` and of `mailbox`: profile, catalog,
/// follows in either direction, mailbox.
async fn hub_holds(hub: &Hub, node_id: &str, mailbox: &str) -> String {
    hub.psql(&format!(
        "SELECT (SELECT count(*) FROM library_profiles WHERE node_id = '{node_id}'),
                (SELECT count(*) FROM cached_catalogs WHERE node_id = '{node_id}'),
                (SELECT count(*) FROM follows
                  WHERE follower_node_id = '{node_id}' OR followed_node_id = '{node_id}'),
                (SELECT count(*) FROM relay_mailboxes WHERE uuid = '{mailbox}')"
    ))
    .await
}

/// Everything the hub holds, in counts, its event log included: a new row
/// anywhere shows. A read that writes nothing does not.
async fn hub_totals(hub: &Hub) -> String {
    hub.psql(
        "SELECT (SELECT count(*) FROM library_profiles), (SELECT count(*) FROM cached_catalogs),
                (SELECT count(*) FROM follows), (SELECT count(*) FROM relay_mailboxes),
                (SELECT count(*) FROM relay_messages), (SELECT count(*) FROM hub_events)",
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_withdrawal_deletes_the_hub_side_then_the_device_is_silent_and_the_lan_still_works() {
    let (hub, _logs, owner, reader) = paired_libraries().await;
    owner.push(small_catalog(), false).await;
    reader.follow(&owner).await;
    owner.approve_follow_from(reader.node_id()).await;
    let named = named_registration(&owner).await;
    let mailbox = named.mailbox_uuid.clone().expect("a mailbox");
    let reader_mailbox = reader.relay_config().await.expect("a mailbox").mailbox_uuid;
    assert_eq!(
        hub_holds(&hub, owner.node_id(), &mailbox).await,
        "1|1|1|1",
        "profile, catalog, the reader's follow and the mailbox, before"
    );

    // R1: the hub keeps nothing of the owner (of what this scenario made:
    // no borrow request, no cover); the reader keeps its profile and
    // mailbox.
    let outcome = withdraw_registration(&owner, &named).await;
    assert_eq!(outcome, WithdrawalOutcome::Done);
    assert_eq!(hub_holds(&hub, owner.node_id(), &mailbox).await, "0|0|0|0");
    assert_eq!(
        hub_holds(&hub, reader.node_id(), &reader_mailbox).await,
        "1|0|0|1",
        "the reader's profile and mailbox stay"
    );
    assert!(!hub_gate::is_open(), "silent from the withdrawal on");
    assert!(
        HubDirectoryService::get_config(&owner.db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(owner.relay_config().await.is_none());

    // R3: the change notices the core sends on its own to its peers (relay
    // deposits, with the peer's credentials it still holds) do not leave.
    // Opening the gate here makes two deposits appear.
    let before = hub_totals(&hub).await;
    schedule_catalog_changed_notification(owner.state.clone());
    schedule_profile_changed_notification(owner.state.clone(), vec!["name".to_string()]);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(hub_totals(&hub).await, before, "the hub wrote nothing more");

    // R2: the peer still reaches the owner on the LAN.
    let owner_on_reader = reader.peer_row(owner.node_id()).await.expect("paired");
    let reply = reader
        .send_e2ee(
            &owner_on_reader,
            "book_sync_request",
            serde_json::json!({}),
            RELAY_WAIT,
        )
        .await
        .expect("send")
        .expect("E2EE path taken")
        .expect("answered directly");
    assert_eq!(reply.message_type, "book_sync_response");

    // R7: a yes given later registers again, under the same id. The follow
    // the hub held does not come back: the reader asks again, and waits
    // for the owner's approval as a newcomer.
    hub_gate::set_open(true);
    let mailbox_again = owner.setup_relay(&hub).await;
    owner.register("Owner library", true, true).await;
    assert_eq!(
        hub_holds(&hub, owner.node_id(), &mailbox_again).await,
        "1|0|0|1",
        "a profile and a mailbox again, no follow"
    );
    reader.follow(&owner).await;
    assert_eq!(
        hub.follow_state(reader.node_id(), owner.node_id())
            .await
            .expect("the new follow")
            .0,
        "pending"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_hub_that_does_not_answer_leaves_the_deletion_pending_then_the_retry_finishes_it() {
    let (hub, _logs, owner, _reader) = two_libraries().await;
    owner.setup_relay(&hub).await;
    owner.register("Owner library", false, true).await;
    let named = named_registration(&owner).await;
    let mailbox = named.mailbox_uuid.clone().expect("a mailbox");

    // R5: the directory address answers nothing (the mailbox is deleted
    // through the relay address the device stored).
    unsafe { std::env::set_var("HUB_URL", "http://127.0.0.1:1") };
    let outcome = withdraw_registration(&owner, &named).await;
    unsafe { std::env::set_var("HUB_URL", &hub.url) };
    assert_eq!(outcome, WithdrawalOutcome::Pending);
    assert_eq!(
        hub_holds(&hub, owner.node_id(), &mailbox).await,
        "1|0|0|0",
        "the profile is left, the mailbox is gone"
    );
    assert!(
        HubDirectoryService::get_config(&owner.db)
            .await
            .unwrap()
            .is_some(),
        "the token is kept for the retry"
    );
    assert!(!hub_gate::is_open(), "silent all the same");

    // The hub is back: the retry at the next launch finishes it.
    let outcome = withdraw_registration(&owner, &named).await;
    assert_eq!(outcome, WithdrawalOutcome::Done);
    assert_eq!(hub_holds(&hub, owner.node_id(), &mailbox).await, "0|0|0|0");
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_profile_the_hub_already_deleted_reads_as_not_confirmed() {
    // The accepted false alarm of ADR-073 D4, against the real hub: it
    // answers a deletion for a profile it no longer holds as it answers a
    // stale token, and refuses the recovery code of a profile that is gone.
    // If the hub ever says "gone", this test tells the alarm can go.
    let (hub, _logs, owner, _reader) = two_libraries().await;
    owner.setup_relay(&hub).await;
    owner.register("Owner library", false, true).await;
    let row = HubDirectoryService::get_config(&owner.db)
        .await
        .unwrap()
        .expect("registered");
    let recovery_code = row.recovery_code.clone().expect("the hub handed a code");
    let named = named_registration(&owner).await;
    assert_eq!(
        withdraw_registration(&owner, &named).await,
        WithdrawalOutcome::Done
    );

    // The same registration comes back on the device (a restored backup),
    // and the deletion is asked again.
    let now = chrono::Utc::now().to_rfc3339();
    owner
        .db
        .execute(Statement::from_string(
            owner.db.get_database_backend(),
            format!(
                "INSERT INTO hub_directory_config
                     (id, node_id, write_token, is_listed, requires_approval, accept_from,
                      allow_borrowing, recovery_code, created_at, updated_at)
                 VALUES (1, '{}', '{}', 0, 1, 'everyone', 0, '{recovery_code}', '{now}', '{now}')",
                row.node_id, row.write_token
            ),
        ))
        .await
        .expect("restored registration row");
    let again = HubRegistration {
        node_id: Some(row.node_id.clone()),
        mailbox_uuid: None,
    };
    assert_eq!(
        withdraw_registration(&owner, &again).await,
        WithdrawalOutcome::Unconfirmed
    );
    assert!(
        HubDirectoryService::get_config(&owner.db)
            .await
            .unwrap()
            .is_none(),
        "nothing kept to ask again"
    );
    assert_eq!(
        hub_holds(
            &hub,
            owner.node_id(),
            named.mailbox_uuid.as_deref().unwrap_or("")
        )
        .await,
        "0|0|0|0",
        "and the recovery attempt recreated nothing on the hub"
    );
}

// ── Borrowing between paired libraries ───────────────────────────────────

/// The book the reader borrows from the owner.
const LOAN_ISBN: &str = "9782070360420";
const LOAN_TITLE: &str = "The Plague";

/// The state of an accepted loan on both databases: the owner's request
/// accepted, its copy loaned under one active loan; the reader's request
/// accepted and linked to it, the book held without being owned, through
/// a borrowed copy that names the owner as lender.
async fn assert_loan_recorded_on_both_sides(owner: &Instance, reader: &Instance, owner_book: &str) {
    let incoming = owner.incoming_requests().await;
    assert_eq!(incoming.len(), 1, "one request on the owner: {incoming:?}");
    assert_eq!(incoming[0].status, "accepted");
    let lender_copies = owner.copies_of(owner_book).await;
    assert_eq!(lender_copies.len(), 1);
    assert_eq!(lender_copies[0].status, "loaned", "the owner's copy is out");
    let loans = owner.loans_of(&lender_copies[0].id).await;
    assert_eq!(loans.len(), 1, "one loan on the owner's copy: {loans:?}");
    assert_eq!(loans[0].status, "active");

    let outgoing = reader.outgoing_requests().await;
    assert_eq!(outgoing.len(), 1, "one request on the reader: {outgoing:?}");
    assert_eq!(outgoing[0].status, "accepted");
    assert_eq!(
        outgoing[0].lender_request_id.as_deref(),
        Some(incoming[0].id.as_str()),
        "the reader's request knows the owner's"
    );
    let books = reader.books_with_isbn(LOAN_ISBN).await;
    assert_eq!(books.len(), 1, "one book on the reader: {books:?}");
    assert!(!books[0].owned, "a borrowed book is not owned");
    assert_eq!(outgoing[0].book_id.as_deref(), Some(books[0].id.as_str()));
    let borrowed = reader.copies_of(&books[0].id).await;
    assert_eq!(borrowed.len(), 1, "one copy on the reader: {borrowed:?}");
    assert_eq!(borrowed[0].status, "borrowed");
    let owner_on_reader = reader.peer_row(owner.node_id()).await.expect("owner row");
    assert_eq!(borrowed[0].lender_peer_id, Some(owner_on_reader.id));
    assert_eq!(
        borrowed[0].lender_library_uuid.as_deref(),
        Some(owner.node_id())
    );
}

/// The reader asks the owner for its book and waits for the owner's
/// decision: the request is recorded on both sides, still pending.
/// Returns the owner's book id and the owner's request id.
async fn request_waiting_on_the_owner(owner: &Instance, reader: &Instance) -> (String, String) {
    let owner_book = owner.add_book(LOAN_TITLE, LOAN_ISBN, "available").await;
    let answer = reader
        .request_book(owner, LOAN_ISBN, LOAN_TITLE, &owner_book)
        .await;
    assert_eq!(answer["status"], "pending", "{answer}");
    let incoming = owner.incoming_requests().await;
    assert_eq!(incoming.len(), 1, "{incoming:?}");
    assert_eq!(incoming[0].status, "pending");
    assert_eq!(incoming[0].book_id.as_deref(), Some(owner_book.as_str()));
    let outgoing = reader.outgoing_requests().await;
    assert_eq!(outgoing.len(), 1, "{outgoing:?}");
    assert_eq!(outgoing[0].status, "pending");
    (owner_book, incoming[0].id.clone())
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_borrow_request_accepted_over_the_lan_records_the_loan_on_both_sides() {
    let (_hub, logs, owner, reader) = paired_libraries().await;
    let (owner_book, request_id) = request_waiting_on_the_owner(&owner, &reader).await;
    logs.wait_for(
        &format!("E2EE: Loan request created: {request_id}"),
        Duration::from_secs(1),
    )
    .await;

    owner.answer_request(&request_id, "accepted").await;
    logs.wait_for("E2EE: Loan confirmation sent to", Duration::from_secs(1))
        .await;
    assert_loan_recorded_on_both_sides(&owner, &reader, &owner_book).await;
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_borrow_accepted_while_the_reader_is_offline_reaches_it_through_the_relay() {
    let (_hub, logs, owner, reader) = paired_libraries().await;
    let (owner_book, request_id) = request_waiting_on_the_owner(&owner, &reader).await;

    // The reader's device sleeps before the owner decides: the
    // confirmation can only wait in its mailbox.
    reader.go_offline();
    owner.answer_request(&request_id, "accepted").await;
    assert_eq!(
        reader.outgoing_requests().await[0].status,
        "pending",
        "nothing reached the reader on the LAN"
    );
    assert!(
        reader.books_with_isbn(LOAN_ISBN).await.is_empty(),
        "no borrowed book before the relay is read"
    );

    reader.poll_relay().await;
    logs.wait_for(
        &format!("E2EE: Loan confirmation for '{LOAN_TITLE}'"),
        Duration::from_secs(1),
    )
    .await;
    assert_loan_recorded_on_both_sides(&owner, &reader, &owner_book).await;
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_borrow_request_for_a_book_already_out_is_refused_at_once() {
    let (_hub, logs, owner, reader) = paired_libraries().await;
    let owner_book = owner.add_book(LOAN_TITLE, LOAN_ISBN, "loaned").await;

    let answer = reader
        .request_book(&owner, LOAN_ISBN, LOAN_TITLE, &owner_book)
        .await;
    assert_eq!(answer["status"], "rejected", "{answer}");
    assert_eq!(answer["reason"], "no_available_copy", "{answer}");
    // The plaintext fallback gives the same answer: the log line shows the
    // lender read the request under E2EE.
    logs.wait_for("E2EE: Loan request auto-rejected:", Duration::from_secs(1))
        .await;

    let incoming = owner.incoming_requests().await;
    assert_eq!(incoming.len(), 1, "{incoming:?}");
    assert_eq!(incoming[0].status, "rejected");
    let copies = owner.copies_of(&owner_book).await;
    assert_eq!(copies[0].status, "loaned", "the owner's copy is untouched");
    assert!(owner.loans_of(&copies[0].id).await.is_empty(), "no loan");
    let outgoing = reader.outgoing_requests().await;
    assert_eq!(outgoing.len(), 1, "{outgoing:?}");
    assert_eq!(outgoing[0].status, "rejected");
    assert!(
        reader.books_with_isbn(LOAN_ISBN).await.is_empty(),
        "no book appears on the reader"
    );
}

/// ADR-076: a follower that is not paired asks through the hub. Both builds
/// declare the capability, so the request is sealed: the hub row holds no
/// ISBN and no title, the owner reads both and accepts, the reader sees the
/// acceptance with the title.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_hub_borrow_request_between_unpaired_libraries_is_sealed() {
    let (hub, _logs, owner, reader) = two_libraries().await;
    owner.register("Owner library", true, false).await;
    reader.register("Reader library", false, false).await;
    // The registration sent the capability with the current key.
    let declared = hub
        .psql(&format!(
            "SELECT sealed_borrow, x25519_public_key FROM library_profiles WHERE node_id = '{}'",
            owner.node_id()
        ))
        .await;
    assert_eq!(declared, format!("t|{}", owner.x25519_public_hex()));
    // The owner's borrowing switch, as the settings screen sets it.
    hub.psql(&format!(
        "UPDATE library_profiles SET allow_borrowing = true WHERE node_id = '{}'",
        owner.node_id()
    ))
    .await;
    reader.follow(&owner).await;

    // The X25519 secret the FFI passes in, rebuilt the way the harness does
    // for catalogs.
    let secret = |i: &Instance| {
        use zeroize::Zeroize;
        let (mut ed25519_bytes, mut x25519_bytes) = i
            .state
            .identity_service
            .identity()
            .expect("identity")
            .export_secret_bytes();
        let secret = x25519_dalek::StaticSecret::from(x25519_bytes);
        ed25519_bytes.zeroize();
        x25519_bytes.zeroize();
        secret
    };
    let (owner_secret, reader_secret) = (secret(&owner), secret(&reader));
    let isbn = "9782070360024";
    let title = "L'Etranger";

    let sent = reader
        .svc
        .create_borrow_request(
            &reader.db,
            owner.node_id(),
            isbn,
            title,
            Some(&reader_secret),
        )
        .await
        .expect("request sent");
    assert!(sent.sealed && !sent.unreadable, "{sent:?}");

    let row = hub
        .psql(&format!(
            "SELECT isbn, book_title, sealed_for_lender IS NOT NULL, sealed_for_requester IS NOT NULL
               FROM borrow_requests WHERE id = {}",
            sent.id
        ))
        .await;
    assert_eq!(row, "||t|t", "the hub row holds no book");
    let dump = hub
        .psql("SELECT row_to_json(b)::text FROM borrow_requests b")
        .await;
    assert!(!dump.contains(isbn) && !dump.contains("Etranger"), "{dump}");

    let incoming = owner
        .svc
        .incoming_borrow_requests(&owner.db, Some(&owner_secret))
        .await
        .expect("incoming");
    assert_eq!(incoming.len(), 1);
    assert_eq!(
        (incoming[0].isbn.as_str(), incoming[0].book_title.as_str()),
        (isbn, title)
    );

    // An acceptance lends a copy (ADR-078): the owner has the book.
    owner.add_book(title, isbn, "available").await;
    owner
        .svc
        .resolve_borrow_request(
            &owner.db,
            incoming[0].id,
            "accept",
            Some(&owner_secret),
            &BorrowLoanLabels::default(),
        )
        .await
        .expect("accepted");

    let outgoing = reader
        .svc
        .outgoing_borrow_requests(&reader.db, Some(&reader_secret))
        .await
        .expect("outgoing");
    assert_eq!(outgoing.len(), 1);
    assert_eq!(outgoing[0].status, "accepted");
    assert_eq!(outgoing[0].book_title, title);

    // A second request for the same book, hyphenated, never reaches the hub.
    let before = hub.psql("SELECT count(*) FROM borrow_requests").await;
    let again = reader
        .svc
        .create_borrow_request(
            &reader.db,
            owner.node_id(),
            "978-2-07-036002-4",
            title,
            Some(&reader_secret),
        )
        .await;
    // The first one was accepted, so this is not a duplicate any more: it goes.
    assert!(again.is_ok(), "{again:?}");
    let duplicate = reader
        .svc
        .create_borrow_request(
            &reader.db,
            owner.node_id(),
            isbn,
            title,
            Some(&reader_secret),
        )
        .await;
    assert!(duplicate.is_err());
    assert_eq!(duplicate.unwrap_err().to_string(), "borrow_duplicate");
    let after = hub.psql("SELECT count(*) FROM borrow_requests").await;
    assert_eq!(
        after.parse::<i32>().unwrap(),
        before.parse::<i32>().unwrap() + 1
    );
}

const HUB_LOAN_ISBN: &str = "9782070360024";
const HUB_LOAN_TITLE: &str = "L'Etranger";

/// A reader that follows an owner it is not paired with, the owner
/// accepting borrow requests: the setting of a hub borrow request.
async fn follower_of_an_unpaired_lender() -> (Hub, Instance, Instance) {
    let (hub, _logs, owner, reader) = two_libraries().await;
    owner.register("Owner library", true, false).await;
    reader.register("Reader library", false, false).await;
    hub.psql(&format!(
        "UPDATE library_profiles SET allow_borrowing = true WHERE node_id = '{}'",
        owner.node_id()
    ))
    .await;
    reader.follow(&owner).await;
    (hub, owner, reader)
}

/// The reader asks the owner for the book through the hub. Returns the
/// request as the owner lists it.
async fn hub_request_waiting_on_the_owner(
    owner: &Instance,
    reader: &Instance,
) -> rust_lib_app::services::hub_directory_service::HubBorrowRequest {
    reader
        .svc
        .create_borrow_request(
            &reader.db,
            owner.node_id(),
            HUB_LOAN_ISBN,
            HUB_LOAN_TITLE,
            Some(&reader.x25519_secret()),
        )
        .await
        .expect("request sent");
    let mut incoming = owner
        .svc
        .incoming_borrow_requests(&owner.db, Some(&owner.x25519_secret()))
        .await
        .expect("incoming");
    assert_eq!(incoming.len(), 1, "{incoming:?}");
    incoming.remove(0)
}

async fn accept_hub_request(
    owner: &Instance,
    request_id: i64,
) -> Result<
    rust_lib_app::services::hub_directory_service::HubBorrowRequest,
    rust_lib_app::services::hub_directory_service::HubDirectoryError,
> {
    owner
        .svc
        .resolve_borrow_request(
            &owner.db,
            request_id,
            "accept",
            Some(&owner.x25519_secret()),
            &BorrowLoanLabels::default(),
        )
        .await
}

/// The list the reader's app reads, which records an accepted loan.
async fn reader_reads_its_requests(
    reader: &Instance,
) -> Vec<rust_lib_app::services::hub_directory_service::HubBorrowRequest> {
    reader
        .svc
        .outgoing_borrow_requests_recording_loans(&reader.db, Some(&reader.x25519_secret()))
        .await
        .expect("outgoing")
}

/// ADR-078: the owner accepts a sealed hub request. Its copy is lent under
/// one active loan; the reader holds the book as borrowed from the
/// directory once it has read its requests, and only once. The reader's
/// return is local: its copy goes, its book stays, nothing is recorded
/// again, and the owner's loan stays active until the owner returns it.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_accepted_hub_borrow_request_records_the_loan_on_both_devices() {
    let (hub, owner, reader) = follower_of_an_unpaired_lender().await;
    let owner_book = owner
        .add_book("The owner's own edition", "978-2-07-036002-4", "available")
        .await;
    let request = hub_request_waiting_on_the_owner(&owner, &reader).await;
    assert!(request.sealed && !request.unreadable, "{request:?}");
    assert_eq!(
        request.local_book_title.as_deref(),
        Some("The owner's own edition")
    );

    let answer = accept_hub_request(&owner, request.id)
        .await
        .expect("accepted");
    assert!(!answer.loan_not_recorded);

    // The owner: one active loan, the copy out, to a contact named after
    // the reader.
    let lender_copies = owner.copies_of(&owner_book).await;
    assert_eq!(lender_copies[0].status, "loaned");
    let loans = owner.loans_of(&lender_copies[0].id).await;
    assert_eq!(loans.len(), 1, "{loans:?}");
    assert_eq!(loans[0].status, "active");
    // The hub learnt the answer and nothing of the book.
    let row = hub
        .psql(&format!(
            "SELECT status, isbn, book_title FROM borrow_requests WHERE id = {}",
            request.id
        ))
        .await;
    assert_eq!(row, "accepted||");

    // The reader: nothing before it reads its requests, one copy after,
    // none added by a second read.
    assert!(reader.borrowed_copies().await.is_empty());
    let read = reader_reads_its_requests(&reader).await;
    assert!(
        read[0].loan_just_recorded && !read[0].loan_not_recorded,
        "{read:?}"
    );
    let borrowed = reader.borrowed_copies().await;
    assert_eq!(borrowed.len(), 1, "{borrowed:?}");
    assert_eq!(borrowed[0].borrow_source.as_deref(), Some("directory"));
    assert_eq!(borrowed[0].lender_peer_id, None);
    assert_eq!(
        borrowed[0].lender_library_uuid.as_deref(),
        Some(owner.node_id())
    );
    assert_eq!(
        borrowed[0].lender_display_name.as_deref(),
        Some("Owner library")
    );
    let books = reader.books_with_isbn(HUB_LOAN_ISBN).await;
    assert_eq!(books.len(), 1, "{books:?}");
    assert!(!books[0].owned);
    let again = reader_reads_its_requests(&reader).await;
    assert!(!again[0].loan_just_recorded);
    assert_eq!(reader.borrowed_copies().await.len(), 1);

    // The reader gives the book back: local, and final.
    let outcome = reader.return_borrowed(&borrowed[0].id).await;
    assert_eq!(outcome["lender_notified"], false, "{outcome}");
    assert_eq!(outcome["reason"], "directory_loan", "{outcome}");
    assert!(reader.borrowed_copies().await.is_empty());
    assert_eq!(reader.books_with_isbn(HUB_LOAN_ISBN).await.len(), 1);
    reader_reads_its_requests(&reader).await;
    assert!(
        reader.borrowed_copies().await.is_empty(),
        "a returned loan came back at the next read"
    );

    // The owner's loan is its own to close.
    let loans = owner.loans_of(&lender_copies[0].id).await;
    assert_eq!(loans[0].status, "active");
    owner.mark_loan_returned(&loans[0].id).await;
    assert_eq!(owner.copies_of(&owner_book).await[0].status, "available");
    assert_eq!(
        owner.loans_of(&lender_copies[0].id).await[0].status,
        "returned"
    );
}

/// ADR-078 D3: without an available copy the acceptance is refused before
/// any call to the hub, and the request stays pending.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_hub_borrow_request_is_not_accepted_without_an_available_copy() {
    let (hub, owner, reader) = follower_of_an_unpaired_lender().await;
    let owner_book = owner
        .add_book(HUB_LOAN_TITLE, HUB_LOAN_ISBN, "loaned")
        .await;
    let request = hub_request_waiting_on_the_owner(&owner, &reader).await;

    let refused = accept_hub_request(&owner, request.id).await;
    assert_eq!(
        refused.expect_err("refused").to_string(),
        "borrow_no_available_copy"
    );

    let status = hub
        .psql(&format!(
            "SELECT status FROM borrow_requests WHERE id = {}",
            request.id
        ))
        .await;
    assert_eq!(status, "pending");
    let copies = owner.copies_of(&owner_book).await;
    assert!(owner.loans_of(&copies[0].id).await.is_empty(), "no loan");
    reader_reads_its_requests(&reader).await;
    assert!(reader.borrowed_copies().await.is_empty());
}

/// ADR-078 D2: a request the lender could not be sealed for travels in
/// clear, and its acceptance changes the status only, on both sides, each
/// being told that no loan is recorded.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_accepted_clear_hub_borrow_request_records_no_loan() {
    let (hub, owner, reader) = follower_of_an_unpaired_lender().await;
    // The owner's capability switched off on the hub: the reader sends in
    // clear, as it would toward an older build.
    hub.psql(&format!(
        "UPDATE library_profiles SET sealed_borrow = false WHERE node_id = '{}'",
        owner.node_id()
    ))
    .await;
    let owner_book = owner
        .add_book(HUB_LOAN_TITLE, HUB_LOAN_ISBN, "available")
        .await;
    let request = hub_request_waiting_on_the_owner(&owner, &reader).await;
    assert!(!request.sealed, "{request:?}");

    let answer = accept_hub_request(&owner, request.id)
        .await
        .expect("accepted");
    assert!(answer.loan_not_recorded);

    let copies = owner.copies_of(&owner_book).await;
    assert_eq!(copies[0].status, "available");
    assert!(owner.loans_of(&copies[0].id).await.is_empty(), "no loan");
    let read = reader_reads_its_requests(&reader).await;
    assert_eq!(read[0].status, "accepted");
    assert!(read[0].loan_not_recorded && !read[0].loan_just_recorded);
    assert!(reader.borrowed_copies().await.is_empty());
    assert!(reader.books_with_isbn(HUB_LOAN_ISBN).await.is_empty());
}

// ── Encrypted cover photos (ADR-077) ─────────────────────────────────────

const COVER_ISBN: &str = "9782253004226";
const COVER_TITLE: &str = "Germinal";

/// The smallest body the hub and the reading route take for a JPEG: the
/// plaintext of the ADR-077 test vector.
const COVER_JPEG: &[u8] = &[
    0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0xff, 0xd9,
];

/// The key id a cover blob names in clear: 16 bytes after the `BGK1` magic.
fn cover_key_id(blob: &[u8]) -> &[u8] {
    &blob[4..20]
}

/// Two paired libraries, the reader an approved follower, and one public
/// book of the owner whose cover is on the hub, encrypted, under the key of
/// the catalog pushed right after it. Returns the book id and the address
/// the upload answered.
async fn library_with_an_encrypted_cover()
-> (Hub, &'static Logs, Instance, Instance, String, String) {
    let (hub, logs, owner, reader) = paired_libraries().await;
    reader.follow(&owner).await;
    owner.approve_follow_from(reader.node_id()).await;
    let book_id = owner.add_book(COVER_TITLE, COVER_ISBN, "available").await;
    owner.give_local_cover(&book_id).await;

    // The key first, then the cover, then the catalog and the wraps.
    let address = owner.send_encrypted_cover(&book_id, COVER_JPEG).await;
    let (_, outcome) = owner.push(vec![entry(COVER_ISBN, COVER_TITLE)], true).await;
    assert_eq!(outcome, PushCatalogOutcome::Pushed);
    (hub, logs, owner, reader, book_id, address)
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn an_encrypted_cover_is_read_through_the_hub_by_the_reader_that_holds_the_wrap() {
    let (hub, _logs, owner, reader, book_id, address) = library_with_an_encrypted_cover().await;

    // The hub holds bytes it cannot show, and says so.
    let (content_type, stored) = hub.stored_cover(&address).await;
    assert!(stored.starts_with(b"BGK1"), "an encrypted blob on the hub");
    assert!(
        !stored.windows(COVER_JPEG.len()).any(|w| w == COVER_JPEG),
        "the image is nowhere in clear in what the hub stores"
    );
    assert_eq!(content_type, "application/octet-stream");

    // Off the local network: the owner's device answers nothing, so the
    // fallback to the paired peer (D6) cannot stand in for the hub.
    owner.go_offline();
    let (status, body) = reader.read_hub_cover(&address).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(body, COVER_JPEG, "the reader gets the owner's image back");

    // The reader leaves: the key rotates before the covers of the next
    // push, the hub holds no follow of the ex-reader, hence no wrap of the
    // new key, and the key it kept from before does not open the cover
    // sent again. Not a 404, which would tell its image cache the cover
    // was withdrawn. The route does not ask the hub for keys again here
    // (once a minute per library): what closes the cover to the ex-reader
    // is the absence of a wrap, read on the hub.
    reader.unfollow(&owner).await;
    owner.send_encrypted_cover(&book_id, COVER_JPEG).await;
    owner.push(vec![entry(COVER_ISBN, COVER_TITLE)], true).await;
    let (_, rotated) = hub.stored_cover(&address).await;
    assert_ne!(
        cover_key_id(&rotated),
        cover_key_id(&stored),
        "the cover is under another key"
    );
    assert!(
        hub.follow_state(reader.node_id(), owner.node_id())
            .await
            .is_none(),
        "no follow of the ex-reader on the hub, so no wrap of the new key"
    );
    let (status, body) = reader.read_hub_cover(&address).await;
    assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.is_empty(), "nothing of the cover in the refusal");
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn a_relayed_answer_names_a_cover_its_reader_opens_with_the_wrap() {
    let (hub, logs, owner, reader, book_id, _address) = library_with_an_encrypted_cover().await;
    let owner_on_reader = reader
        .peer_row(owner.node_id())
        .await
        .expect("the reader stored the owner");

    // The owner is off the local network: the request and its answer can
    // only cross the relay. Each side reads its mailbox, as the app's timer
    // does, until the answer is in.
    owner.go_offline();
    let asking = reader.send_e2ee(
        &owner_on_reader,
        "book_sync_request",
        serde_json::json!({}),
        Duration::from_secs(20),
    );
    tokio::pin!(asking);
    let reply = loop {
        tokio::select! {
            reply = &mut asking => break reply,
            _ = tokio::time::sleep(Duration::from_millis(500)) => {
                owner.poll_relay().await;
                reader.poll_relay().await;
            }
        }
    };
    let reply = reply
        .expect("send")
        .expect("E2EE path taken")
        .expect("answered through the relay");
    // The name the sender gives an answer taken from its mailbox; a direct
    // answer is a "book_sync_response".
    assert_eq!(reply.message_type, "book_sync_request_response");
    assert!(
        logs.line_with("trying relay for 'book_sync_request'")
            .is_some(),
        "the request left through the relay"
    );

    // The answer names the cover by its hub address, version tag included,
    // never by a path of the owner's device.
    let books = reply.payload["books"].as_array().expect("books");
    let cover = books
        .iter()
        .find(|b| b["id"] == book_id.as_str())
        .and_then(|b| b["cover_url"].as_str())
        .expect("the book and its cover in the relayed answer");
    let on_the_hub = format!(
        "{}/api/directory/{}/covers/{book_id}",
        hub.url,
        owner.node_id()
    );
    assert!(cover.starts_with(&on_the_hub), "{cover}");
    assert!(cover.contains("?v="), "{cover}");

    // That address, as received, names an encrypted blob, and it opens
    // with the wrap the reader holds.
    let (_, stored) = hub.stored_cover(cover).await;
    assert!(stored.starts_with(b"BGK1"), "an encrypted blob on the hub");
    let (status, body) = reader.read_hub_cover(cover).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(body, COVER_JPEG);
}
