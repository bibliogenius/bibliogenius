//! Application state containing repositories and shared resources

use sea_orm::DatabaseConnection;
use std::sync::Arc;
use tokio::sync::OnceCell;

use crate::domain::{
    AuthorRepository, BookRepository, CollectionRepository, CopyRepository, GamificationRepository,
    LinkedDeviceRepository, LoanSettingsRepository, MetadataFillRepository, NotificationRepository,
};
use crate::infrastructure::nonce_store::SqliteNonceStore;
use crate::infrastructure::{
    SeaOrmAuthorRepository, SeaOrmBookRepository, SeaOrmCollectionRepository, SeaOrmCopyRepository,
    SeaOrmGamificationRepository, SeaOrmLinkedDeviceRepository, SeaOrmLoanSettingsRepository,
    SeaOrmMetadataFillRepository, SeaOrmNotificationRepository,
};
use crate::services::IdentityService;
use crate::services::crypto_service::CryptoService;
use crate::services::hub_directory_service::HubDirectoryService;
use crate::services::metadata_fill_service::MetadataFillManager;

/// Pending relay request-response entry (ADR-012).
/// When a relay request is sent with a `correlation_id`, a oneshot sender is stored here.
/// The relay poller resolves it when a matching response arrives.
type PendingRelayRequests =
    Arc<dashmap::DashMap<String, tokio::sync::oneshot::Sender<serde_json::Value>>>;

/// Cache of peers whose direct LAN connection recently failed.
/// Key = peer id, value = timestamp of the failure.
/// Entries older than [`PEER_UNREACHABLE_TTL`] are treated as expired.
type PeerDirectFailures = Arc<dashmap::DashMap<i32, std::time::Instant>>;

/// Cache of peers whose relay round-trip recently timed out. Same shape and
/// TTL as [`PeerDirectFailures`]. Used by the leaderboard refresh path to
/// skip known-unresponsive peers entirely on subsequent refreshes, so the
/// spinner doesn't wait on them again until the TTL expires.
type PeerRelayFailures = Arc<dashmap::DashMap<i32, std::time::Instant>>;

/// Peers whose new keys the hub confirmed (same library uuid, another
/// published X25519 key). In memory only: a re-pairing makes a new row, and
/// an answer concordant with the row clears the entry.
/// Peers the hub confirmed have new keys, with the X25519 key pinned on
/// their row when it did.
type PeersWithNewKeys = Arc<dashmap::DashMap<i32, String>>;

/// Peers that did not answer a cover request on the local network, with
/// the time of the failure. Kept apart from [`PeerDirectFailures`]: a cover
/// that did not load must not send the peer's messages to the relay.
type PeerCoverFailures = Arc<dashmap::DashMap<i32, std::time::Instant>>;

/// How long a peer that did not answer a cover request is left alone.
const PEER_COVER_UNREACHABLE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// Peers our relay credentials were sent to after a pairing request, with the
/// time of the sending.
type CredentialResends = Arc<dashmap::DashMap<i32, std::time::Instant>>;

/// How long a peer that was just sent our relay credentials is not sent them
/// again: the request that triggers it is unauthenticated, and its repetition
/// would push the peer's other messages out of its mailbox.
const CREDENTIAL_RESEND_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Guard against concurrent `poll_once()` executions.
/// Multiple callers (timer, WS nudge, poll_now endpoint, peer.rs) could overlap
/// and fetch the same relay messages before acks go through, causing double processing.
/// `try_lock()` in `poll_once()` skips any cycle that races an already-running one.
type RelayPollLock = Arc<tokio::sync::Mutex<()>>;

