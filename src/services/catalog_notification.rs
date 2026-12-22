//! Peer catalog-change notification service.
//!
//! When the local user adds or deletes a book, or changes what peers see of
//! one (`private`, `owned`), call
//! `schedule_catalog_changed_notification(state)` to notify all accepted
//! peers that the catalog has changed. Peers receive a lightweight
//! `catalog_changed` E2EE relay message and can trigger a re-sync.
//!
//! ## Debounce (bulk-import safety)
//!
//! Notifications are rate-limited to at most one per `NOTIFY_COOLDOWN_SECS`
//! window (leading-edge). This prevents N relay HTTP requests when the user
//! imports a large backup (N books added in rapid succession). The peer
//! receives one notification, syncs, and gets the catalog state at that
//! point. Manual sync is available if the import is still in progress.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde_json::json;

use crate::crypto::envelope::ClearMessage;
use crate::infrastructure::AppState;
use crate::models::peer;
use crate::services::relay_transport::RelayTransport;

/// Minimum interval between outgoing `catalog_changed` notifications.
/// Calls arriving within this window after a send are silently dropped.
const NOTIFY_COOLDOWN_SECS: u64 = 5;

/// Epoch-second timestamp of the last sent notification (0 = never sent).
static LAST_NOTIFY_SECS: LazyLock<AtomicU64> = LazyLock::new(|| AtomicU64::new(0));

/// Schedule a `catalog_changed` notification to all accepted peers.
///
/// Returns immediately (non-blocking). The actual relay sends happen in a
/// background task. Safe to call from Axum handlers.
///
/// Calls within `NOTIFY_COOLDOWN_SECS` of the previous send are dropped to
/// prevent flooding the relay during bulk book imports.
pub fn schedule_catalog_changed_notification(state: AppState) {
    // ADR-073: these notices only travel through the relay, which takes
    // nothing while the hub gate is closed. Checked before the cooldown
    // slot is claimed, so a notice dropped here does not silence the first
    // one after the gate opens.
    if !crate::services::hub_gate::is_open() {
        tracing::debug!("Catalog notify: skipped, hub gate closed");
        return;
    }
    let now_secs = chrono::Utc::now().timestamp() as u64;
    let last = LAST_NOTIFY_SECS.load(Ordering::Relaxed);

    if now_secs.saturating_sub(last) < NOTIFY_COOLDOWN_SECS {
        tracing::debug!("Catalog notify: skipped (cooldown, last={last}s, now={now_secs}s)");
        return;
    }

    // Claim the slot with a compare-exchange to avoid a TOCTOU race between
    // two concurrent book mutations.
    if LAST_NOTIFY_SECS
        .compare_exchange(last, now_secs, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        // Another thread claimed the slot first — they will send the notification.
        tracing::debug!("Catalog notify: skipped (concurrent claim)");
        return;
    }

    tokio::spawn(async move {
        notify_peers_catalog_changed(state).await;
    });
}

/// The two book fields that decide what a peer sees of a book: `private`
/// removes it from the peer's cache, `owned` decides whether it shows as
/// available there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerVisibility {
    pub private: bool,
    pub owned: bool,
}

/// Schedule a `catalog_changed` notification when an edit changed what peers
/// see of the book, and only then: a title fix must not wake every peer.
///
/// Returns whether the notification was requested (the debounce and the hub
/// gate of `schedule_catalog_changed_notification` still apply).
pub fn schedule_if_peer_visibility_changed(
    state: &AppState,
    before: PeerVisibility,
    after: PeerVisibility,
) -> bool {
    if before == after {
        return false;
    }
    schedule_catalog_changed_notification(state.clone());
    true
}