/// How long a peer stays in the "unreachable via direct" cache before we retry.
const PEER_UNREACHABLE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// Application state shared across all handlers
#[derive(Clone)]
pub struct AppState {
    /// Database connection (for backward compatibility)
    db: DatabaseConnection,
    /// Actual HTTP server port (may differ from 8000 if occupied)
    server_port: Arc<std::sync::atomic::AtomicU16>,
    /// Book repository
    pub book_repo: Arc<dyn BookRepository>,
    /// Author repository
    pub author_repo: Arc<dyn AuthorRepository>,
    /// Copy repository
    pub copy_repo: Arc<dyn CopyRepository>,
    /// Collection repository
    pub collection_repo: Arc<dyn CollectionRepository>,
    /// Gamification repository
    pub gamification_repo: Arc<dyn GamificationRepository>,
    /// Linked device repository (multi-device sync)
    pub linked_device_repo: Arc<dyn LinkedDeviceRepository>,
    /// Notification repository (activity feed)
    pub notification_repo: Arc<dyn NotificationRepository>,
    /// Loan settings repository (loan duration configuration)
    pub loan_settings_repo: Arc<dyn LoanSettingsRepository>,
    /// Bulk metadata gap-fill repository (ADR-041): completeness stat, work-list,
    /// None-only apply, run/undo journal.
    pub metadata_fill_repo: Arc<dyn MetadataFillRepository>,
    /// Bulk metadata gap-fill run manager (single-run guard + cancellation).
    pub metadata_fill: Arc<MetadataFillManager>,
    /// Identity service for E2EE key management
    pub identity_service: Arc<IdentityService>,
    /// Crypto service for E2EE seal/open (lazily initialized after identity is ready)
    crypto_service: Arc<OnceCell<Arc<CryptoService<SqliteNonceStore>>>>,
    /// Pending relay request-response correlation map (ADR-012).
    pending_relay_requests: PendingRelayRequests,
    /// Hub directory service — manages public directory and follow relationships (ADR-015).
    pub hub_directory: Arc<HubDirectoryService>,
    /// Cache of peers whose direct LAN connection recently failed.
    /// Used by `try_send_e2ee` to skip direct and go straight to relay.
    peer_direct_failures: PeerDirectFailures,
    /// Cache of peers whose relay round-trip recently timed out.
    /// Used by the leaderboard refresh to skip unresponsive peers entirely.
    peer_relay_failures: PeerRelayFailures,
    /// Peers that recently did not answer a cover request (ADR-077 D6).
    peer_cover_failures: PeerCoverFailures,
    /// Peers recently sent our relay credentials after a pairing request.
    credential_resends: CredentialResends,
    /// Peers that must be paired again: a sync answers so at once, instead
    /// of waiting on a relay the peer cannot answer under its new keys.
    peers_with_new_keys: PeersWithNewKeys,
    /// Relay poll lock — prevents concurrent `poll_once()` from double-processing messages.
    relay_poll_lock: RelayPollLock,
    /// Leaderboard sync lock — prevents concurrent `sync_all_leaderboards()` runs.
    leaderboard_sync_lock: Arc<tokio::sync::Mutex<()>>,
}

impl AppState {
    /// Create a new AppState with all repositories initialized
    pub fn new(db: DatabaseConnection) -> Self {
        let identity_service = Arc::new(IdentityService::new(db.clone()));
        Self::with_identity_service(db, identity_service)
    }