/// Send one peer, newly accepted, what it was refused while it waited: our
/// relay credentials, then the notice that our catalogue is open to it.
///
/// The pairing answer gave it no credentials, and it may have left the local
/// network since: without them here, it could not reach us remotely until
/// its next sync on the same network, or a new pairing if its version does
/// not ask for them then.
///
/// A library that asked to pair while connection validation was on got no
/// book until the owner accepted it. The notice lets an open screen of our
/// library reload at once; otherwise the next opening of that screen does.
/// Like the broadcast, both only travel through the relay, and they are not
/// subject to the broadcast's debounce.
pub fn schedule_acceptance_notices(state: AppState, peer: peer::Model) {
    if !crate::services::hub_gate::is_open() {
        tracing::debug!("Catalog notify: skipped, hub gate closed");
        return;
    }
    tokio::spawn(async move {
        crate::services::relay_poller::send_credentials_to_peer(&state, &peer).await;
        if let Some((relay, message)) = prepare_catalog_changed(&state) {
            send_catalog_changed(&state, &relay, &message, &peer).await;
        }
    });
}

/// The relay transport and the `catalog_changed` message, or `None` when
/// this library cannot send it yet.
fn prepare_catalog_changed(state: &AppState) -> Option<(RelayTransport, ClearMessage)> {
    // Crypto service is required for E2EE sends.
    let Some(crypto_service) = state.crypto_service().cloned() else {
        tracing::warn!("Catalog notify: skipped, crypto service not ready");
        return None;
    };

    // Our library UUID is included in the payload so the recipient can match
    // the notification to the correct peer without a DB lookup.
    let Some(library_uuid) = state.identity_service.library_uuid().map(str::to_string) else {
        tracing::debug!("Catalog notify: skipped, library UUID not available");
        return None;
    };

    let message = ClearMessage {
        message_type: "catalog_changed".to_string(),
        payload: json!({ "library_uuid": library_uuid }),
        timestamp: chrono::Utc::now().timestamp(),
        message_id: uuid::Uuid::new_v4().to_string(),
        correlation_id: None,
        reply_to_mailbox: None,
        reply_to_write_token: None,
    };
    Some((RelayTransport::new(Some(crypto_service)), message))
}

/// Send `catalog_changed` to every accepted E2EE peer that has relay
/// credentials. Fire-and-forget per peer (individual failures are logged
/// but do not abort the loop).
async fn notify_peers_catalog_changed(state: AppState) {
    let db = state.db();

    let Some((relay, message)) = prepare_catalog_changed(&state) else {
        return;
    };

    // Load accepted peers that have completed key exchange AND have relay
    // credentials (required to send even when on the same WiFi, because
    // this notification is always sent via relay to avoid blocking the
    // book mutation response path on a direct HTTP timeout).
    let peers = match peer::Entity::find()
        .filter(peer::Column::KeyExchangeDone.eq(true))
        .filter(peer::Column::ConnectionStatus.eq("accepted"))
        .all(db)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("Catalog notify: failed to load peers: {e}");
            return;
        }
    };

    if peers.is_empty() {
        tracing::info!("Catalog notify: no eligible peers (key_exchange_done=true + accepted)");
        return;
    }

    for p in &peers {
        send_catalog_changed(&state, &relay, &message, p).await;
    }
}