    /// Create AppState with a shared IdentityService (used in FFI mode
    /// so the HTTP server shares the same identity initialized by Flutter).
    pub fn with_identity_service(
        db: DatabaseConnection,
        identity_service: Arc<IdentityService>,
    ) -> Self {
        let book_repo = Arc::new(SeaOrmBookRepository::new(db.clone()));
        let author_repo = Arc::new(SeaOrmAuthorRepository::new(db.clone()));
        let copy_repo = Arc::new(SeaOrmCopyRepository::new(db.clone()));
        let collection_repo = Arc::new(SeaOrmCollectionRepository::new(db.clone()));
        let gamification_repo = Arc::new(SeaOrmGamificationRepository::new(db.clone()));
        let linked_device_repo = Arc::new(SeaOrmLinkedDeviceRepository::new(db.clone()));
        let notification_repo = Arc::new(SeaOrmNotificationRepository::new(db.clone()));
        let loan_settings_repo = Arc::new(SeaOrmLoanSettingsRepository::new(db.clone()));
        let metadata_fill_repo = Arc::new(SeaOrmMetadataFillRepository::new(db.clone()));

        Self {
            db,
            server_port: Arc::new(std::sync::atomic::AtomicU16::new(8000)),
            book_repo,
            author_repo,
            copy_repo,
            collection_repo,
            gamification_repo,
            linked_device_repo,
            notification_repo,
            loan_settings_repo,
            metadata_fill_repo,
            metadata_fill: Arc::new(MetadataFillManager::new()),
            identity_service,
            crypto_service: Arc::new(OnceCell::new()),
            pending_relay_requests: Arc::new(dashmap::DashMap::new()),
            hub_directory: Arc::new(HubDirectoryService::new()),
            peer_direct_failures: Arc::new(dashmap::DashMap::new()),
            peer_relay_failures: Arc::new(dashmap::DashMap::new()),
            peer_cover_failures: Arc::new(dashmap::DashMap::new()),
            credential_resends: Arc::new(dashmap::DashMap::new()),
            peers_with_new_keys: Arc::new(dashmap::DashMap::new()),
            relay_poll_lock: Arc::new(tokio::sync::Mutex::new(())),
            leaderboard_sync_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Get the CryptoService, lazily initializing it from the IdentityService.
    /// Returns None if identity hasn't been initialized yet.
    pub fn crypto_service(&self) -> Option<&Arc<CryptoService<SqliteNonceStore>>> {
        // Try to get already-initialized service
        if let Some(svc) = self.crypto_service.get() {
            return Some(svc);
        }

        // Try to initialize from identity service
        if let Ok(identity) = self.identity_service.identity() {
            let (ed_bytes, x_bytes) = identity.export_secret_bytes();
            let crypto_identity =
                crate::crypto::identity::NodeIdentity::from_bytes(&ed_bytes, &x_bytes);
            let nonce_store = SqliteNonceStore::new(self.db.clone());
            let crypto = CryptoService::new(crypto_identity, nonce_store);
            // set() may fail if another thread raced us — that's fine
            let _ = self.crypto_service.set(Arc::new(crypto));
            tracing::info!("E2EE: CryptoService initialized");
            self.crypto_service.get()
        } else {
            None
        }
    }

    // ── Relay request-response correlation (ADR-012) ───────────────────

    /// Register a pending relay request. Returns a oneshot receiver that will
    /// be resolved when the relay poller receives a matching response.
    pub fn register_relay_request(
        &self,
        correlation_id: String,
    ) -> tokio::sync::oneshot::Receiver<serde_json::Value> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending_relay_requests.insert(correlation_id, tx);
        rx
    }

    /// Try to resolve a pending relay request by correlation_id.
    /// Returns true if a listener was found and the value was sent.
    pub fn resolve_relay_request(&self, correlation_id: &str, value: serde_json::Value) -> bool {
        if let Some((_, tx)) = self.pending_relay_requests.remove(correlation_id) {
            tx.send(value).is_ok()
        } else {
            false
        }
    }

    /// Clean up a pending relay request (e.g. on timeout).
    pub fn cancel_relay_request(&self, correlation_id: &str) {
        self.pending_relay_requests.remove(correlation_id);
    }

    /// Get the actual HTTP server port.
    pub fn server_port(&self) -> u16 {
        self.server_port.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Set the actual HTTP server port (called after binding).
    pub fn set_server_port(&self, port: u16) {
        self.server_port
            .store(port, std::sync::atomic::Ordering::Relaxed);
    }

    /// Get our public URL using the actual server port.
    pub fn our_public_url(&self) -> String {
        crate::utils::net::get_public_url(self.server_port())
    }

    // ── Peer reachability cache ─────────────────────────────────────

    /// Mark a peer as unreachable via direct LAN connection.
    /// Subsequent calls to `is_peer_direct_unreachable` will return `true`
    /// until [`PEER_UNREACHABLE_TTL`] expires.
    pub fn mark_peer_direct_failed(&self, peer_id: i32) {
        self.peer_direct_failures
            .insert(peer_id, std::time::Instant::now());
    }

    /// Check whether a peer is in the "unreachable via direct" cache.
    /// Returns `true` if the peer failed recently (within TTL).
    /// Expired entries are removed lazily.
    pub fn is_peer_direct_unreachable(&self, peer_id: i32) -> bool {
        if let Some(entry) = self.peer_direct_failures.get(&peer_id) {
            if entry.value().elapsed() < PEER_UNREACHABLE_TTL {
                return true;
            }
            // Expired -- remove lazily
            drop(entry);
            self.peer_direct_failures.remove(&peer_id);
        }
        false
    }

    /// Whether our relay credentials may be sent to this peer after a pairing
    /// request, at most once per [`CREDENTIAL_RESEND_INTERVAL`]. Answering
    /// yes takes the turn: of two simultaneous requests, one sends.
    pub fn claim_credential_resend(&self, peer_id: i32) -> bool {
        use dashmap::mapref::entry::Entry;
        let now = std::time::Instant::now();
        match self.credential_resends.entry(peer_id) {
            Entry::Occupied(last) if last.get().elapsed() < CREDENTIAL_RESEND_INTERVAL => false,
            Entry::Occupied(mut last) => {
                last.insert(now);
                true
            }
            Entry::Vacant(first) => {
                first.insert(now);
                true
            }
        }
    }

    /// Gives back the turn of [`Self::claim_credential_resend`]: nothing left.
    pub fn release_credential_resend(&self, peer_id: i32) {
        self.credential_resends.remove(&peer_id);
    }

    /// Remembers that a peer did not answer a cover request, so the other
    /// covers of the same screen do not each wait for it (ADR-077 D6).
    pub fn mark_peer_cover_unreachable(&self, peer_id: i32) {
        self.peer_cover_failures
            .insert(peer_id, std::time::Instant::now());
    }

    /// Whether a peer did not answer a cover request within the last
    /// [`PEER_COVER_UNREACHABLE_TTL`]. Expired entries are removed lazily.
    pub fn is_peer_cover_unreachable(&self, peer_id: i32) -> bool {
        if let Some(entry) = self.peer_cover_failures.get(&peer_id) {
            if entry.value().elapsed() < PEER_COVER_UNREACHABLE_TTL {
                return true;
            }
            drop(entry);
            self.peer_cover_failures.remove(&peer_id);
        }
        false
    }

    /// Clear the "unreachable" mark for a peer (e.g. when direct succeeds).
    pub fn clear_peer_direct_failed(&self, peer_id: i32) {
        self.peer_direct_failures.remove(&peer_id);
    }

    /// Records that the hub confirmed `peer_id` has new keys, `pinned_x25519`
    /// being the key its row held at that moment.
    pub fn mark_peer_keys_changed(&self, peer_id: i32, pinned_x25519: &str) {
        self.peers_with_new_keys
            .insert(peer_id, pinned_x25519.to_string());
    }

    /// Whether the hub confirmed `peer_id` has new keys since this run began.
    pub fn peer_keys_changed(&self, peer_id: i32) -> bool {
        self.peers_with_new_keys.contains_key(&peer_id)
    }

    /// Whether the mark of `peer_id` still describes its row, which now pins
    /// `current_x25519`. The owner may have scanned the peer again since, and
    /// a scan replaces the keys on the same row: the mark is then stale and
    /// forgotten here.
    pub fn peer_still_on_changed_keys(&self, peer_id: i32, current_x25519: Option<&str>) -> bool {
        let Some(pinned) = self.peers_with_new_keys.get(&peer_id).map(|k| k.clone()) else {
            return false;
        };
        let same = current_x25519.is_some_and(|k| k.eq_ignore_ascii_case(&pinned));
        if !same {
            self.peers_with_new_keys.remove(&peer_id);
        }
        same
    }

    /// Forgets the new keys of `peer_id` (it answered as the row again).
    pub fn clear_peer_keys_changed(&self, peer_id: i32) {
        self.peers_with_new_keys.remove(&peer_id);
    }

    /// Mark a peer as unresponsive via relay. Paired with
    /// [`is_peer_relay_unreachable`] so subsequent leaderboard refreshes
    /// skip the peer until [`PEER_UNREACHABLE_TTL`] expires. Mirrors the
    /// direct-failure cache so the UX pattern used for contact sync
    /// (fast-fail, serve cache) also applies to the leaderboard.
    pub fn mark_peer_relay_failed(&self, peer_id: i32) {
        self.peer_relay_failures
            .insert(peer_id, std::time::Instant::now());
    }

    /// True if the peer relay round-trip recently timed out within TTL.
    pub fn is_peer_relay_unreachable(&self, peer_id: i32) -> bool {
        if let Some(entry) = self.peer_relay_failures.get(&peer_id) {
            if entry.value().elapsed() < PEER_UNREACHABLE_TTL {
                return true;
            }
            drop(entry);
            self.peer_relay_failures.remove(&peer_id);
        }
        false
    }

    /// Clear the relay-unreachable mark (e.g. when relay succeeds).
    pub fn clear_peer_relay_failed(&self, peer_id: i32) {
        self.peer_relay_failures.remove(&peer_id);
    }

    // ── Relay poll deduplication ────────────────────────────────────

    /// Return the relay poll lock.
    ///
    /// `poll_once()` uses `try_lock()` on this to ensure only one poll cycle
    /// runs at a time. Callers that race an already-running cycle are silently
    /// skipped — the running poll will process all pending messages.
    pub fn relay_poll_lock(&self) -> &RelayPollLock {
        &self.relay_poll_lock
    }

    /// Return the leaderboard sync lock.
    ///
    /// `sync_all_leaderboards()` awaits this lock so concurrent refresh
    /// requests coalesce instead of triggering duplicate relay round-trips.
    pub fn leaderboard_sync_lock(&self) -> &Arc<tokio::sync::Mutex<()>> {
        &self.leaderboard_sync_lock
    }

    /// Get the database connection (for backward compatibility during migration)
    pub fn db(&self) -> &DatabaseConnection {
        &self.db
    }
}

// Allow extracting DatabaseConnection from AppState for backward compatibility
impl AsRef<DatabaseConnection> for AppState {
    fn as_ref(&self) -> &DatabaseConnection {
        &self.db
    }
}

// Implement FromRef to allow extracting DatabaseConnection from AppState
impl axum::extract::FromRef<AppState> for DatabaseConnection {
    fn from_ref(state: &AppState) -> Self {
        state.db.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_state() -> AppState {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        let _ = crate::infrastructure::db::run_migrations(&db).await;
        AppState::new(db)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn peer_unreachable_mark_and_check() {
        let state = test_state().await;
        assert!(!state.is_peer_direct_unreachable(42));

        state.mark_peer_direct_failed(42);
        assert!(state.is_peer_direct_unreachable(42));
        // Other peers unaffected
        assert!(!state.is_peer_direct_unreachable(99));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn peer_unreachable_clear() {
        let state = test_state().await;
        state.mark_peer_direct_failed(42);
        assert!(state.is_peer_direct_unreachable(42));

        state.clear_peer_direct_failed(42);
        assert!(!state.is_peer_direct_unreachable(42));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_gave_no_cover_is_left_alone_for_a_minute_only() {
        let state = test_state().await;
        assert!(!state.is_peer_cover_unreachable(42));

        state.mark_peer_cover_unreachable(42);
        assert!(state.is_peer_cover_unreachable(42));
        assert!(!state.is_peer_cover_unreachable(99));
        // Apart from the mark the messages go by.
        assert!(!state.is_peer_direct_unreachable(42));

        let just_under = PEER_COVER_UNREACHABLE_TTL - std::time::Duration::from_secs(1);
        state
            .peer_cover_failures
            .insert(42, std::time::Instant::now() - just_under);
        assert!(state.is_peer_cover_unreachable(42));

        state
            .peer_cover_failures
            .insert(42, std::time::Instant::now() - PEER_COVER_UNREACHABLE_TTL);
        assert!(!state.is_peer_cover_unreachable(42));
        assert!(!state.peer_cover_failures.contains_key(&42));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn peer_keys_changed_mark_and_clear() {
        let state = test_state().await;
        assert!(!state.peer_keys_changed(42));

        state.mark_peer_keys_changed(42, "aa11");
        assert!(state.peer_keys_changed(42));
        assert!(!state.peer_keys_changed(99));

        state.clear_peer_keys_changed(42);
        assert!(!state.peer_keys_changed(42));
    }

    /// A scan of the peer again replaces the keys on its row: the mark taken
    /// under the old key no longer applies, and is forgotten.
    #[tokio::test(flavor = "multi_thread")]
    async fn peer_keys_changed_mark_is_stale_once_the_row_pins_another_key() {
        let state = test_state().await;
        state.mark_peer_keys_changed(42, "aa11");

        assert!(state.peer_still_on_changed_keys(42, Some("AA11")));
        assert!(state.peer_keys_changed(42));

        assert!(!state.peer_still_on_changed_keys(42, Some("bb22")));
        assert!(!state.peer_keys_changed(42), "a stale mark is forgotten");
        assert!(!state.peer_still_on_changed_keys(42, Some("aa11")));
        assert!(!state.peer_still_on_changed_keys(99, None));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn peer_unreachable_expiry() {
        let state = test_state().await;
        // Insert a synthetic entry far in the past to simulate expiry
        state
            .peer_direct_failures
            .insert(42, std::time::Instant::now() - PEER_UNREACHABLE_TTL);

        // Should be expired (elapsed >= TTL)
        assert!(!state.is_peer_direct_unreachable(42));
        // Entry should have been lazily removed
        assert!(!state.peer_direct_failures.contains_key(&42));
    }
}