/// Deposit `message` in the relay mailbox of `p`, when it has one we may
/// write to.
async fn send_catalog_changed(
    state: &AppState,
    relay: &RelayTransport,
    message: &ClearMessage,
    p: &peer::Model,
) {
    // ADR-032: skip peers flagged with a stale write_token inside the
    // retry window; otherwise every catalog_changed broadcast 404s them.
    if !p.relay_gate_allows_send() {
        tracing::debug!(
            "Catalog notify: peer {} write_token flagged stale (ADR-032), skipping",
            p.name
        );
        return;
    }
    let (Some(relay_url), Some(mailbox_id), Some(write_token)) =
        (&p.relay_url, &p.mailbox_id, &p.relay_write_token)
    else {
        tracing::warn!(
            "Catalog notify: peer {} has no relay credentials (relay_url/mailbox_id/write_token), skipping",
            p.name
        );
        return;
    };

    // Parse peer's X25519 public key for encryption.
    let Some(x25519_hex) = &p.x25519_public_key else {
        tracing::warn!(
            "Catalog notify: peer {} missing x25519 key, skipping",
            p.name
        );
        return;
    };
    let Ok(x_bytes) = hex::decode(x25519_hex) else {
        tracing::warn!(
            "Catalog notify: peer {} has invalid x25519 hex, skipping",
            p.name
        );
        return;
    };
    let Ok(x_arr) = <[u8; 32]>::try_from(x_bytes.as_slice()) else {
        tracing::warn!(
            "Catalog notify: peer {} x25519 key wrong length ({}), skipping",
            p.name,
            x_bytes.len()
        );
        return;
    };
    let peer_x25519 = x25519_dalek::PublicKey::from(x_arr);

    match relay
        .send(relay_url, mailbox_id, write_token, &peer_x25519, message)
        .await
    {
        Ok(()) => {
            tracing::info!("Catalog notify: notified peer {} ({})", p.name, p.id);
        }
        Err(crate::services::e2ee_transport::E2eeTransportError::PeerError(404, _)) => {
            // ADR-032: flag the peer's write_token as stale so the next
            // hour of broadcasts short-circuit at the gate, instead of
            // re-hammering the dead mailbox once per change event.
            crate::api::peer::mark_peer_invite_stale(state.db(), p.id).await;
            tracing::info!(
                "Catalog notify: peer {} mailbox expired (404), flagged stale (ADR-032)",
                p.name
            );
        }
        Err(e) => {
            tracing::warn!(
                "Catalog notify: failed to notify peer {} ({}): {e}",
                p.name,
                p.id
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialises the tests that read or write the global debounce counter,
    /// which the test harness would otherwise run in parallel.
    static DEBOUNCE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Reset the global debounce counter and hold it until the guard drops.
    fn reset_debounce() -> std::sync::MutexGuard<'static, ()> {
        let guard = DEBOUNCE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        LAST_NOTIFY_SECS.store(0, Ordering::Relaxed);
        guard
    }

    fn visibility(private: bool, owned: bool) -> PeerVisibility {
        PeerVisibility { private, owned }
    }

    async fn test_state() -> AppState {
        let db = crate::infrastructure::db::init_db("sqlite::memory:")
            .await
            .expect("init test DB");
        AppState::new(db)
    }

    #[tokio::test]
    async fn peer_visibility_change_on_private_schedules() {
        let state = test_state().await;
        let _guard = reset_debounce();
        assert!(schedule_if_peer_visibility_changed(
            &state,
            visibility(false, true),
            visibility(true, true),
        ));
    }

    #[tokio::test]
    async fn peer_visibility_change_on_owned_schedules() {
        let state = test_state().await;
        let _guard = reset_debounce();
        assert!(schedule_if_peer_visibility_changed(
            &state,
            visibility(false, true),
            visibility(false, false),
        ));
    }

    #[tokio::test]
    async fn unchanged_peer_visibility_does_not_schedule() {
        let state = test_state().await;
        let _guard = reset_debounce();
        assert!(!schedule_if_peer_visibility_changed(
            &state,
            visibility(true, false),
            visibility(true, false),
        ));
    }

    #[test]
    fn debounce_allows_first_call() {
        let _guard = reset_debounce();
        let now = chrono::Utc::now().timestamp() as u64;
        let last = LAST_NOTIFY_SECS.load(Ordering::Relaxed);
        assert!(
            now.saturating_sub(last) >= NOTIFY_COOLDOWN_SECS,
            "fresh state should pass the cooldown check"
        );
    }

    #[test]
    fn debounce_suppresses_rapid_second_call() {
        let _guard = reset_debounce();
        let now = chrono::Utc::now().timestamp() as u64;
        // Simulate: first notification was sent 1 second ago.
        LAST_NOTIFY_SECS.store(now - 1, Ordering::Relaxed);

        let elapsed = now.saturating_sub(LAST_NOTIFY_SECS.load(Ordering::Relaxed));
        assert!(
            elapsed < NOTIFY_COOLDOWN_SECS,
            "call within cooldown should be suppressed (elapsed={elapsed}s)"
        );
    }

    #[test]
    fn debounce_allows_call_after_cooldown() {
        let _guard = reset_debounce();
        let now = chrono::Utc::now().timestamp() as u64;
        // Simulate: last notification was sent NOTIFY_COOLDOWN_SECS + 1 seconds ago.
        let past = now.saturating_sub(NOTIFY_COOLDOWN_SECS + 1);
        LAST_NOTIFY_SECS.store(past, Ordering::Relaxed);

        let elapsed = now.saturating_sub(LAST_NOTIFY_SECS.load(Ordering::Relaxed));
        assert!(
            elapsed >= NOTIFY_COOLDOWN_SECS,
            "call after cooldown should be allowed (elapsed={elapsed}s)"
        );
    }

    /// ADR-032 wiring guard (canary for points 8 + the two sibling notifiers).
    ///
    /// `notify_peers_catalog_changed` must mark a peer as having a stale
    /// `relay_write_token` when the deposit returns 404 — this is what stops
    /// the production "165 deposits/day to a dead mailbox" loop. The three
    /// notifiers (catalog/profile/leaderboard) share the same wiring shape:
    /// regression here is a strong signal the same regression exists in the
    /// other two.
    #[tokio::test(flavor = "multi_thread")]
    async fn notify_peers_catalog_changed_marks_invite_stale_on_relay_404() {
        use crate::infrastructure::AppState;
        use crate::infrastructure::db::init_db;
        use crate::models::peer;
        use sea_orm::{ActiveModelTrait, EntityTrait, Set};
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Mock relay hub: every deposit POST is answered with 404, mirroring
        // a peer whose mailbox has been recreated/purged on the hub side.
        let relay = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex(r"^/api/relay/mailbox/[^/]+/messages$"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&relay)
            .await;

        let db = init_db("sqlite::memory:").await.expect("init test DB");
        let state = AppState::new(db.clone());
        // Initialize the local crypto identity so state.crypto_service()
        // returns Some on first access. Without this, the notifier exits
        // early before the relay POST and the test would not exercise the
        // 404 → mark_peer_invite_stale wiring at all.
        state
            .identity_service
            .init("test-library-uuid")
            .await
            .expect("init identity");

        // Generate a real x25519 public key for the peer so the encryption
        // step before the POST does not bail on a malformed key.
        let peer_secret = x25519_dalek::EphemeralSecret::random_from_rng(rand::thread_rng());
        let peer_pub = x25519_dalek::PublicKey::from(&peer_secret);
        let peer_x25519_hex = hex::encode(peer_pub.as_bytes());

        let now = chrono::Utc::now().to_rfc3339();
        let peer_id = peer::ActiveModel {
            name: Set("MockNithaM".to_string()),
            url: Set("relay://mock-mailbox-uuid".to_string()),
            library_uuid: Set(Some("peer-library-uuid".to_string())),
            x25519_public_key: Set(Some(peer_x25519_hex)),
            key_exchange_done: Set(true),
            connection_status: Set("accepted".to_string()),
            relay_url: Set(Some(relay.uri())),
            mailbox_id: Set(Some("dead-mailbox-uuid".to_string())),
            relay_write_token: Set(Some("write-token-that-points-to-nothing".to_string())),
            relay_write_token_invalid_at: Set(None),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert peer");

        // Pre-condition: no stale flag.
        assert!(
            peer_id.relay_write_token_invalid_at.is_none(),
            "fresh peer must start with a clean ADR-032 flag",
        );

        super::notify_peers_catalog_changed(state).await;

        // Post-condition: deposit returned 404, the wiring set the flag.
        let reloaded = peer::Entity::find_by_id(peer_id.id)
            .one(&db)
            .await
            .expect("reload peer")
            .expect("peer exists");
        assert!(
            reloaded.relay_write_token_invalid_at.is_some(),
            "ADR-032 wiring (point 8) regressed: catalog notify did not flag the peer after a deposit 404",
        );
    }
}
