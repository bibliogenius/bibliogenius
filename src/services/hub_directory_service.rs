//! Hub Directory Service
//!
//! Manages outbound communication with the hub's public library directory (ADR-015).
//! Responsibilities:
//!   - Registering and updating the library's public profile
//!   - Pushing the local ISBN catalog to the hub cache
//!   - Browsing the hub directory
//!   - Managing follow relationships (send, approve, reject, unfollow)
//!   - Retrieving followed libraries' catalogs
//!   - Hub-mediated borrow requests (ADR-018)
//!   - Persisting local directory settings (node_id, write_token, visibility)

use reqwest::Client;
use sea_orm::{ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, Statement};
use serde::{Deserialize, Serialize};

use super::hub_cover_send::{CoverSendMode, CoverSentAs};

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum HubDirectoryError {
    /// Network or transport failure
    Network(String),
    /// Hub returned a non-2xx status
    Hub(u16, String),
    /// Library is not yet registered with the hub directory
    NotRegistered,
    /// Local configuration or environment issue
    Config(String),
    /// The catalog is encrypted (ADR-072) and this reader holds no usable
    /// wrap of its key: none at all, or one for a key since rotated.
    CatalogKeyUnavailable(String),
    /// The encrypted catalog could not be opened or trusted: tampered,
    /// bound to another library, or older than a version already seen.
    CatalogInvalid(String),
    /// The hub gate is closed (ADR-073): the request was not sent.
    HubSilenced,
    /// A pending request for the same book toward the same library already
    /// exists (ADR-076 D4): nothing was sent. Displays as its code.
    BorrowDuplicate,
    /// The hub holds the maximum of pending requests of this pair (ADR-076
    /// D4). Displays as its code.
    BorrowPendingLimit,
    /// An unreadable request cannot be accepted (ADR-076 D6). Displays as
    /// its code.
    BorrowUnreadable,
    /// The lender has no available copy of the requested book: the
    /// acceptance is refused before any call to the hub (ADR-078 D3).
    /// Displays as its code.
    BorrowNoAvailableCopy,
}

impl From<crate::services::hub_gate::HubSilenced> for HubDirectoryError {
    fn from(_: crate::services::hub_gate::HubSilenced) -> Self {
        Self::HubSilenced
    }
}

impl std::fmt::Display for HubDirectoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Network(e) => write!(f, "Network error: {e}"),
            Self::Hub(code, msg) => write!(f, "Hub error {code}: {msg}"),
            Self::NotRegistered => write!(f, "Not registered with hub directory"),
            Self::Config(e) => write!(f, "Configuration error: {e}"),
            Self::CatalogKeyUnavailable(e) => write!(f, "Catalog key unavailable: {e}"),
            Self::CatalogInvalid(e) => write!(f, "Catalog invalid: {e}"),
            Self::HubSilenced => f.write_str(crate::services::hub_gate::HUB_SILENCED_MESSAGE),
            // Bare codes: the app translates them.
            Self::BorrowDuplicate => f.write_str("borrow_duplicate"),
            Self::BorrowPendingLimit => f.write_str("borrow_pending_limit"),
            Self::BorrowUnreadable => f.write_str("borrow_unreadable"),
            Self::BorrowNoAvailableCopy => f.write_str("borrow_no_available_copy"),
        }
    }
}

impl From<reqwest::Error> for HubDirectoryError {
    fn from(e: reqwest::Error) -> Self {
        Self::Network(e.to_string())
    }
}

impl From<sea_orm::DbErr> for HubDirectoryError {
    fn from(e: sea_orm::DbErr) -> Self {
        Self::Config(e.to_string())
    }
}

// ---------------------------------------------------------------------------
// Data transfer objects (hub API contract)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct HubProfile {
    pub node_id: String,
    pub display_name: String,
    pub description: Option<String>,
    pub book_count: i32,
    pub location_country: Option<String>,
    /// GeoNames populated-place ID opted into by the user (ADR-035).
    /// None when the user has not enabled "share my city".
    #[serde(default)]
    pub location_city_id: Option<i64>,
    pub requires_approval: bool,
    /// Whether this library accepts borrow requests from followers. `None`
    /// when the hub left it out, so the registration can fall back on
    /// what it sent and on the previous local value, like `is_listed`.
    #[serde(default)]
    pub allow_borrowing: Option<bool>,
    /// Whether the library appears in the public directory. Returned by
    /// the upsert and recovery responses; the local copy follows it when it
    /// says unlisted (see `Visibility::after_hub_answer`). Absent on older
    /// hubs.
    #[serde(default)]
    pub is_listed: Option<bool>,
    pub last_seen_at: Option<String>,
    /// Returned once on first registration - must be stored locally.
    pub write_token: Option<String>,
    /// Total catalog views from followers (incremented by hub with cooldown).
    #[serde(default)]
    pub view_count: Option<i64>,
    /// X25519 public key (hex-encoded, 64 chars) for E2EE contact encryption.
    #[serde(default)]
    pub x25519_public_key: Option<String>,
    /// Public website URL (visible to all directory visitors).
    #[serde(default)]
    pub website: Option<String>,
    /// Hardware model name (e.g. "SM-A405FN", "iPhone14,2").
    #[serde(default)]
    pub device_model: Option<String>,
    /// SHA-256 hash of a platform-specific device identifier.
    #[serde(default)]
    pub device_fingerprint: Option<String>,
    /// Client app version reported at last register/heartbeat (e.g. "0.9.0+422").
    #[serde(default)]
    pub app_version: Option<String>,
    /// Relay credentials (returned only to authenticated requesters).
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub relay_mailbox_id: Option<String>,
    #[serde(default)]
    pub relay_write_token: Option<String>,
    /// JSON avatar configuration (DiceBear style + seed + customisation).
    #[serde(default)]
    pub avatar_config: Option<String>,
    /// One-time recovery code (returned once on first registration and on recovery).
    #[serde(default)]
    pub recovery_code: Option<String>,
    /// The library runs a build that opens sealed borrow requests (ADR-076
    /// D5). Absent from older hubs: a requester then sends in clear.
    #[serde(default)]
    pub sealed_borrow: Option<bool>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct HubFollow {
    pub id: i64,
    pub follower_node_id: String,
    pub followed_node_id: String,
    pub status: String,
    pub created_at: String,
    pub resolved_at: Option<String>,
    /// Display name of the follower (enriched by the hub for pending requests).
    #[serde(default)]
    pub follower_display_name: Option<String>,
    /// E2EE sealed blob: followed library's contact info, encrypted for this follower.
    #[serde(default)]
    pub encrypted_contact: Option<String>,
    /// X25519 public key of the follower (returned in pending/followers lists for encryption).
    #[serde(default)]
    pub follower_x25519_public_key: Option<String>,
    /// App version of the follower (pending/followers lists): tells whether
    /// it can read an encrypted catalog (ADR-072 D8).
    #[serde(default)]
    pub follower_app_version: Option<String>,
    /// E2EE sealed blob: the followed library's catalog key, wrapped for
    /// this follower (ADR-072 D3). Carried on the following list.
    #[serde(default)]
    pub encrypted_catalog_key: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct HubCatalog {
    pub node_id: String,
    pub isbn_payload: String,
    /// Enriched catalog: JSON array of CatalogEntry objects. Absent for legacy pushes.
    #[serde(default)]
    pub catalog_payload: Option<String>,
    /// Storage format of `catalog_payload`: absent for a clear JSON list,
    /// `e2ee-v1` for a ciphertext the reader must open with its wrap of
    /// the owner's catalog key (ADR-072).
    #[serde(default)]
    pub catalog_format: Option<String>,
    pub updated_at: String,
    pub expires_at: String,
}

/// A single entry in the enriched catalog (ISBN + title + author + optional cover).
///
/// `book_id` is the owner's local primary key. The current writer
/// (`hub_directory_sync_catalog`) always populates it because the hub's
/// cover GC (ADR-033) needs it to identify orphan `covers/{node}/{id}.jpg`
/// files. Kept Optional so the type still deserializes catalogs produced
/// by older clients (pre-ADR-033) that omitted the field.
///
/// On the wire the field is WRITTEN as `book_uuid`, not `book_id`: pre-uuid
/// builds declare `book_id: Option<i32>` and fail their whole catalog decode
/// on a string value, blanking this library for every not-yet-updated
/// follower. They ignore the unknown `book_uuid` key instead (missing
/// `book_id` → None), so both generations keep reading current catalogs.
/// Reading accepts both spellings (`alias`) because catalogs pushed by older
/// clients stay cached hub-side.
///
/// `added_at` carries the owner's `books.created_at` so every follower agrees
/// on whether an entry is recent (replaces the per-viewer `peer_books.first_seen_at`
/// heuristic, which was noisy because it flagged every entry as "new" on first
/// sync of a library). Optional so older clients still round-trip cleanly.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CatalogEntry {
    pub isbn: String,
    #[serde(
        default,
        rename = "book_uuid",
        alias = "book_id",
        deserialize_with = "deserialize_book_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub book_id: Option<String>,
    pub title: String,
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_at: Option<String>,
}

/// Deserialize `book_id` from either a JSON string (current builds: the book
/// uuid) or a JSON number (pre-uuid builds: the integer row id). Catalogs from
/// both generations coexist on the hub, and without this tolerance a single
/// numeric `book_id` used to fail the whole enriched payload, downgrading the
/// library to a title-less ISBN-only catalog for every follower.
fn deserialize_book_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrNumber {
        String(String),
        Number(i64),
    }
    Ok(
        Option::<StringOrNumber>::deserialize(deserializer)?.map(|v| match v {
            StringOrNumber::String(s) => s,
            StringOrNumber::Number(n) => n.to_string(),
        }),
    )
}

/// Decode the enriched `catalog_payload` entry by entry. A malformed entry
/// (unexpected field type, missing `title`, …) degrades to an ISBN-only entry
/// instead of failing the whole catalog: an all-or-nothing decode turned one
/// incompatible entry into a fully title-less library for every follower.
/// Entries with no recoverable ISBN are dropped. Errors only when the payload
/// itself is not a JSON array.
fn parse_catalog_entries(payload: &str) -> Result<Vec<CatalogEntry>, serde_json::Error> {
    let values: Vec<serde_json::Value> = serde_json::from_str(payload)?;
    Ok(values
        .into_iter()
        .filter_map(
            |value| match serde_json::from_value::<CatalogEntry>(value.clone()) {
                Ok(entry) => Some(entry),
                Err(e) => {
                    let isbn = match value.get("isbn") {
                        Some(serde_json::Value::String(s)) if !s.is_empty() => s.clone(),
                        Some(serde_json::Value::Number(n)) => n.to_string(),
                        _ => {
                            tracing::warn!("directory catalog entry dropped (no usable isbn): {e}");
                            return None;
                        }
                    };
                    tracing::warn!("directory catalog entry {isbn} degraded to ISBN-only: {e}");
                    Some(CatalogEntry {
                        isbn,
                        book_id: None,
                        title: String::new(),
                        author: None,
                        cover_url: None,
                        added_at: None,
                    })
                }
            },
        )
        .collect())
}

/// What `push_catalog` sends the hub (ADR-072 D1): the clear payloads, or
/// a ciphertext under the library's catalog key plus the clear list of book
/// ids whose covers the hub holds, so its cover GC keeps working (D6).
pub enum CatalogPushMode<'a> {
    Clear,
    Encrypted {
        key: &'a crate::crypto::catalog_key::CatalogKey,
        cover_book_ids: Vec<String>,
    },
}

/// Result of `push_catalog`: whether the catalog was actually sent or the
/// push was skipped because the hub already has the same content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushCatalogOutcome {
    /// The catalog was sent and accepted (HTTP 200).
    Pushed,
    /// The push was short-circuited because the catalog hash matched the
    /// last successful push (no network round-trip).
    SkippedLocal,
    /// The catalog was sent but the hub returned 304 Not Modified (its
    /// stored catalog matches). The local hash is refreshed.
    SkippedRemote,
}

/// Max age (days) of the last confirmed network push before the local hash
/// fast path (ADR-027) is bypassed so the hub's cached-catalog TTL gets
/// refreshed.
///
/// The hub prunes `cached_catalogs` rows 7 days after the last push it
/// received (both 200 and 304 bump that TTL). The Flutter keep-alive triggers
/// a sync at most every 4 days and also refreshes its own timer on a
/// `SkippedLocal` outcome, so the worst-case gap between two real pushes is
/// just under (this window + 4 days). Two days keeps that below the 7-day
/// hub TTL with a day of margin.
///
/// The hub also purges the catalog of a library nobody may read (unlisted,
/// no follow) `UNSHARED_CATALOG_GRACE_DAYS` (7) after its last accepted push,
/// in `LibraryProfileRepository`. That grace is sized on the same worst-case
/// gap (this window + 4 days): lengthening either one past 7 days in total
/// would let an active library lose its copy right before it pairs.
const CATALOG_LOCAL_SKIP_MAX_AGE_DAYS: i64 = 2;

/// True when the last confirmed network push is recent enough that the hub's
/// cached-catalog TTL does not need a refresh yet, i.e. the local hash fast
/// path may skip the HTTP round-trip.
///
/// A missing or unparseable timestamp counts as stale so configs predating
/// the `last_catalog_pushed_at` column (migration 086) re-push once and
/// establish the baseline.
fn hub_catalog_recently_pushed(
    last_pushed_at: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let Some(raw) = last_pushed_at else {
        return false;
    };
    let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(raw) else {
        return false;
    };
    now.signed_duration_since(parsed.with_timezone(&chrono::Utc))
        < chrono::Duration::days(CATALOG_LOCAL_SKIP_MAX_AGE_DAYS)
}

/// Compute a deterministic SHA-256 of the canonical catalog payload.
///
/// Returns a 64-char lowercase hex digest (unquoted) suitable for the
/// `catalog_hash` body field.
///
/// The inputs are length-prefixed to make the hash unambiguous regardless
/// of payload content (separators, null bytes, valid JSON strings that
/// happen to look like each other). Callers must pass the exact
/// `isbn_payload` / `catalog_payload` strings that will be POSTed and
/// must sort catalog entries beforehand to keep the digest stable
/// across calls.
pub fn compute_catalog_hash(isbn_payload: &str, catalog_payload: &str, book_count: i64) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let fields: [&[u8]; 2] = [isbn_payload.as_bytes(), catalog_payload.as_bytes()];
    for field in fields {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field);
    }
    hasher.update(book_count.to_le_bytes());
    format!("{:x}", hasher.finalize())
}

/// A hub-mediated borrow request (ADR-018).
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct HubBorrowRequest {
    pub id: i64,
    pub requester_node_id: String,
    pub lender_node_id: String,
    pub isbn: String,
    pub book_title: String,
    pub status: String,
    pub created_at: String,
    pub resolved_at: Option<String>,
    #[serde(default)]
    pub requester_display_name: Option<String>,
    #[serde(default)]
    pub lender_display_name: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
    /// The copy sealed for the caller (ADR-076 D1). Consumed by the core
    /// when it opens the row, never passed on.
    #[serde(default, skip_serializing)]
    pub sealed_payload: Option<String>,
    /// The request reached the hub sealed. Set by the core, never read
    /// from the hub's answer.
    #[serde(skip_deserializing)]
    pub sealed: bool,
    /// The sealed copy could not be opened or failed the reader's checks
    /// (ADR-076 D3, D6): `isbn` and `book_title` are then empty. Set by the
    /// core, never read from the hub's answer.
    #[serde(skip_deserializing)]
    pub unreadable: bool,
    /// The mark of the requester's own copy, when that copy may record a
    /// loan (ADR-078 D5). Set by the core on an outgoing row, never read
    /// from the hub's answer and never passed on.
    #[serde(skip)]
    pub loan_mark: Option<crate::services::hub_borrow_seal::RecordableMark>,
    /// The request is accepted and no loan is recorded on this device for
    /// it (ADR-078 D2): the app says so. Set by the core.
    #[serde(skip_deserializing)]
    pub loan_not_recorded: bool,
    /// This read created the borrowed copy of the request (ADR-078 D4): the
    /// app refreshes what it shows of the library. Set by the core.
    #[serde(skip_deserializing)]
    pub loan_just_recorded: bool,
    /// On an incoming request: the title of this library's own book that an
    /// acceptance would lend (ADR-078 D3). Set by the core.
    #[serde(skip_deserializing)]
    pub local_book_title: Option<String>,
}

// ---------------------------------------------------------------------------
// Register / update params
// ---------------------------------------------------------------------------

/// Profile fields the caller controls.
///
/// `book_count` is deliberately absent: the public number is derived from the
/// catalog by [`HubDirectoryService::count_public_catalog_books`] at upsert
/// time, so the profile header and the catalog followers receive can never
/// disagree.
#[derive(Debug, Clone, Default)]
pub struct RegisterParams {
    pub node_id: String,
    pub display_name: String,
    /// The owner's visibility settings. `None` leaves the hub's stored
    /// value untouched: a registration made for another reason (relay
    /// credentials, rename, silent registration after a purge) must not
    /// unlist a published library or reopen a gated one. Only a settings
    /// change sends `Some`.
    pub is_listed: Option<bool>,
    pub requires_approval: Option<bool>,
    pub accept_from: String,
    pub description: Option<String>,
    pub location_country: Option<String>,
    /// GeoNames populated-place ID, opt-in (ADR-035). None means no city sharing.
    pub location_city_id: Option<i64>,
    pub allow_borrowing: Option<bool>,
    pub x25519_public_key: Option<String>,
    pub website: Option<String>,
    pub device_model: Option<String>,
    pub device_fingerprint: Option<String>,
    pub app_version: Option<String>,
    pub relay_url: Option<String>,
    pub relay_mailbox_id: Option<String>,
    pub relay_write_token: Option<String>,
    pub avatar_config: Option<String>,
    /// Declare the capability to open sealed borrow requests (ADR-076 D5).
    /// Set only by the FFI, when the identity secret is loaded and
    /// `x25519_public_key` is its public half: a key the app read from the
    /// database while the identity could not be decrypted must not
    /// advertise a capability the core cannot honour.
    pub declare_sealed_borrow: bool,
    /// Take the hub's visibility flags as the owner's when this call sends
    /// none. Set only by the app, once, right after it restored the write
    /// token from the Keychain on a reinstall: the local row is then a
    /// default, and the hub holds what the owner chose on the previous
    /// installation. Every other call lets the hub's answer only close
    /// the local flags.
    pub adopt_hub_visibility: bool,
}

/// The settings to send back to a hub that just recreated this profile.
struct OwnerSettings {
    requires_approval: bool,
    allow_borrowing: bool,
}

/// What `register_or_update` sends back when the hub answered "created" to
/// an installation that held a local copy, or `None` when nothing should be.
///
/// Never the directory listing: a recreated profile comes back unlisted, so
/// a profile removed on the hub does not publish itself again on its own.
///
/// `None` when:
/// - the caller set a flag itself (a settings change): its values were sent;
/// - the local row never lived through a confirmed catalog push. That is the
///   default row `import_write_token` writes after a reinstall (borrowing
///   on), which states no choice of the owner; a row that mirrored the hub
///   is followed by a push in the same launch;
/// - the hub's defaults already say the same thing.
fn owner_settings_to_restore(
    previous: &DirectoryConfig,
    params: &RegisterParams,
    created: &HubProfile,
) -> Option<OwnerSettings> {
    if params.requires_approval.is_some() || params.allow_borrowing.is_some() {
        return None;
    }
    previous.last_catalog_pushed_at.as_ref()?;
    let hub_allows_borrowing = created.allow_borrowing.unwrap_or(false);
    if created.requires_approval == previous.requires_approval
        && hub_allows_borrowing == previous.allow_borrowing
    {
        return None;
    }
    Some(OwnerSettings {
        requires_approval: previous.requires_approval,
        allow_borrowing: previous.allow_borrowing,
    })
}

/// The directory visibility the local copy keeps after a hub answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Visibility {
    is_listed: bool,
    requires_approval: bool,
}

impl Visibility {
    /// What the hub creates and what a fresh local row says: unlisted,
    /// approval required.
    const CLOSED: Self = Self {
        is_listed: false,
        requires_approval: true,
    };

    /// The owner's choice: the flags this call sent, otherwise the local
    /// copy, otherwise closed.
    fn chosen_by_owner(
        sent_listed: Option<bool>,
        sent_approval: Option<bool>,
        previous: Option<&DirectoryConfig>,
    ) -> Self {
        Self {
            is_listed: sent_listed
                .or(previous.map(|c| c.is_listed))
                .unwrap_or(Self::CLOSED.is_listed),
            requires_approval: sent_approval
                .or(previous.map(|c| c.requires_approval))
                .unwrap_or(Self::CLOSED.requires_approval),
        }
    }

    /// The local copy after the hub answered: the hub may close what the
    /// owner chose (unlist it, require approval), never open it. The local
    /// flags decide whether the catalog leaves in clear (ADR-072 D8), and
    /// only the owner may make that choice. A hub that does not return
    /// `is_listed` (older hubs) leaves the owner's value.
    fn after_hub_answer(self, hub_listed: Option<bool>, hub_approval: bool) -> Self {
        Self {
            is_listed: self.is_listed && hub_listed.unwrap_or(self.is_listed),
            requires_approval: self.requires_approval || hub_approval,
        }
    }
}

// ---------------------------------------------------------------------------
// Public catalog scope
// ---------------------------------------------------------------------------

/// The books that reach the hub catalog, and therefore the public
/// `book_count`: owned, non-private copies carrying at least one identifier.
///
/// `private` books are excluded because the flag means exactly that: hidden
/// from network peers. Every other peer-facing read path already honours it
/// (`api/peer/search.rs`, the E2EE catalog responses in `api/e2ee.rs`); the
/// hub directory catalog is the one that did not, and it is the most exposed
/// of them, being served to followers without a live connection. The
/// comparison is `= false` rather than `!= true` so a row that somehow holds
/// NULL in this NOT NULL column (a corrupt replicated changeset) stays out of
/// the public catalog: failing closed is the safe direction for a privacy gate.
///
/// This gate is about what leaves the device towards *other people*. It has no
/// bearing on account sync between the user's own devices, which replicates
/// raw cr-sqlite changesets and never goes through this predicate: a private
/// book still reaches the owner's second device.
///
/// A row with neither ISBN nor title is unusable for a follower (nothing to
/// render, nothing to match a wishlist against) and is never pushed. A row
/// carrying only one of the two IS pushed and IS counted: a title-less book
/// still lists under its ISBN on the viewer side, and hiding it would make
/// the missing title invisible to the owner.
///
/// Single source of truth, shared by the catalog builder in
/// `api/frb/hub_catalog.rs` and by
/// [`HubDirectoryService::count_public_catalog_books`], so the catalog that
/// is pushed and the count that is announced cannot drift apart.
pub fn public_catalog_condition() -> Condition {
    use crate::models::book::Column;
    Condition::all()
        .add(Column::Owned.eq(true))
        .add(Column::Private.eq(false))
        .add(
            Condition::any()
                .add(
                    Condition::all()
                        .add(Column::Isbn.is_not_null())
                        .add(Column::Isbn.ne("")),
                )
                .add(Column::Title.ne("")),
        )
}

// ---------------------------------------------------------------------------
// Local config (stored in hub_directory_config, singleton row)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DirectoryConfig {
    pub node_id: String,
    pub write_token: String,
    pub is_listed: bool,
    pub requires_approval: bool,
    pub accept_from: String,
    pub allow_borrowing: bool,
    pub recovery_code: Option<String>,
    /// SHA-256 hex digest of the last catalog payload successfully
    /// pushed to (or confirmed by) the hub. Used to skip redundant
    /// uploads (ADR-027). None until the first successful push.
    pub last_catalog_hash: Option<String>,
    /// RFC3339 instant of the last catalog push that actually reached the
    /// hub (HTTP 200 or 304). The ADR-027 fast path only skips the network
    /// while this is fresh, so the hub's cached-catalog TTL keeps getting
    /// bumped even when the catalog never changes locally. None until the
    /// first confirmed push (and reset together with the hash on recovery).
    pub last_catalog_pushed_at: Option<String>,
    /// Version carried inside the last encrypted catalog the hub accepted
    /// (ADR-072 D2). Monotonic; readers refuse a lower one. 0 until the
    /// first encrypted push.
    pub catalog_version: i64,
}

// ---------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------

/// Book ids whose hub cover was deleted after it was last uploaded, shared by
/// every `HubDirectoryService` instance.
///
/// The upload cache lives on the process-wide instance the catalog sync uses,
/// while a cover is deleted from whichever instance the caller holds (a book
/// made private, through either edit path). Without this list, a book made
/// private and then public again would hit that cache on the next sync: the
/// catalog would announce a hub URL whose blob is gone, and nothing would
/// re-upload it for the rest of the run.
static DELETED_HUB_COVERS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Orders the cover writes of one book. A book made private and public again
/// in quick succession runs a deletion in the background, then a catalog push
/// that uploads the same cover: the upload must land after the deletion, or
/// the deletion removes the cover of a public book. The other way round, a
/// push already in flight when the book becomes private must not upload its
/// cover once the deletion is done.
///
/// So a withdrawal is listed in `PENDING_COVER_WITHDRAWALS` before its caller
/// returns, without waiting on anything, and its task deletes under
/// `COVER_WRITES`. An upload first waits until no withdrawal of its book is
/// pending, then takes `COVER_WRITES` and checks the book is still public.
/// The list holds one entry per withdrawal, not per book: two overlapping
/// withdrawals of the same book are both waited for.
static COVER_WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static PENDING_COVER_WITHDRAWALS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Longest an upload waits for pending withdrawals of its book. A deletion
/// gives up after the client's 10 s timeout; this only guards against a
/// withdrawal that never reports back, so a push is never held for good.
const WITHDRAWAL_WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long the hub copies of missing covers are left alone after one of
/// their deletions failed (ADR-077 D4). They are deleted one request each,
/// before the catalog push, and a push follows every book edit: without
/// this, a library with hundreds of missing covers would send, or wait the
/// 10 s timeout of, one failing request per cover at every push.
const MISSING_COVER_DELETION_PAUSE: std::time::Duration = std::time::Duration::from_secs(60);

fn withdrawal_pending(book_id: &str) -> bool {
    PENDING_COVER_WITHDRAWALS
        .lock()
        .map(|pending| pending.iter().any(|id| id == book_id))
        .unwrap_or(false)
}

/// One pending withdrawal, listed for as long as this value lives. Dropped
/// when its task ends, panics or is cancelled with its runtime, so an upload
/// never waits on a withdrawal that is gone.
struct PendingWithdrawal(String);

impl PendingWithdrawal {
    fn begin(book_id: &str) -> Self {
        if let Ok(mut list) = PENDING_COVER_WITHDRAWALS.lock() {
            list.push(book_id.to_string());
        }
        Self(book_id.to_string())
    }
}

impl Drop for PendingWithdrawal {
    fn drop(&mut self) {
        if let Ok(mut list) = PENDING_COVER_WITHDRAWALS.lock()
            && let Some(at) = list.iter().position(|id| *id == self.0)
        {
            list.swap_remove(at);
        }
    }
}

fn note_hub_cover_deleted(book_id: &str) {
    if let Ok(mut deleted) = DELETED_HUB_COVERS.lock()
        && !deleted.iter().any(|id| id == book_id)
    {
        deleted.push(book_id.to_string());
    }
}

/// Whether the hub cover of `book_id` was deleted since its last upload,
/// clearing the note: the caller is about to upload it again.
fn take_hub_cover_deleted(book_id: &str) -> bool {
    let Ok(mut deleted) = DELETED_HUB_COVERS.lock() else {
        return false;
    };
    let before = deleted.len();
    deleted.retain(|id| id != book_id);
    deleted.len() != before
}

/// One cover this run already pushed to the hub, so the next catalog sync can
/// skip the read, the re-encode and the POST.
struct UploadedCover {
    /// Identity of the file that was sent. Modification time alone is not
    /// enough: it has second resolution on some filesystems, and a photo
    /// replaced within the same second would then be masked.
    modified: std::time::SystemTime,
    len: u64,
    /// What the cover was sent as: in clear, or under which key (ADR-077).
    /// A hit counts only when this matches the push under way, so a
    /// rotation or a change of mode inside one run sends the cover again.
    sent_as: CoverSentAs,
    /// The URL the upload returned, replayed verbatim on a hit. The catalog
    /// builder fills its entry from this value, so a hit MUST answer with the
    /// URL and not merely report success: `None` would push a catalog with no
    /// cover and leave every follower on a placeholder.
    hub_url: String,
}

/// What a cover upload attempt actually did, so the caller can tell a real POST
/// from a replayed cache hit and skip the bookkeeping a hit cannot have
/// invalidated.
pub enum CoverUpload {
    /// The file was read, re-encoded and POSTed to the hub.
    Sent(String),
    /// Already sent during this run and untouched since: nothing left the
    /// device, and the URL is the one the original upload returned.
    AlreadySent(String),
    /// The row names a local custom cover whose bytes are not on this device.
    /// Nothing was read, nothing was sent, and nothing failed.
    Missing,
    /// The book became private (or left the library) after the catalog
    /// builder selected it: nothing was sent, and the cover must not be.
    NoLongerPublic,
}

/// Why a cover upload attempt failed, and whether it got as far as reading
/// the file: only a cover that is on this device keeps its hub address in
/// the catalog when its upload fails (ADR-077).
#[derive(Debug)]
pub struct CoverUploadFailure {
    reason: String,
    local_file_read: bool,
}

impl CoverUploadFailure {
    fn before_read(reason: String) -> Self {
        Self {
            reason,
            local_file_read: false,
        }
    }

    fn after_read(reason: String) -> Self {
        Self {
            reason,
            local_file_read: true,
        }
    }
}

impl std::fmt::Display for CoverUploadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

/// What the catalog entry of a book with a local cover can say after the
/// upload attempt of one push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalCoverOutcome {
    /// The hub holds the cover as this push sends it (sent now, or earlier
    /// in this run). Carries its address.
    OnHub(String),
    /// The upload failed although the file is on this device. Carries the
    /// address the hub serves this book's cover at: the entry keeps it
    /// (ADR-077), so a reader keeps the image it cached, or gets the hub's
    /// 404, instead of an entry with no cover until a later push.
    UploadFailed(String),
    /// Nothing to advertise: the file is not on this device, the book is
    /// no longer public, or the address cannot be built.
    NoAddress,
}

impl LocalCoverOutcome {
    /// The address, only when the hub holds this push's upload.
    pub fn uploaded(self) -> Option<String> {
        match self {
            Self::OnHub(address) => Some(address),
            Self::UploadFailed(_) | Self::NoAddress => None,
        }
    }

    /// The address the catalog entry carries, upload gone through or not.
    pub fn catalog_address(self) -> Option<String> {
        match self {
            Self::OnHub(address) | Self::UploadFailed(address) => Some(address),
            Self::NoAddress => None,
        }
    }
}

/// Outcome of [`HubDirectoryService::revoke_follow_for_peer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FollowRevocation {
    /// Nothing to revoke: no hub identity on either side.
    Skipped,
    /// The hub removed the follow (active or still pending).
    Revoked,
    /// The hub call failed. Nothing retries it: the follow stays on the hub
    /// until the user unfollows the library from the directory.
    Failed(String),
}

pub struct HubDirectoryService {
    pub(crate) http_client: Client,
    /// Covers already uploaded during this run, keyed by book id.
    ///
    /// Deliberately in memory and not persisted (ADR-044 A.6 defers the shared
    /// marker). The catalog push is debounced 5s behind every book edit, so a
    /// cataloguing session used to re-send every custom cover once per edit.
    /// This collapses that to once per run. Dying with the process is the
    /// feature, not a limitation: if the hub ever loses a blob, the next launch
    /// re-uploads it with no bookkeeping to repair.
    ///
    /// Bounded by construction, one entry per catalogued book carrying a custom
    /// cover, so it cannot outgrow the `entries` vector the same sync builds. No
    /// eviction policy on top: capping it would mean dropping entries a sync
    /// still needs and re-uploading them, which is the cost this exists to
    /// avoid.
    uploaded_covers: std::sync::Mutex<std::collections::HashMap<String, UploadedCover>>,
    /// Books whose hub cover this run already deleted because the local
    /// file is missing (ADR-077 D4), so each push does not delete it again.
    /// In memory like `uploaded_covers`, and bounded the same way: at most
    /// one entry per catalogued book naming a local cover.
    missing_covers_deleted: std::sync::Mutex<std::collections::HashSet<String>>,
    /// When such a deletion last failed, see [`MISSING_COVER_DELETION_PAUSE`].
    missing_cover_deletion_failed_at: std::sync::Mutex<Option<std::time::Instant>>,
    /// Reader side (ADR-077): the cover keys of the followed libraries,
    /// in memory for the run, never on disk.
    pub(crate) reader_cover_keys: super::hub_cover_read::ReaderCoverKeys,
}

impl HubDirectoryService {
    pub fn new() -> Self {
        let http_client = Client::builder()
            .user_agent("BiblioGenius/1.0")
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            http_client,
            uploaded_covers: std::sync::Mutex::new(std::collections::HashMap::new()),
            missing_covers_deleted: std::sync::Mutex::new(std::collections::HashSet::new()),
            missing_cover_deletion_failed_at: std::sync::Mutex::new(None),
            reader_cover_keys: Default::default(),
        }
    }

    /// Drop every remembered upload. Called when the hub registration is
    /// purged: the node id is part of the URLs handed back on a hit, and the
    /// hub no longer holds any of the blobs.
    pub fn forget_uploaded_covers(&self) {
        if let Ok(mut cache) = self.uploaded_covers.lock() {
            cache.clear();
        }
        if let Ok(mut deleted) = self.missing_covers_deleted.lock() {
            deleted.clear();
        }
        if let Ok(mut failed_at) = self.missing_cover_deletion_failed_at.lock() {
            *failed_at = None;
        }
    }

    /// Forget one book's remembered upload, so the next sync really re-sends it.
    ///
    /// Called whenever an upload attempt fails. It keeps the invariant a cache
    /// hit relies on: a hit means the last attempt for this exact file
    /// succeeded, so the failure flag it cleared is still clear. Without this,
    /// a cover that failed once (file briefly unreadable) and then came back
    /// unchanged would hit the cache, skip the flag clearing, and keep a
    /// "cover not synced" badge forever on a cover the hub actually holds.
    fn forget_uploaded_cover(&self, book_id: &str) {
        if let Ok(mut cache) = self.uploaded_covers.lock() {
            cache.remove(book_id);
        }
    }

    /// The URL already returned for this exact file, if it was uploaded during
    /// this run, as what the push under way sends (`sent_as`), and has not
    /// been touched since.
    ///
    /// The entry is also checked against the hub currently configured. The
    /// remembered URL carries the hub host and the node id, and a registration
    /// can be purged mid-run: `api/peer/relay_config.rs` drops the directory
    /// config when the hub URL changes, and the re-registration that follows
    /// yields a different node id. Replaying the old URL would then publish, to
    /// the new hub's followers, cover links pointing at a node that holds none
    /// of the blobs, with no upload ever correcting it for the rest of the run.
    ///
    /// This covers every purge path that can strike mid-run with books still in
    /// the catalog: the hub-URL changes are caught here, and the explicit
    /// `hub_directory_purge_config` clears the cache outright. The startup path
    /// runs before anything is cached, and the full app reset leaves no book to
    /// look up.
    fn cached_cover_url(
        &self,
        book_id: &str,
        modified: std::time::SystemTime,
        len: u64,
        sent_as: &CoverSentAs,
    ) -> Option<String> {
        if take_hub_cover_deleted(book_id) {
            self.forget_uploaded_cover(book_id);
            return None;
        }
        let current_hub = Self::hub_base_url().ok()?;
        let prefix = format!("{current_hub}/api/directory/");
        let cache = self.uploaded_covers.lock().ok()?;
        let hit = cache.get(book_id)?;
        (hit.modified == modified
            && hit.len == len
            && hit.sent_as == *sent_as
            && hit.hub_url.starts_with(&prefix))
        .then(|| hit.hub_url.clone())
    }

    fn remember_uploaded_cover(
        &self,
        book_id: &str,
        modified: std::time::SystemTime,
        len: u64,
        sent_as: CoverSentAs,
        hub_url: &str,
    ) {
        // The hub holds a cover again: if its file goes missing later, that
        // copy has to be deleted in turn.
        if let Ok(mut deleted) = self.missing_covers_deleted.lock() {
            deleted.remove(book_id);
        }
        if let Ok(mut cache) = self.uploaded_covers.lock() {
            cache.insert(
                book_id.to_string(),
                UploadedCover {
                    modified,
                    len,
                    sent_as,
                    hub_url: hub_url.to_string(),
                },
            );
        }
    }

    // -----------------------------------------------------------------------
    // Hub URL: reads HUB_URL env var, which is kept in sync with
    // my_relay_config.relay_url (set at startup and on relay setup).
    // The .env value is only used as initial default before relay is configured.
    //
    // Two readers. `hub_base_url` only names the hub (to compare addresses,
    // to key a cache): it sends nothing and ignores the gate.
    // `hub_base_url_for_request` is the one a request is built from: it
    // refuses while the hub gate is closed (ADR-073), so no request to the
    // hub can be written without going through the gate.
    // -----------------------------------------------------------------------

    pub(crate) fn hub_base_url() -> Result<String, HubDirectoryError> {
        std::env::var("HUB_URL")
            .map(|u| u.trim_end_matches('/').to_string())
            .map_err(|_| {
                HubDirectoryError::Config("HUB_URL environment variable not set".to_string())
            })
    }

    /// The hub address to send a request to, or `HubSilenced` while the hub
    /// gate is closed.
    pub(crate) fn hub_base_url_for_request() -> Result<String, HubDirectoryError> {
        crate::services::hub_gate::ensure_open()?;
        Self::hub_base_url()
    }

    // -----------------------------------------------------------------------
    // Local config persistence
    // -----------------------------------------------------------------------

    pub async fn get_config(
        db: &DatabaseConnection,
    ) -> Result<Option<DirectoryConfig>, HubDirectoryError> {
        let backend = db.get_database_backend();
        let result = db
            .query_one(Statement::from_string(
                backend,
                "SELECT node_id, write_token, is_listed, requires_approval, accept_from, allow_borrowing, recovery_code, last_catalog_hash, last_catalog_pushed_at, catalog_version
                 FROM hub_directory_config WHERE id = 1"
                    .to_owned(),
            ))
            .await?;

        let Some(row) = result else {
            return Ok(None);
        };

        Ok(Some(DirectoryConfig {
            node_id: row.try_get("", "node_id")?,
            write_token: row.try_get("", "write_token")?,
            is_listed: row.try_get::<i32>("", "is_listed")? != 0,
            requires_approval: row.try_get::<i32>("", "requires_approval")? != 0,
            accept_from: row.try_get("", "accept_from")?,
            allow_borrowing: row.try_get::<i32>("", "allow_borrowing").unwrap_or(1) != 0,
            recovery_code: row.try_get::<String>("", "recovery_code").ok(),
            last_catalog_hash: row.try_get::<String>("", "last_catalog_hash").ok(),
            last_catalog_pushed_at: row.try_get::<String>("", "last_catalog_pushed_at").ok(),
            catalog_version: row.try_get::<i64>("", "catalog_version").unwrap_or(0),
        }))
    }

    async fn save_config(
        db: &DatabaseConnection,
        config: &DirectoryConfig,
    ) -> Result<(), HubDirectoryError> {
        let now = chrono::Utc::now().to_rfc3339();
        let backend = db.get_database_backend();
        db.execute(Statement::from_string(
            backend,
            format!(
                "INSERT INTO hub_directory_config
                     (id, node_id, write_token, is_listed, requires_approval, accept_from, allow_borrowing, recovery_code, created_at, updated_at)
                 VALUES (1, '{node_id}', '{write_token}', {is_listed}, {requires_approval}, '{accept_from}', {allow_borrowing}, {recovery_code}, '{now}', '{now}')
                 ON CONFLICT(id) DO UPDATE SET
                     node_id           = excluded.node_id,
                     write_token       = excluded.write_token,
                     is_listed         = excluded.is_listed,
                     requires_approval = excluded.requires_approval,
                     accept_from       = excluded.accept_from,
                     allow_borrowing   = excluded.allow_borrowing,
                     recovery_code     = COALESCE(excluded.recovery_code, hub_directory_config.recovery_code),
                     updated_at        = excluded.updated_at",
                node_id          = config.node_id.replace('\'', "''"),
                write_token      = config.write_token.replace('\'', "''"),
                is_listed        = if config.is_listed { 1 } else { 0 },
                requires_approval = if config.requires_approval { 1 } else { 0 },
                accept_from      = config.accept_from.replace('\'', "''"),
                allow_borrowing  = if config.allow_borrowing { 1 } else { 0 },
                recovery_code    = config.recovery_code.as_ref()
                    .map(|c| format!("'{}'", c.replace('\'', "''")))
                    .unwrap_or_else(|| "NULL".to_string()),
                now              = now,
            ),
        ))
        .await?;
        Ok(())
    }

    /// Persist the state of the last catalog push confirmed by the hub: the
    /// payload hash (so the next identical sync can skip the HTTP round-trip,
    /// ADR-027) and the instant of confirmation (200 or 304). That timestamp
    /// bounds the fast path: once it goes stale the next sync re-pushes so
    /// the hub's cached-catalog TTL is refreshed.
    ///
    /// Passing `None` resets both, which forces the next sync to re-push
    /// unconditionally (used after recovery where the hub's cached catalog
    /// may have been lost).
    pub(crate) async fn record_catalog_push_state(
        db: &DatabaseConnection,
        hash: Option<&str>,
    ) -> Result<(), HubDirectoryError> {
        let now = chrono::Utc::now().to_rfc3339();
        let pushed_at: Option<String> = hash.map(|_| now.clone());
        db.execute(Statement::from_sql_and_values(
            db.get_database_backend(),
            "UPDATE hub_directory_config
             SET last_catalog_hash = ?,
                 last_catalog_pushed_at = ?,
                 updated_at = ?
             WHERE id = 1",
            [
                hash.map(str::to_string).into(),
                pushed_at.into(),
                now.into(),
            ],
        ))
        .await?;
        Ok(())
    }

    /// Returns the current write_token for Keychain backup (reinstall recovery).
    /// Returns None if not yet registered.
    pub async fn get_write_token(
        db: &DatabaseConnection,
    ) -> Result<Option<String>, HubDirectoryError> {
        let backend = db.get_database_backend();
        let result = db
            .query_one(Statement::from_string(
                backend,
                "SELECT write_token FROM hub_directory_config WHERE id = 1".to_owned(),
            ))
            .await?;
        Ok(result.and_then(|row| row.try_get::<String>("", "write_token").ok()))
    }

    /// Imports a write_token recovered from Keychain after reinstall.
    /// Creates a minimal config row so the next register_or_update() can
    /// authenticate with the hub instead of failing with 401.
    pub async fn import_write_token(
        db: &DatabaseConnection,
        node_id: &str,
        write_token: &str,
    ) -> Result<(), HubDirectoryError> {
        let now = chrono::Utc::now().to_rfc3339();
        let backend = db.get_database_backend();
        db.execute(Statement::from_string(
            backend,
            format!(
                "INSERT INTO hub_directory_config
                     (id, node_id, write_token, is_listed, requires_approval, accept_from, allow_borrowing, created_at, updated_at)
                 VALUES (1, '{node_id}', '{write_token}', 0, 1, 'everyone', 1, '{now}', '{now}')
                 ON CONFLICT(id) DO UPDATE SET
                     node_id     = excluded.node_id,
                     write_token = excluded.write_token,
                     updated_at  = excluded.updated_at",
                node_id     = node_id.replace('\'', "''"),
                write_token = write_token.replace('\'', "''"),
                now         = now,
            ),
        ))
        .await?;
        Ok(())
    }

    /// Forgets the hub registration: the `hub_directory_config` row and,
    /// with it, the catalog key (ADR-072). Every path that drops the row
    /// goes through here (hub change, 401 recovery, startup hub mismatch,
    /// app reset), because the catalog version readers compare lives in
    /// that row: a new registration under the same key id would restart at
    /// version 1 and be refused by every reader as a rollback. Retiring the
    /// key gives the next registration a fresh key id, hence a fresh
    /// version history on the reader side.
    pub async fn purge_local_config(
        db: &DatabaseConnection,
        key_store: &crate::services::hub_catalog_key_store::CatalogKeyStore,
    ) -> Result<(), HubDirectoryError> {
        use crate::services::hub_catalog_key_store::CatalogKeyStore;
        use sea_orm::TransactionTrait;

        // One transaction: a row gone with its key still live would be the
        // very restart-at-version-1 this helper exists to prevent.
        let txn = db.begin().await?;
        txn.execute(Statement::from_string(
            txn.get_database_backend(),
            "DELETE FROM hub_directory_config".to_owned(),
        ))
        .await?;
        CatalogKeyStore::retire_rows(&txn)
            .await
            .map_err(HubDirectoryError::Config)?;
        txn.commit().await?;
        key_store.forget();
        Ok(())
    }

    /// Forgets everything this process remembers of the hub registration:
    /// the row and the catalog key ([`Self::purge_local_config`]), the
    /// cover upload failures, and the covers this run already uploaded.
    /// Once unregistered, the old warnings would never clear, and the
    /// remembered uploads hand back addresses of blobs the hub no longer
    /// holds: the next registration starts from nothing. Shared by the 401
    /// recovery and by the withdrawal of the registration (ADR-073 D4).
    pub async fn forget_registration(
        &self,
        db: &DatabaseConnection,
        key_store: &crate::services::hub_catalog_key_store::CatalogKeyStore,
    ) -> Result<(), HubDirectoryError> {
        Self::purge_local_config(db, key_store).await?;
        Self::reset_all_hub_cover_upload_failures(db).await;
        self.forget_uploaded_covers();
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Profile
    // -----------------------------------------------------------------------

    /// Counts the books the hub catalog exposes (see
    /// [`public_catalog_condition`]). This is the number advertised as the
    /// profile's `book_count`, so the library header never announces books a
    /// follower cannot find in the catalog.
    pub async fn count_public_catalog_books(
        db: &DatabaseConnection,
    ) -> Result<i64, HubDirectoryError> {
        use crate::models::book::Entity as BookEntity;
        use sea_orm::{EntityTrait, PaginatorTrait, QueryFilter};

        let count = BookEntity::find()
            .filter(public_catalog_condition())
            .count(db)
            .await?;
        Ok(count as i64)
    }

    /// Build the JSON body for a hub directory register/update request.
    ///
    /// `book_count` is passed separately from `params`: it is derived from the
    /// catalog, not supplied by the caller (see [`RegisterParams`]).
    ///
    /// Most optional fields follow "Some = set, None = leave alone": the key
    /// is only added to the body when the caller passes a value. The hub's
    /// upsert handler uses array_key_exists, so absent keys preserve the
    /// stored value.
    ///
    /// `location_city_id` deliberately breaks that pattern: ADR-035 §8
    /// requires that toggling off "Partager ma ville" clears the hub side
    /// immediately. We therefore always include the key, sending JSON null
    /// when the caller passes None so the hub overwrites the stored value.
    fn build_register_body(params: &RegisterParams, book_count: i64) -> serde_json::Value {
        let mut body = serde_json::json!({
            "node_id":           params.node_id,
            "display_name":      params.display_name,
            "book_count":        book_count,
            "accept_from":       params.accept_from,
        });

        // The visibility flags follow "Some = set, None = leave alone" too:
        // the hub's upsert reads them with isset, so an absent key keeps
        // the stored value (see `RegisterParams`).
        if let Some(listed) = params.is_listed {
            body["is_listed"] = serde_json::Value::Bool(listed);
        }
        if let Some(approval) = params.requires_approval {
            body["requires_approval"] = serde_json::Value::Bool(approval);
        }
        if let Some(borrowing) = params.allow_borrowing {
            body["allow_borrowing"] = serde_json::Value::Bool(borrowing);
        }

        if let Some(ref desc) = params.description {
            body["description"] = serde_json::Value::String(desc.clone());
        }
        if let Some(ref country) = params.location_country {
            body["location_country"] = serde_json::Value::String(country.clone());
        }
        // ADR-035 §8: always include the key so None propagates as a clear.
        body["location_city_id"] = match params.location_city_id {
            Some(id) => serde_json::Value::Number(id.into()),
            None => serde_json::Value::Null,
        };
        // ADR-076 D5: the capability to open sealed borrow requests travels
        // with the key that opens them, and only when the caller says the
        // identity behind that key is loaded. The hub reads an absent
        // `sealed_borrow` as false, so a body without it withdraws it.
        if let Some(ref key) = params.x25519_public_key {
            body["x25519_public_key"] = serde_json::Value::String(key.clone());
            if params.declare_sealed_borrow {
                body["sealed_borrow"] = serde_json::Value::Bool(true);
            }
        }
        if let Some(ref url) = params.website {
            body["website"] = serde_json::Value::String(url.clone());
        }
        if let Some(ref model) = params.device_model {
            body["device_model"] = serde_json::Value::String(model.clone());
        }
        if let Some(ref fp) = params.device_fingerprint {
            body["device_fingerprint"] = serde_json::Value::String(fp.clone());
        }
        if let Some(ref v) = params.app_version {
            body["app_version"] = serde_json::Value::String(v.clone());
        }
        if let Some(ref url) = params.relay_url {
            body["relay_url"] = serde_json::Value::String(url.clone());
        }
        if let Some(ref mid) = params.relay_mailbox_id {
            body["relay_mailbox_id"] = serde_json::Value::String(mid.clone());
        }
        if let Some(ref wt) = params.relay_write_token {
            body["relay_write_token"] = serde_json::Value::String(wt.clone());
        }
        if let Some(ref ac) = params.avatar_config
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(ac)
        {
            body["avatar_config"] = val;
        }

        body
    }

    /// Registers the library with the hub directory (first call) or updates its profile.
    /// On first registration, the hub returns a write_token that is persisted locally.
    pub async fn register_or_update(
        &self,
        db: &DatabaseConnection,
        params: RegisterParams,
    ) -> Result<DirectoryConfig, HubDirectoryError> {
        let hub_url = Self::hub_base_url_for_request()?;
        let existing = Self::get_config(db).await?;

        // The profile upsert and the catalog push both write `book_count` on
        // the hub, last one wins. Deriving it from the catalog here keeps the
        // two writers in agreement whichever lands last.
        let book_count = Self::count_public_catalog_books(db).await?;
        let body = Self::build_register_body(&params, book_count);

        let initial_token = existing.as_ref().map(|c| c.write_token.clone());
        let has_auth = initial_token.is_some();

        let provenance = crate::services::relay_session::classify_mailbox_provenance(
            params.relay_mailbox_id.as_deref(),
        );

        tracing::info!(
            "Hub directory: register_or_update node_id={} hub={} auth={} relay_mailbox={} mailbox_fresh={}",
            &params.node_id[..12.min(params.node_id.len())],
            hub_url,
            has_auth,
            params.relay_mailbox_id.as_deref().unwrap_or("none"),
            matches!(
                provenance,
                crate::services::relay_session::MailboxProvenance::Fresh
            ),
        );

        if provenance == crate::services::relay_session::MailboxProvenance::Restored {
            // Diagnostic: the mailbox_uuid about to be advertised to the hub
            // was loaded from my_relay_config at startup, not minted this
            // session. If the hub has since purged it (device-fingerprint
            // dedup, admin purge, orphan cleanup) peers will silently hit
            // "deposit to non-existent mailbox". poll_inner() auto-recreates
            // on 404 but only if the poller is actually running against this
            // hub; this WARN surfaces the risk at the source so it can be
            // correlated with hub-side dashboard counters.
            let mid = params.relay_mailbox_id.as_deref().unwrap_or("");
            tracing::warn!(
                "Hub directory: advertising relay_mailbox_id={} restored from my_relay_config \
                 (not created this session) - may be stale if hub has purged it",
                &mid[..12.min(mid.len())],
            );
        }

        let response = self
            .send_profile_upsert(&hub_url, &body, initial_token.as_deref())
            .await?;

        // Self-heal path: a 401 on an existing profile usually means the
        // local write_token no longer matches the hub (e.g. the client was
        // reinstalled, or an older build wiped hub_directory_config during
        // a same-URL relay re-setup). If a recovery_code is stored locally
        // (migration 064+), exchange it for a fresh write_token via
        // /recover and retry the upsert once. All other 4xx/5xx bubble up.
        let (response, recovered) = if response.status().as_u16() == 401
            && let Some(ref cfg) = existing
            && let Some(recovery_code) = cfg.recovery_code.clone()
        {
            let _ = response.text().await; // drain for logging hygiene
            tracing::warn!(
                "Hub directory: 401 on profile upsert, attempting auto-recovery via stored recovery_code"
            );
            match self.recover(db, &params.node_id, &recovery_code).await {
                Ok(recovered) => {
                    tracing::info!(
                        "Hub directory: auto-recovery succeeded, retrying profile upsert"
                    );
                    let retry = self
                        .send_profile_upsert(&hub_url, &body, Some(&recovered.write_token))
                        .await?;
                    (retry, Some(recovered))
                }
                Err(e) => {
                    tracing::warn!("Hub directory: auto-recovery failed: {e}");
                    return Err(HubDirectoryError::Hub(
                        401,
                        "Unauthorized; auto-recovery failed".to_string(),
                    ));
                }
            }
        } else {
            (response, None)
        };

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            tracing::warn!("Hub directory: register_or_update failed {status}: {msg}");
            return Err(HubDirectoryError::Hub(status, msg));
        }

        tracing::info!("Hub directory: register_or_update succeeded (status={status})");

        let profile: HubProfile = response
            .json()
            .await
            .map_err(|e| HubDirectoryError::Network(e.to_string()))?;

        // "Created" for an installation that held a local copy: the hub no
        // longer knew this node id (ADR-073 removes a profile nobody may
        // read after 30 days of silence) and registered it anew, with its
        // own defaults.
        let recreated = status == 201 && existing.is_some();
        let settings_to_restore = existing
            .as_ref()
            .filter(|_| recreated)
            .and_then(|previous| owner_settings_to_restore(previous, &params, &profile));

        let write_token = profile
            .write_token
            .or_else(|| recovered.as_ref().map(|c| c.write_token.clone()))
            .or_else(|| existing.as_ref().map(|c| c.write_token.clone()))
            .ok_or_else(|| {
                HubDirectoryError::Config("Hub did not return write_token".to_string())
            })?;

        // After auto-recovery, keep the fresh recovery_code from /recover if
        // the profile response didn't supply one; the previous code is now
        // burned on the hub and must not be re-persisted.
        let recovery_code = profile
            .recovery_code
            .or_else(|| recovered.as_ref().and_then(|c| c.recovery_code.clone()));

        // recover() resets last_catalog_hash to force a fresh push (ADR-027),
        // and a profile the hub just recreated has no catalog at all.
        // Otherwise, keep whatever we had before.
        let last_catalog_hash = if recovered.is_some() || recreated {
            None
        } else {
            existing.as_ref().and_then(|c| c.last_catalog_hash.clone())
        };
        let last_catalog_pushed_at = if recovered.is_some() || recreated {
            None
        } else {
            existing
                .as_ref()
                .and_then(|c| c.last_catalog_pushed_at.clone())
        };

        // The visibility flags are the owner's: what this call sent,
        // otherwise the previous local value. The hub's answer may close
        // them (unlisted, approval required), never open them. The one
        // exception is the update that follows a Keychain restore, when it
        // sets no flag: the hub's answer is then taken as the owner's.
        let adopt = params.adopt_hub_visibility
            && params.is_listed.is_none()
            && params.requires_approval.is_none();
        let visibility = if adopt {
            Visibility::chosen_by_owner(
                profile.is_listed,
                Some(profile.requires_approval),
                existing.as_ref(),
            )
        } else {
            Visibility::chosen_by_owner(
                params.is_listed,
                params.requires_approval,
                existing.as_ref(),
            )
            .after_hub_answer(profile.is_listed, profile.requires_approval)
        };
        let config = DirectoryConfig {
            node_id: params.node_id,
            write_token,
            is_listed: visibility.is_listed,
            requires_approval: visibility.requires_approval,
            accept_from: params.accept_from,
            allow_borrowing: profile
                .allow_borrowing
                .or(params.allow_borrowing)
                .or(existing.as_ref().map(|c| c.allow_borrowing))
                .unwrap_or(true),
            recovery_code,
            last_catalog_hash,
            last_catalog_pushed_at,
            // Not written by save_config: the column keeps its value, and the
            // hub keeps serving the ciphertext that carries it.
            catalog_version: existing.as_ref().map(|c| c.catalog_version).unwrap_or(0),
        };

        // The fresh token first, before anything else is asked of the hub:
        // it is handed out once, and an installation that loses it (the app
        // killed during the next request) stays refused for good.
        Self::save_config(db, &config).await?;
        if recreated {
            // save_config leaves the push state alone: without this the
            // local skip could hold back the catalog the new profile lacks.
            // After the save: a failure here only costs a skipped push,
            // which the next catalog change or keep-alive makes up for. It
            // must not end the call: the settings below would never go back.
            if let Err(e) = Self::record_catalog_push_state(db, None).await {
                tracing::warn!("Hub: catalog push state not reset after re-creation: {e}");
            }
        }

        // The owner's settings go back right away, so the purge changes
        // nothing for them. Best effort: the registration itself succeeded,
        // and on failure the local copy keeps the hub's defaults, which are
        // closed (unlisted, approval required).
        let mut config = config;
        if let Some(settings) = settings_to_restore {
            tracing::info!(
                "Hub directory: profile recreated by the hub, sending the owner's settings back"
            );
            let mut restore_body = body.clone();
            restore_body["requires_approval"] = serde_json::Value::Bool(settings.requires_approval);
            restore_body["allow_borrowing"] = serde_json::Value::Bool(settings.allow_borrowing);
            match self
                .send_profile_upsert(&hub_url, &restore_body, Some(&config.write_token))
                .await
            {
                Ok(restored) if restored.status().is_success() => {
                    match restored.json::<HubProfile>().await {
                        Ok(restored) => {
                            // What was sent back is the owner's previous
                            // choice; the answer may only close it.
                            config.requires_approval =
                                settings.requires_approval || restored.requires_approval;
                            config.allow_borrowing =
                                restored.allow_borrowing.unwrap_or(config.allow_borrowing);
                            Self::save_config(db, &config).await?;
                        }
                        Err(e) => tracing::warn!(
                            "Hub directory: unreadable answer while restoring settings: {e}"
                        ),
                    }
                }
                Ok(restored) => tracing::warn!(
                    "Hub directory: restoring the owner's settings failed ({})",
                    restored.status()
                ),
                Err(e) => {
                    tracing::warn!("Hub directory: restoring the owner's settings failed: {e}")
                }
            }
        }
        Ok(config)
    }

    /// POST the profile upsert body to `/api/directory/profile`, optionally
    /// carrying a Bearer token. Factored out so the 401 auto-recovery path
    /// can replay the request with fresh credentials without duplicating
    /// the body construction.
    async fn send_profile_upsert(
        &self,
        hub_url: &str,
        body: &serde_json::Value,
        bearer_token: Option<&str>,
    ) -> Result<reqwest::Response, HubDirectoryError> {
        let mut req = self
            .http_client
            .post(format!("{hub_url}/api/directory/profile"));
        if let Some(token) = bearer_token {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        req.json(body).send().await.map_err(|e| {
            tracing::warn!("Hub directory: network error: {e}");
            HubDirectoryError::Network(e.to_string())
        })
    }

    /// Returns the locally stored recovery code, if any.
    pub async fn get_recovery_code(
        db: &DatabaseConnection,
    ) -> Result<Option<String>, HubDirectoryError> {
        let backend = db.get_database_backend();
        let result = db
            .query_one(Statement::from_string(
                backend,
                "SELECT recovery_code FROM hub_directory_config WHERE id = 1".to_owned(),
            ))
            .await?;
        Ok(result.and_then(|row| row.try_get::<String>("", "recovery_code").ok()))
    }

    /// Recovers a hub profile using a one-time recovery code.
    /// On success: stores the new write_token + recovery_code locally.
    pub async fn recover(
        &self,
        db: &DatabaseConnection,
        node_id: &str,
        recovery_code: &str,
    ) -> Result<DirectoryConfig, HubDirectoryError> {
        let hub_url = Self::hub_base_url_for_request()?;

        let body = serde_json::json!({
            "node_id": node_id,
            "recovery_code": recovery_code,
        });

        let response = self
            .http_client
            .post(format!("{hub_url}/api/directory/recover"))
            .json(&body)
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        let profile: HubProfile = response
            .json()
            .await
            .map_err(|e| HubDirectoryError::Network(e.to_string()))?;

        let write_token = profile.write_token.ok_or_else(|| {
            HubDirectoryError::Config("Hub did not return write_token on recovery".to_string())
        })?;

        // Read existing config to preserve local settings (is_listed, etc.)
        let existing = Self::get_config(db).await?.unwrap_or(DirectoryConfig {
            node_id: node_id.to_string(),
            write_token: String::new(),
            is_listed: false,
            requires_approval: true,
            accept_from: "everyone".to_string(),
            allow_borrowing: true,
            recovery_code: None,
            last_catalog_hash: None,
            last_catalog_pushed_at: None,
            catalog_version: 0,
        });

        // On recovery the hub's cached catalog may have been dropped or
        // drifted; clear the local hash so the next sync re-pushes
        // unconditionally (ADR-027).
        // The visibility flags stay the owner's: the hub's answer may close
        // them, never open them.
        let visibility = Visibility::chosen_by_owner(None, None, Some(&existing))
            .after_hub_answer(profile.is_listed, profile.requires_approval);
        let config = DirectoryConfig {
            node_id: node_id.to_string(),
            write_token,
            is_listed: visibility.is_listed,
            requires_approval: visibility.requires_approval,
            accept_from: existing.accept_from,
            allow_borrowing: profile.allow_borrowing.unwrap_or(existing.allow_borrowing),
            recovery_code: profile.recovery_code,
            last_catalog_hash: None,
            last_catalog_pushed_at: None,
            // Kept: a version only ever climbs, and readers refuse a lower one.
            catalog_version: existing.catalog_version,
        };

        Self::save_config(db, &config).await?;
        // save_config preserves existing columns that aren't in its SET list;
        // the catalog push state (hash + pushed_at) is among them. Force a
        // reset here so the next sync re-pushes (hub's CachedCatalog may
        // have been lost/expired).
        Self::record_catalog_push_state(db, None).await?;
        tracing::info!("Hub: profile recovered via recovery code");
        Ok(config)
    }

    // -----------------------------------------------------------------------
    // Catalog cache
    // -----------------------------------------------------------------------

    /// Pushes the local catalog to the hub cache.
    ///
    /// Sends both the legacy ISBN list and enriched catalog entries (ISBN + title + author).
    /// Only meaningful for open libraries (requires_approval=false).
    ///
    /// Entries are sorted by `(isbn, book_id)` before serialization so the
    /// SHA-256 digest used for skip detection is stable across calls with
    /// the same logical content (ADR-027). The sorted order is also what
    /// gets sent to the hub, so peers always see a deterministic layout.
    ///
    /// Returns [`PushCatalogOutcome`] indicating whether the hub was
    /// actually contacted or the push was short-circuited.
    /// `mode` decides what the hub stores: the clear payloads, or a
    /// ciphertext under the library's catalog key (ADR-072). The caller
    /// decides, because only it knows whether every current reader can
    /// decrypt (D8); this function never falls back on its own.
    pub async fn push_catalog(
        &self,
        db: &DatabaseConnection,
        entries: &[CatalogEntry],
        book_count: i64,
        mode: CatalogPushMode<'_>,
    ) -> Result<PushCatalogOutcome, HubDirectoryError> {
        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        // Sort entries for hash determinism. Cheap on typical library sizes
        // (<1000 books). Cloning Strings is avoided by sorting a Vec of refs.
        let mut sorted: Vec<&CatalogEntry> = entries.iter().collect();
        sorted.sort_by(|a, b| a.isbn.cmp(&b.isbn).then_with(|| a.book_id.cmp(&b.book_id)));

        // Legacy field: plain ISBN list for backward-compatible hubs
        let isbn_list: Vec<&str> = sorted.iter().map(|e| e.isbn.as_str()).collect();
        let isbn_payload = serde_json::to_string(&isbn_list)
            .map_err(|e| HubDirectoryError::Config(e.to_string()))?;

        // Enriched field: full catalog entries
        let catalog_payload =
            serde_json::to_string(&sorted).map_err(|e| HubDirectoryError::Config(e.to_string()))?;

        // The keyed digest of an encrypted catalog is computed over the same
        // clear canonical bytes, so it stays stable while the catalog does
        // and the ADR-027 skip keeps working (ADR-072 D6).
        let catalog_hash = match &mode {
            CatalogPushMode::Clear => {
                compute_catalog_hash(&isbn_payload, &catalog_payload, book_count)
            }
            CatalogPushMode::Encrypted { key, .. } => {
                key.catalog_hash(&isbn_payload, &catalog_payload, book_count)
            }
        };

        // Fast path: same hash as last successful push → no round-trip.
        // Only allowed while the hub confirmed a push recently: the hub
        // prunes cached catalogs on a TTL, and skipping here forever (a
        // catalog that never changes locally) would let that TTL lapse and
        // leave the directory fallback empty for peers that cannot reach us
        // live. Once stale, fall through to a real push; the hub answers
        // 304 and bumps its TTL, so the keep-alive stays cheap.
        if cfg.last_catalog_hash.as_deref() == Some(catalog_hash.as_str()) {
            if hub_catalog_recently_pushed(
                cfg.last_catalog_pushed_at.as_deref(),
                chrono::Utc::now(),
            ) {
                tracing::debug!(
                    target: "hub_directory",
                    "push_catalog: skipped (local hash match)"
                );
                return Ok(PushCatalogOutcome::SkippedLocal);
            }
            tracing::info!(
                target: "hub_directory",
                "push_catalog: hash unchanged but hub TTL refresh due, pushing"
            );
        }

        let (body, pushed_version) = match &mode {
            CatalogPushMode::Clear => (
                serde_json::json!({
                    "isbn_payload": isbn_payload,
                    "catalog_payload": catalog_payload,
                    "book_count": book_count,
                    "catalog_hash": catalog_hash,
                }),
                None,
            ),
            CatalogPushMode::Encrypted {
                key,
                cover_book_ids,
            } => {
                let version = cfg.catalog_version + 1;
                let body = Self::encrypted_push_body(
                    key,
                    &cfg.node_id,
                    version,
                    &catalog_payload,
                    book_count,
                    &catalog_hash,
                    cover_book_ids,
                )?;
                (body, Some(version))
            }
        };

        let response = self
            .http_client
            .post(format!("{hub_url}/api/directory/catalog"))
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .json(&body)
            .send()
            .await?;

        let status = response.status().as_u16();

        // 304 Not Modified: hub's stored catalog already matches this hash.
        // Persist it locally so subsequent pushes can short-circuit. The
        // stored ciphertext keeps its version, so nothing to record there.
        if status == 304 {
            Self::record_catalog_push_state(db, Some(&catalog_hash)).await?;
            tracing::debug!(
                target: "hub_directory",
                "push_catalog: skipped (hub returned 304)"
            );
            return Ok(PushCatalogOutcome::SkippedRemote);
        }

        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        // 2xx success: persist the hash so the next identical push skips,
        // and the version the hub now serves so the next push goes above it.
        Self::record_catalog_push_state(db, Some(&catalog_hash)).await?;
        if let Some(version) = pushed_version {
            Self::record_catalog_version(db, version).await?;
        }
        Ok(PushCatalogOutcome::Pushed)
    }

    /// DEBUG (catalog desync investigation): best-effort beacon so a failing
    /// catalog sync self-reports into the hub's `hub_events` table (retrievable
    /// via DB backups) without access to the device log. Swallows every error:
    /// observability must never change the sync outcome or surface to the user.
    pub async fn report_sync_diag(
        &self,
        db: &DatabaseConnection,
        phase: &str,
        ok: bool,
        detail: &str,
    ) {
        let Ok(Some(cfg)) = Self::get_config(db).await else {
            return;
        };
        let Ok(hub_url) = Self::hub_base_url_for_request() else {
            return;
        };
        // Cap detail so the beacon and the stored row stay small.
        let detail: String = detail.chars().take(300).collect();
        let _ = self
            .http_client
            .post(format!("{hub_url}/api/directory/catalog/diag"))
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .json(&serde_json::json!({
                "phase": phase,
                "ok": ok,
                "detail": detail,
            }))
            .send()
            .await;
    }

    /// Uploads a cover thumbnail to the hub, in clear.
    ///
    /// Returns the public URL where the cover can be fetched.
    pub async fn upload_cover(
        &self,
        db: &DatabaseConnection,
        book_id: &str,
        jpeg_bytes: Vec<u8>,
    ) -> Result<Option<String>, HubDirectoryError> {
        self.upload_cover_as(db, book_id, jpeg_bytes, &CoverSendMode::Clear)
            .await
    }

    /// Uploads a cover thumbnail to the hub as `mode` says: the JPEG itself,
    /// or a blob encrypted for the readers of the catalog (ADR-077). The
    /// address is the same either way.
    ///
    /// Returns the URL where the cover can be fetched.
    pub async fn upload_cover_as(
        &self,
        db: &DatabaseConnection,
        book_id: &str,
        jpeg_bytes: Vec<u8>,
        mode: &CoverSendMode<'_>,
    ) -> Result<Option<String>, HubDirectoryError> {
        let waiting_since = std::time::Instant::now();
        while withdrawal_pending(book_id) && waiting_since.elapsed() < WITHDRAWAL_WAIT_LIMIT {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let _ordered = COVER_WRITES.lock().await;
        if !Self::still_public(db, book_id).await? {
            return Ok(None);
        }
        // Read after the waits, so a gate closed meanwhile still holds.
        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        let url = format!("{hub_url}/api/directory/{}/covers/{book_id}", cfg.node_id);
        // Bound to the node id and the book id of the path just built: the
        // reader reads the same two values from the cover address.
        let (body, content_type) = mode
            .body(&cfg.node_id, book_id, jpeg_bytes)
            .map_err(|e| HubDirectoryError::Config(format!("cover encryption: {e}")))?;

        let response = self
            .http_client
            .post(&url)
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        Ok(Some(format!(
            "{hub_url}/api/directory/{}/covers/{book_id}",
            cfg.node_id
        )))
    }

    /// Whether the book is still one the catalog exposes, read at upload
    /// time: the catalog builder selected it earlier, and it may have become
    /// private since.
    async fn still_public(
        db: &DatabaseConnection,
        book_id: &str,
    ) -> Result<bool, HubDirectoryError> {
        use crate::models::book::Entity as BookEntity;
        use sea_orm::{EntityTrait, PaginatorTrait, QueryFilter};
        let count = BookEntity::find_by_id(book_id.to_owned())
            .filter(public_catalog_condition())
            .count(db)
            .await?;
        Ok(count > 0)
    }

    /// Deletes the hub cover of a book that just became private, in the
    /// background. Returns at once: the caller is an edit, and must not wait
    /// on the network. The ordering with uploads is described on
    /// [`COVER_WRITES`].
    pub fn withdraw_cover_in_background(db: &DatabaseConnection, book_id: &str) {
        note_hub_cover_deleted(book_id);
        let pending = PendingWithdrawal::begin(book_id);
        let db = db.clone();
        let book_id = book_id.to_owned();
        tokio::spawn(async move {
            let ordered = COVER_WRITES.lock().await;
            if let Err(e) = Self::new().delete_cover(&db, &book_id).await {
                tracing::debug!("hub cover withdrawal skipped for book {book_id}: {e}");
            }
            // Again, whatever the outcome: an upload that ran meanwhile took
            // the first note, and a deletion the client gave up on may still
            // land on the hub after it. One extra upload is the whole cost.
            note_hub_cover_deleted(&book_id);
            drop(pending);
            drop(ordered);
        });
    }

    /// Deletes a previously uploaded cover thumbnail from the hub.
    ///
    /// Called when a book is permanently removed from the local library
    /// so the hub storage does not keep growing with orphaned covers, and
    /// when a book becomes private, since the hub serves covers without
    /// authentication.
    /// Safe to call for books that never had a hub cover: the hub
    /// returns `204 No Content` for missing files.
    ///
    /// Not called on cover replacement (re-upload overwrites the same
    /// path on the hub, so no cleanup is needed).
    pub async fn delete_cover(
        &self,
        db: &DatabaseConnection,
        book_id: &str,
    ) -> Result<(), HubDirectoryError> {
        // Noted before the request: a DELETE whose answer is lost may still
        // have removed the blob, and the cost of a wrong note is one upload.
        note_hub_cover_deleted(book_id);
        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        let url = format!("{hub_url}/api/directory/{}/covers/{book_id}", cfg.node_id);

        let response = self
            .http_client
            .delete(&url)
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        Ok(())
    }

    /// Records a failed hub cover upload so the owner's UI can surface a
    /// warning badge until the next sync retry succeeds. Side-effect only:
    /// DB errors are logged and swallowed so a bookkeeping failure never
    /// aborts the surrounding sync loop.
    pub async fn mark_hub_cover_upload_failure(db: &DatabaseConnection, book_id: &str) {
        // Device-local flag: stored in `book_local`, never on the `books` CRR
        // (ADR-044).
        let now = chrono::Utc::now().to_rfc3339();
        if let Err(e) =
            crate::infrastructure::book_local::set_cover_upload_failed_at(db, book_id, &now).await
        {
            tracing::warn!("failed to mark hub_cover_upload_failed_at for book {book_id}: {e}");
        }
    }

    /// Clears the pending-failure flag after a successful hub cover upload.
    /// Side-effect only: DB errors are logged and swallowed.
    pub async fn clear_hub_cover_upload_failure(db: &DatabaseConnection, book_id: &str) {
        if let Err(e) =
            crate::infrastructure::book_local::clear_cover_upload_failed_at(db, book_id).await
        {
            tracing::warn!("failed to clear hub_cover_upload_failed_at for book {book_id}: {e}");
        }
    }

    /// Resets the pending-failure flag on every book. Called when the library
    /// unregisters from the hub so stale warning badges do not survive a
    /// purge / re-registration cycle.
    pub async fn reset_all_hub_cover_upload_failures(db: &DatabaseConnection) {
        if let Err(e) = crate::infrastructure::book_local::clear_all_cover_upload_failures(db).await
        {
            tracing::warn!("failed to reset hub_cover_upload_failed_at: {e}");
        }
    }

    /// Reads a local cover file, resizes it to a JPEG thumbnail and uploads it
    /// to the hub as `mode` says (ADR-077), UNLESS this run already sent that
    /// exact file the same way: in clear, or under the same key. Shared pipeline
    /// so LAN peer responses and hub-stored covers stay pixel-for-pixel
    /// identical.
    ///
    /// Returns `CoverUpload::Sent` when the bytes really left the device, and
    /// `CoverUpload::AlreadySent` when the URL is replayed from `uploaded_covers`
    /// and nothing was read, re-encoded or POSTed. Both carry the same hub URL,
    /// so a caller that only wants the URL may treat them alike. A caller doing
    /// bookkeeping around the upload must not: see `process_local_cover_upload`,
    /// where clearing the failure flag on a replay would be a write with nothing
    /// to write about, and where a failed attempt has to evict the entry to keep
    /// that reasoning true.
    ///
    /// `stored_cover` is the raw `books.cover_url` value and `covers_dir` the
    /// directory covers actually live in on this device (`None` in
    /// server-binary mode). In app mode `stored_cover` never decides WHERE the
    /// read happens: reading it directly breaks on iOS as soon as the
    /// data-container UUID changes, and the resulting ENOENT would flag every
    /// custom cover as un-syncable forever.
    pub async fn resize_and_upload_cover(
        &self,
        db: &DatabaseConnection,
        book_id: &str,
        covers_dir: Option<&std::path::Path>,
        stored_cover: &str,
        mode: &CoverSendMode<'_>,
    ) -> Result<CoverUpload, CoverUploadFailure> {
        let sent_as = mode.sent_as();
        // `books.cover_url` is replicated raw across devices (account sync, ADR-044), so its
        // value is not necessarily one this device wrote: a paired device can
        // store any readable path there, and these bytes are POSTed to the hub
        // for every follower to fetch. Refusing `..` only covers half of that
        // class, since `/etc/hosts` carries no relative segment.
        //
        // So in app mode the stored value is ignored entirely and the path is
        // derived from the book's own identity, the strict pattern
        // `services/cover_sync.rs` already applies. No legitimate case changes:
        // this device's own custom covers are always `<book_id>.jpg` under
        // `covers_dir`, which is exactly what the derivation yields, and any
        // other value names a file that is absent locally, so it fails now as
        // it failed before.
        //
        // In server-binary mode there is no covers directory to derive from and
        // paths are stable, so the stored value is read as given, minus the
        // traversal segments the peer-facing endpoint also refuses. That leaves
        // the absolute-path half of the class open on that build ALONE, and
        // knowingly: it has no covers directory to key a derivation on, and it
        // does not run on the devices where a paired peer can write the column.
        // Do not read the narrower guard here as an oversight to copy outward.
        let path = match covers_dir {
            // `book_id` becomes a filename component, so an absolute or dotted
            // id would escape `covers_dir` through `join`. The derivation and
            // its allowlist live in `cover_url` so the read side asks about the
            // very file this reads, and neither can drift from the other.
            Some(dir) => {
                crate::utils::cover_url::own_local_cover_path(dir, book_id).ok_or_else(|| {
                    CoverUploadFailure::before_read(format!("refused unsafe book id {book_id}"))
                })?
            }
            None => {
                if stored_cover.split(['/', '\\']).any(|seg| seg == "..") {
                    return Err(CoverUploadFailure::before_read(format!(
                        "refused traversal path for book {book_id}"
                    )));
                }
                std::path::PathBuf::from(stored_cover)
            }
        };
        // File identity, read before the bytes: a cover already sent this run
        // and untouched since needs no read, no re-encode and no POST. `None`
        // here just means the metadata call failed, in which case the read
        // below reports the real error.
        let identity = tokio::fs::metadata(&path)
            .await
            .ok()
            .and_then(|meta| meta.modified().ok().map(|when| (when, meta.len())));

        if let Some((modified, len)) = identity
            && let Some(hub_url) = self.cached_cover_url(book_id, modified, len, &sent_as)
        {
            return Ok(CoverUpload::AlreadySent(hub_url));
        }

        // `books.cover_url` replicates but the file does not: the cover lane
        // carries it separately (ADR-046), so between the row landing on a
        // device and its bytes arriving, the derived path resolves to nothing.
        // That is an absence, not a failure, and the two must not share an exit.
        //
        // Only in app mode: there the path is derived from the book's identity,
        // so nothing being there means exactly "the bytes have not arrived".
        // The server binary has no covers directory and no cover lane, it reads
        // the stored path as given, and a path that leads nowhere there is a
        // genuine local fault worth reporting.
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && covers_dir.is_some() => {
                return Ok(CoverUpload::Missing);
            }
            Err(e) => {
                return Err(CoverUploadFailure::before_read(format!(
                    "read {}: {e}",
                    path.display()
                )));
            }
        };

        let jpeg_bytes = tokio::task::spawn_blocking(move || {
            crate::utils::cover_image::resize_to_jpeg_thumbnail(&bytes)
        })
        .await
        .map_err(|e| CoverUploadFailure::after_read(format!("spawn: {e}")))?
        .map_err(CoverUploadFailure::after_read)?;

        let Some(hub_url) = self
            .upload_cover_as(db, book_id, jpeg_bytes, mode)
            .await
            .map_err(|e| CoverUploadFailure::after_read(format!("upload: {e}")))?
        else {
            return Ok(CoverUpload::NoLongerPublic);
        };

        if let Some((modified, len)) = identity {
            self.remember_uploaded_cover(book_id, modified, len, sent_as, &hub_url);
        }
        Ok(CoverUpload::Sent(hub_url))
    }

    /// End-to-end wrapper around `resize_and_upload_cover` that also drives
    /// the `hub_cover_upload_failed_at` flag: clears it on success, sets it
    /// on failure, so the owner's UI stays in sync with the actual hub state
    /// without the caller having to remember the bookkeeping. Returns the
    /// hub URL on success, `None` on failure (already logged at ERROR).
    ///
    /// A cover whose bytes are not on this device is neither: it clears the
    /// flag and returns `None` without touching the network.
    ///
    /// Sends in clear; a catalog push that encrypts its covers calls
    /// [`Self::process_local_cover_upload_as`].
    pub async fn process_local_cover_upload(
        &self,
        db: &DatabaseConnection,
        book_id: &str,
        covers_dir: Option<&std::path::Path>,
        stored_cover: &str,
    ) -> Option<String> {
        self.process_local_cover_upload_as(
            db,
            book_id,
            covers_dir,
            stored_cover,
            &CoverSendMode::Clear,
        )
        .await
    }

    /// [`Self::process_local_cover_upload`] with the way the covers of the
    /// push under way are sent (ADR-077): in clear, or encrypted under the
    /// cover key of that push.
    pub async fn process_local_cover_upload_as(
        &self,
        db: &DatabaseConnection,
        book_id: &str,
        covers_dir: Option<&std::path::Path>,
        stored_cover: &str,
        mode: &CoverSendMode<'_>,
    ) -> Option<String> {
        self.local_cover_for_catalog(db, book_id, covers_dir, stored_cover, mode)
            .await
            .uploaded()
    }

    /// The upload attempt of one local cover for the catalog push under
    /// way, with the same bookkeeping as [`Self::process_local_cover_upload`],
    /// and what the catalog entry can say afterwards (ADR-077):
    ///
    /// - a failed upload keeps the hub address of a cover that is on this
    ///   device, in both modes;
    /// - in encrypted mode, a cover whose local file is missing is deleted
    ///   from the hub, where it may still sit as a clear JPEG sent before
    ///   the catalog was encrypted (D4).
    pub async fn local_cover_for_catalog(
        &self,
        db: &DatabaseConnection,
        book_id: &str,
        covers_dir: Option<&std::path::Path>,
        stored_cover: &str,
        mode: &CoverSendMode<'_>,
    ) -> LocalCoverOutcome {
        match self
            .resize_and_upload_cover(db, book_id, covers_dir, stored_cover, mode)
            .await
        {
            Ok(CoverUpload::Sent(hub_url)) => {
                Self::clear_hub_cover_upload_failure(db, book_id).await;
                LocalCoverOutcome::OnHub(hub_url)
            }
            // Nothing was sent, so nothing needs clearing: the upload this hit
            // replays already cleared the flag, and a failure since would have
            // evicted the entry. Saves one DB write per cover on a loop that
            // runs 5s behind every book edit.
            Ok(CoverUpload::AlreadySent(hub_url)) => LocalCoverOutcome::OnHub(hub_url),
            // Nothing to upload and nothing to report. Flagging an absence
            // would pin a permanent "cover not synced" badge on every book a
            // paired device catalogued with a photo, on a device that never
            // held the file and so can never clear the flag by succeeding.
            // Clearing is what brings down the flags an earlier build raised
            // when it read this same absence as a failure.
            Ok(CoverUpload::Missing) => {
                tracing::debug!(
                    "cover bytes for book {book_id} are not on this device; \
                     nothing to upload until the cover lane delivers them"
                );
                Self::clear_hub_cover_upload_failure(db, book_id).await;
                if matches!(mode, CoverSendMode::Encrypted(_)) {
                    self.delete_hub_copy_of_missing_cover(db, book_id).await;
                }
                LocalCoverOutcome::NoAddress
            }
            Ok(CoverUpload::NoLongerPublic) => LocalCoverOutcome::NoAddress,
            Err(e) => {
                tracing::error!("cover upload failed for book {book_id}: {e}");
                // Drop any entry for this book, so the retry really re-uploads
                // instead of replaying a hit and skipping the flag clearing
                // above. Without it the badge raised on the next line would
                // never come down again this run.
                self.forget_uploaded_cover(book_id);
                Self::mark_hub_cover_upload_failure(db, book_id).await;
                if !e.local_file_read {
                    return LocalCoverOutcome::NoAddress;
                }
                // Same address as a successful upload returns, built the
                // way the answers to peers build it.
                match crate::models::Book::hub_cover_prefix(db).await {
                    Some(prefix) => LocalCoverOutcome::UploadFailed(format!("{prefix}/{book_id}")),
                    None => LocalCoverOutcome::NoAddress,
                }
            }
        }
    }

    /// Deletes the hub copy of a cover whose local file is missing, once
    /// per run (ADR-077 D4). Best effort: a deletion that fails is tried
    /// again at a later push, once [`MISSING_COVER_DELETION_PAUSE`] has
    /// passed, and is not a failure shown on the book.
    async fn delete_hub_copy_of_missing_cover(&self, db: &DatabaseConnection, book_id: &str) {
        let already = self
            .missing_covers_deleted
            .lock()
            .map(|deleted| deleted.contains(book_id))
            .unwrap_or(false);
        let paused = self
            .missing_cover_deletion_failed_at
            .lock()
            .map(|failed_at| {
                failed_at.is_some_and(|at| at.elapsed() < MISSING_COVER_DELETION_PAUSE)
            })
            .unwrap_or(false);
        if already || paused {
            return;
        }
        // Ordered with the other cover writes of this book, see `COVER_WRITES`.
        let _ordered = COVER_WRITES.lock().await;
        match self.delete_cover(db, book_id).await {
            Ok(()) => {
                if let Ok(mut deleted) = self.missing_covers_deleted.lock() {
                    deleted.insert(book_id.to_string());
                }
            }
            Err(e) => {
                // Worth a warning: the hub may still serve that copy in
                // clear next to an encrypted catalog.
                tracing::warn!("hub copy of the missing cover of book {book_id} not deleted: {e}");
                if let Ok(mut failed_at) = self.missing_cover_deletion_failed_at.lock() {
                    *failed_at = Some(std::time::Instant::now());
                }
            }
        }
    }

    /// Fetches the catalog of a public or approved library from the hub.
    ///
    /// Returns enriched entries if available, otherwise falls back to ISBN-only entries.
    /// An encrypted catalog (ADR-072) is opened with the reader's wrap of
    /// the owner's key, found in the following list, using
    /// `reader_x25519_secret`; without it the catalog is unavailable.
    pub async fn get_catalog(
        &self,
        db: &DatabaseConnection,
        node_id: &str,
        reader_x25519_secret: Option<&x25519_dalek::StaticSecret>,
    ) -> Result<Vec<CatalogEntry>, HubDirectoryError> {
        let hub_url = Self::hub_base_url_for_request()?;
        let cfg = Self::get_config(db).await?;

        let mut req = self
            .http_client
            .get(format!("{hub_url}/api/directory/{node_id}/catalog"));
        if let Some(ref c) = cfg {
            req = req.header("Authorization", format!("Bearer {}", c.write_token));
        }

        let response = req.send().await?;
        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        let catalog: HubCatalog = response
            .json()
            .await
            .map_err(|e| HubDirectoryError::Network(e.to_string()))?;

        if catalog.catalog_format.as_deref()
            == Some(crate::crypto::catalog_key::CATALOG_FORMAT_E2EE_V1)
        {
            let payload = catalog.catalog_payload.as_deref().ok_or_else(|| {
                HubDirectoryError::CatalogInvalid("encrypted catalog without payload".into())
            })?;
            let plaintext = self
                .open_encrypted_catalog(db, node_id, payload, reader_x25519_secret)
                .await?;
            return parse_catalog_entries(&plaintext)
                .map_err(|e| HubDirectoryError::CatalogInvalid(e.to_string()));
        }

        // Prefer enriched catalog_payload if present
        if let Some(ref cp) = catalog.catalog_payload {
            match parse_catalog_entries(cp) {
                Ok(entries) => return Ok(entries),
                Err(e) => {
                    tracing::warn!(
                        "enriched catalog payload for {node_id} unreadable ({e}); \
                         falling back to the ISBN-only payload"
                    );
                }
            }
        }

        // Fallback: legacy ISBN-only list
        let isbns: Vec<String> = serde_json::from_str(&catalog.isbn_payload)
            .map_err(|e| HubDirectoryError::Network(e.to_string()))?;

        Ok(isbns
            .into_iter()
            .map(|isbn| CatalogEntry {
                isbn,
                book_id: None,
                title: String::new(),
                author: None,
                cover_url: None,
                added_at: None,
            })
            .collect())
    }

    // -----------------------------------------------------------------------
    // Directory listing
    // -----------------------------------------------------------------------

    pub async fn list_directory(
        &self,
        limit: i64,
        offset: i64,
        country: Option<&str>,
        search: Option<&str>,
        city_id: Option<i64>,
    ) -> Result<Vec<HubProfile>, HubDirectoryError> {
        let hub_url = Self::hub_base_url_for_request()?;
        let mut url = format!("{hub_url}/api/directory?limit={limit}&offset={offset}");
        if let Some(c) = country {
            url.push_str(&format!("&country={c}"));
        }
        if let Some(id) = city_id {
            // ADR-035 Phase 2: hub validates city_id is a positive integer,
            // so we forward Some(0) as well even though the picker should
            // never produce it - the hub will reply 400 and the UI can
            // surface that as a generic error.
            url.push_str(&format!("&city_id={id}"));
        }
        if let Some(s) = search {
            url.push_str(&format!("&search={}", urlencoding::encode(s)));
        }

        let response = self.http_client.get(&url).send().await?;
        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        #[derive(Deserialize)]
        struct DirectoryPage {
            items: Vec<HubProfile>,
        }

        let page: DirectoryPage = response
            .json()
            .await
            .map_err(|e| HubDirectoryError::Network(e.to_string()))?;

        Ok(page.items)
    }

    pub async fn get_profile(
        &self,
        db: &DatabaseConnection,
        node_id: &str,
    ) -> Result<HubProfile, HubDirectoryError> {
        let hub_url = Self::hub_base_url_for_request()?;
        let mut req = self
            .http_client
            .get(format!("{hub_url}/api/directory/{node_id}"));
        // Attach Bearer token so non-listed profiles are accessible
        if let Some(cfg) = Self::get_config(db).await.ok().flatten() {
            req = req.header("Authorization", format!("Bearer {}", cfg.write_token));
        }
        let response = req.send().await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        response
            .json()
            .await
            .map_err(|e| HubDirectoryError::Network(e.to_string()))
    }

    // -----------------------------------------------------------------------
    // Follow lifecycle
    // -----------------------------------------------------------------------

    pub async fn follow(
        &self,
        db: &DatabaseConnection,
        node_id: &str,
        x25519_public_key: Option<&str>,
    ) -> Result<HubFollow, HubDirectoryError> {
        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        let mut body = serde_json::Map::new();
        if let Some(key) = x25519_public_key {
            body.insert(
                "x25519_public_key".to_string(),
                serde_json::Value::String(key.to_string()),
            );
        }

        let response = self
            .http_client
            .post(format!("{hub_url}/api/directory/follow/{node_id}"))
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .json(&body)
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        response
            .json()
            .await
            .map_err(|e| HubDirectoryError::Network(e.to_string()))
    }

    pub async fn pending_requests(
        &self,
        db: &DatabaseConnection,
    ) -> Result<Vec<HubFollow>, HubDirectoryError> {
        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        let response = self
            .http_client
            .get(format!("{hub_url}/api/directory/follows/pending"))
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        #[derive(Deserialize)]
        struct PendingPage {
            items: Vec<HubFollow>,
        }
        let page: PendingPage = response
            .json()
            .await
            .map_err(|e| HubDirectoryError::Network(e.to_string()))?;
        Ok(page.items)
    }

    /// resolution: "approve" | "reject" | "block"
    /// encrypted_contact: optional sealed blob to attach when approving
    /// encrypted_catalog_key: optional wrap of the catalog key for this
    /// follower, attached when approving (ADR-072 D3)
    pub async fn resolve_follow(
        &self,
        db: &DatabaseConnection,
        follow_id: i64,
        resolution: &str,
        encrypted_contact: Option<&str>,
        encrypted_catalog_key: Option<&str>,
    ) -> Result<HubFollow, HubDirectoryError> {
        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        let mut body = serde_json::json!({ "resolution": resolution });
        if let Some(blob) = encrypted_contact {
            body["encrypted_contact"] = serde_json::Value::String(blob.to_string());
        }
        if let Some(wrap) = encrypted_catalog_key {
            body["encrypted_catalog_key"] = serde_json::Value::String(wrap.to_string());
        }

        let response = self
            .http_client
            .patch(format!("{hub_url}/api/directory/follows/{follow_id}"))
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .json(&body)
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        response
            .json()
            .await
            .map_err(|e| HubDirectoryError::Network(e.to_string()))
    }

    pub async fn list_following(
        &self,
        db: &DatabaseConnection,
    ) -> Result<Vec<HubFollow>, HubDirectoryError> {
        self.fetch_follows(db, "following").await
    }

    pub async fn list_followers(
        &self,
        db: &DatabaseConnection,
    ) -> Result<Vec<HubFollow>, HubDirectoryError> {
        self.fetch_follows(db, "followers").await
    }

    pub async fn unfollow(
        &self,
        db: &DatabaseConnection,
        node_id: &str,
    ) -> Result<(), HubDirectoryError> {
        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        let response = self
            .http_client
            .delete(format!("{hub_url}/api/directory/follows/{node_id}"))
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }
        Ok(())
    }

    /// Revokes the hub follow this library holds toward a peer whose pairing
    /// just ended, whichever side ended it (ADR-053 follow-up).
    ///
    /// Only our own follow is in reach: the hub has no route to revoke a
    /// follower, so the counterpart revokes its own follow when it learns
    /// of the disconnect. The hub answers 204 whether the follow was active,
    /// still pending, or already gone, so the call is idempotent.
    ///
    /// Callers run it after the local `peers` row is gone and never block on
    /// it: a hub outage must not keep a pairing alive locally. There is no
    /// retry either: the reconciliation only follows peers still paired, so
    /// a failed revocation leaves an orphan follow on the hub.
    pub async fn revoke_follow_for_peer(
        &self,
        db: &DatabaseConnection,
        library_uuid: Option<&str>,
    ) -> FollowRevocation {
        let node_id = match library_uuid.map(str::trim) {
            Some(uuid) if !uuid.is_empty() => uuid,
            // The peer never carried a hub identity: nothing to revoke.
            _ => return FollowRevocation::Skipped,
        };
        match self.unfollow(db, node_id).await {
            Ok(()) => FollowRevocation::Revoked,
            // Not registered on the hub: no follow could exist.
            Err(HubDirectoryError::NotRegistered) => FollowRevocation::Skipped,
            Err(e) => FollowRevocation::Failed(e.to_string()),
        }
    }

    /// Batch-updates encrypted contact blobs for all active followers.
    /// Called when the library owner changes their contact info.
    pub async fn sync_follow_contacts(
        &self,
        db: &DatabaseConnection,
        contacts: &[(i64, String)], // (follow_id, encrypted_contact_base64)
    ) -> Result<i32, HubDirectoryError> {
        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        let payload: Vec<serde_json::Value> = contacts
            .iter()
            .map(|(id, blob)| {
                serde_json::json!({
                    "follow_id": id,
                    "encrypted_contact": blob,
                })
            })
            .collect();

        let response = self
            .http_client
            .post(format!("{hub_url}/api/directory/contacts/sync"))
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .json(&serde_json::json!({ "contacts": payload }))
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        #[derive(Deserialize)]
        struct SyncResult {
            updated: i32,
        }
        let result: SyncResult = response
            .json()
            .await
            .map_err(|e| HubDirectoryError::Network(e.to_string()))?;
        Ok(result.updated)
    }

    /// Completely removes the library profile from the hub directory.
    /// Deletes the profile, all follows (as follower and followed), and cached catalogs.
    pub async fn delete_profile(&self, db: &DatabaseConnection) -> Result<(), HubDirectoryError> {
        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        let response = self
            .http_client
            .delete(format!("{hub_url}/api/directory/profile"))
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Borrow requests (ADR-018)
    // -----------------------------------------------------------------------

    /// Creates a hub-mediated borrow request.
    ///
    /// ADR-076: refuses a duplicate of a pending request first (D4), then
    /// reads the lender's profile afresh and seals the book for both
    /// parties when the lender declares it can open it, else sends it in
    /// clear (D5). A profile that cannot be read sends nothing.
    /// `identity` is this device's X25519 secret: it seals and opens the
    /// requester's own copy.
    pub async fn create_borrow_request(
        &self,
        db: &DatabaseConnection,
        lender_node_id: &str,
        isbn: &str,
        book_title: &str,
        identity: Option<&x25519_dalek::StaticSecret>,
    ) -> Result<HubBorrowRequest, HubDirectoryError> {
        use crate::services::hub_borrow_seal as seal;

        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        let outgoing = self.outgoing_borrow_requests(db, identity).await?;
        if seal::has_pending_duplicate(&outgoing, lender_node_id, isbn, chrono::Utc::now()) {
            return Err(HubDirectoryError::BorrowDuplicate);
        }

        let lender = self.get_profile(db, lender_node_id).await?;
        let body = match seal::lender_sealing_key(&lender) {
            Some(lender_key) => {
                // Without its own key the device could neither seal its
                // copy nor read the answer: it sends nothing rather than
                // fall back on clear toward a lender that can open.
                let secret = identity.ok_or_else(|| {
                    HubDirectoryError::Config("identity not available".to_string())
                })?;
                let copies = seal::seal_borrow_request(
                    &cfg.node_id,
                    lender_node_id,
                    &lender_key,
                    secret,
                    isbn,
                    book_title,
                )
                .map_err(|e| HubDirectoryError::Config(e.to_string()))?;
                serde_json::json!({
                    "lender_node_id": lender_node_id,
                    "sealed_for_lender": copies.for_lender,
                    "sealed_for_requester": copies.for_requester,
                })
            }
            None => serde_json::json!({
                "lender_node_id": lender_node_id,
                "isbn": isbn,
                "book_title": book_title,
            }),
        };

        let response = self
            .http_client
            .post(format!("{hub_url}/api/directory/borrow"))
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .json(&body)
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(seal::borrow_create_error(status, msg));
        }

        let created: HubBorrowRequest = response
            .json()
            .await
            .map_err(|e| HubDirectoryError::Network(e.to_string()))?;
        Ok(seal::open_borrow_row(
            created,
            seal::BorrowRole::Requester,
            identity,
        ))
    }

    /// GET one of the two borrow lists, rows as the hub serves them.
    async fn fetch_borrow_list(
        &self,
        db: &DatabaseConnection,
        which: &str,
    ) -> Result<Vec<HubBorrowRequest>, HubDirectoryError> {
        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        let response = self
            .http_client
            .get(format!("{hub_url}/api/directory/borrow/{which}"))
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        #[derive(Deserialize)]
        struct BorrowPage {
            items: Vec<HubBorrowRequest>,
        }
        let page: BorrowPage = response
            .json()
            .await
            .map_err(|e| HubDirectoryError::Network(e.to_string()))?;
        Ok(page.items)
    }

    /// Incoming requests, each opened with the lender's key (ADR-076).
    async fn incoming_borrow_requests_opened(
        &self,
        db: &DatabaseConnection,
        identity: Option<&x25519_dalek::StaticSecret>,
    ) -> Result<Vec<HubBorrowRequest>, HubDirectoryError> {
        use crate::services::hub_borrow_seal as seal;
        Ok(self
            .fetch_borrow_list(db, "incoming")
            .await?
            .into_iter()
            .map(|r| seal::open_borrow_row(r, seal::BorrowRole::Lender, identity))
            .collect())
    }

    /// Fetches incoming (pending) borrow requests for the local library as
    /// lender, opened. Pending requests of one requester for one ISBN come
    /// out as one, the oldest (ADR-076 D4).
    pub async fn incoming_borrow_requests(
        &self,
        db: &DatabaseConnection,
        identity: Option<&x25519_dalek::StaticSecret>,
    ) -> Result<Vec<HubBorrowRequest>, HubDirectoryError> {
        use crate::services::hub_borrow_loans::local_book_title;

        let rows = self.incoming_borrow_requests_opened(db, identity).await?;
        let mut shown = crate::services::hub_borrow_seal::collapse_incoming_duplicates(rows);
        // ADR-078 D3: an acceptance of a sealed request lends a book of this
        // library, so the lender is shown which one.
        for row in shown.iter_mut().filter(|r| r.sealed && !r.unreadable) {
            row.local_book_title = local_book_title(db, &row.isbn).await;
        }
        Ok(shown)
    }

    /// Fetches outgoing borrow requests sent by the local library as
    /// requester, each opened with its own key (ADR-076).
    pub async fn outgoing_borrow_requests(
        &self,
        db: &DatabaseConnection,
        identity: Option<&x25519_dalek::StaticSecret>,
    ) -> Result<Vec<HubBorrowRequest>, HubDirectoryError> {
        use crate::services::hub_borrow_seal as seal;
        Ok(self
            .fetch_borrow_list(db, "outgoing")
            .await?
            .into_iter()
            .map(|r| seal::open_borrow_row(r, seal::BorrowRole::Requester, identity))
            .collect())
    }

    /// The outgoing requests for the app, recording on the way the loan of
    /// each accepted request that may be recorded (ADR-078 D4). The only
    /// read that records: [`Self::outgoing_borrow_requests`], which
    /// [`Self::create_borrow_request`] uses to look for a duplicate, creates
    /// nothing.
    pub async fn outgoing_borrow_requests_recording_loans(
        &self,
        db: &DatabaseConnection,
        identity: Option<&x25519_dalek::StaticSecret>,
    ) -> Result<Vec<HubBorrowRequest>, HubDirectoryError> {
        let mut rows = self.outgoing_borrow_requests(db, identity).await?;
        crate::services::hub_borrow_loans::record_accepted_loans(db, &mut rows).await;
        Ok(rows)
    }

    /// PATCH one borrow request.
    async fn resolve_one_borrow_request(
        &self,
        db: &DatabaseConnection,
        request_id: i64,
        resolution: &str,
    ) -> Result<HubBorrowRequest, HubDirectoryError> {
        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        let response = self
            .http_client
            .patch(format!("{hub_url}/api/directory/borrow/{request_id}"))
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .json(&serde_json::json!({ "resolution": resolution }))
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        response
            .json()
            .await
            .map_err(|e| HubDirectoryError::Network(e.to_string()))
    }

    /// Resolves a borrow request (accept or reject). Only the lender can resolve.
    ///
    /// ADR-076 D6: an unreadable request may be refused, not accepted.
    ///
    /// ADR-078 D3: accepting a sealed, readable request lends a copy. The
    /// loan is created first, then the acceptance is sent; if the hub does
    /// not take it, the loan is removed and the request stays pending. In
    /// the reverse order a local failure would leave the hub and the
    /// requester saying "lent" with nothing to retry, since the hub lists
    /// pending requests only. Without an available copy nothing is sent.
    /// A clear request changes its status only (D2), and the answer says so
    /// (`loan_not_recorded`).
    ///
    /// Duplicates, the other pending requests of the same requester for the
    /// same ISBN shown as this one (ADR-076 D4, ADR-078 D6): a refusal goes
    /// to all of them; an acceptance goes to the request shown, the oldest,
    /// and the others are refused, so one acceptance is one loan. One call
    /// each; one that fails stays pending and shows up again as a request
    /// of its own.
    pub async fn resolve_borrow_request(
        &self,
        db: &DatabaseConnection,
        request_id: i64,
        resolution: &str,
        identity: Option<&x25519_dalek::StaticSecret>,
        labels: &crate::services::hub_borrow_loans::BorrowLoanLabels,
    ) -> Result<HubBorrowRequest, HubDirectoryError> {
        use crate::services::hub_borrow_loans as loans;
        use crate::services::hub_borrow_seal as seal;

        // ADR-076 D6: an acceptance goes only to a request the core has
        // read and opened; when that cannot be checked, nothing is sent.
        // A refusal still goes to the request the lender chose.
        let accepting = resolution == "accept";
        let mut duplicates = Vec::new();
        let mut to_lend = None;
        match self.incoming_borrow_requests_opened(db, identity).await {
            Ok(rows) => match rows.iter().find(|r| r.id == request_id) {
                Some(target) => {
                    if target.unreadable && accepting {
                        return Err(HubDirectoryError::BorrowUnreadable);
                    }
                    duplicates = seal::duplicates_of(&rows, target);
                    if accepting && target.sealed {
                        to_lend = Some(target.clone());
                    }
                }
                None if accepting => return Err(HubDirectoryError::BorrowUnreadable),
                None => {}
            },
            Err(e) if accepting => return Err(e),
            Err(e) => tracing::warn!("Hub: borrow duplicates not looked up: {e}"),
        }

        let lent = match &to_lend {
            Some(request) => Some(loans::record_lender_loan(db, request, labels).await?),
            None => None,
        };
        let mut answer = match self
            .resolve_one_borrow_request(db, request_id, resolution)
            .await
        {
            Ok(resolved) => seal::open_borrow_row(resolved, seal::BorrowRole::Lender, identity),
            Err(e) => {
                let (Some(lent), Some(request)) = (&lent, &to_lend) else {
                    return Err(e);
                };
                // A refusal of the hub is certain: the loan is undone. Any
                // other error (a timeout, an answer that cannot be read) may
                // hide an acceptance the hub did apply, which the requester
                // will record: the loan is kept only when the hub no longer
                // lists the request as pending. When that cannot be read
                // either, the loan is undone, as for a call that never left.
                let applied = !matches!(e, HubDirectoryError::Hub(..))
                    && self.borrow_request_left_pending(db, request_id).await == Some(true);
                if !applied {
                    loans::undo_lender_loan(db, lent).await;
                    return Err(e);
                }
                tracing::warn!("Hub: answer to the acceptance of {request_id} lost, loan kept");
                let mut accepted = request.clone();
                accepted.status = "accepted".to_string();
                accepted
            }
        };
        // One accepted row is one loan: the duplicates of an acceptance are
        // refused.
        for duplicate in duplicates {
            if let Err(e) = self
                .resolve_one_borrow_request(db, duplicate, "reject")
                .await
            {
                tracing::warn!("Hub: duplicate borrow request {duplicate} left pending: {e}");
            }
        }
        answer.loan_not_recorded = accepting && lent.is_none();
        Ok(answer)
    }

    /// Whether the hub stopped listing an incoming request as pending:
    /// `Some(true)` once it is answered, `Some(false)` while it still waits,
    /// `None` when the hub could not be read.
    async fn borrow_request_left_pending(
        &self,
        db: &DatabaseConnection,
        request_id: i64,
    ) -> Option<bool> {
        let pending = self.fetch_borrow_list(db, "incoming").await.ok()?;
        Some(
            !pending
                .iter()
                .any(|r| r.id == request_id && r.status == "pending"),
        )
    }

    /// Cancels a borrow request. Only the requester can cancel.
    pub async fn cancel_borrow_request(
        &self,
        db: &DatabaseConnection,
        request_id: i64,
    ) -> Result<(), HubDirectoryError> {
        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        let response = self
            .http_client
            .delete(format!("{hub_url}/api/directory/borrow/{request_id}"))
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Private helpers
    // -----------------------------------------------------------------------

    async fn fetch_follows(
        &self,
        db: &DatabaseConnection,
        direction: &str,
    ) -> Result<Vec<HubFollow>, HubDirectoryError> {
        let cfg = Self::get_config(db)
            .await?
            .ok_or(HubDirectoryError::NotRegistered)?;
        let hub_url = Self::hub_base_url_for_request()?;

        let response = self
            .http_client
            .get(format!(
                "{hub_url}/api/directory/follows?direction={direction}"
            ))
            .header("Authorization", format!("Bearer {}", cfg.write_token))
            .send()
            .await?;

        let status = response.status().as_u16();
        if status >= 400 {
            let msg = response.text().await.unwrap_or_default();
            return Err(HubDirectoryError::Hub(status, msg));
        }

        #[derive(Deserialize)]
        struct FollowPage {
            items: Vec<HubFollow>,
        }
        let page: FollowPage = response
            .json()
            .await
            .map_err(|e| HubDirectoryError::Network(e.to_string()))?;
        Ok(page.items)
    }
}

impl Default for HubDirectoryService {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod visibility_tests {
    use super::Visibility;

    const PUBLIC: Visibility = Visibility {
        is_listed: true,
        requires_approval: false,
    };

    #[test]
    fn a_hub_answer_never_opens_a_closed_choice() {
        assert_eq!(
            Visibility::CLOSED.after_hub_answer(Some(true), false),
            Visibility::CLOSED
        );
    }

    #[test]
    fn a_hub_answer_closes_an_open_choice() {
        assert_eq!(
            PUBLIC.after_hub_answer(Some(false), true),
            Visibility::CLOSED
        );
        assert!(PUBLIC.after_hub_answer(Some(true), true).requires_approval);
        assert!(!PUBLIC.after_hub_answer(Some(false), false).is_listed);
    }

    #[test]
    fn a_hub_without_is_listed_leaves_the_owner_value() {
        assert!(PUBLIC.after_hub_answer(None, false).is_listed);
        assert!(!Visibility::CLOSED.after_hub_answer(None, false).is_listed);
    }

    #[test]
    fn the_sent_flags_win_over_the_previous_local_value() {
        let chosen = Visibility::chosen_by_owner(Some(true), Some(false), None);
        assert_eq!(chosen, PUBLIC);
        assert_eq!(
            Visibility::chosen_by_owner(None, None, None),
            Visibility::CLOSED
        );
    }
}

#[cfg(test)]
mod catalog_hash_tests {
    use super::*;

    fn entry(isbn: &str, title: &str, author: Option<&str>) -> CatalogEntry {
        CatalogEntry {
            isbn: isbn.to_string(),
            book_id: None,
            title: title.to_string(),
            author: author.map(str::to_string),
            cover_url: None,
            added_at: None,
        }
    }

    fn payloads(entries: &[CatalogEntry]) -> (String, String) {
        let isbns: Vec<&str> = entries.iter().map(|e| e.isbn.as_str()).collect();
        (
            serde_json::to_string(&isbns).unwrap(),
            serde_json::to_string(entries).unwrap(),
        )
    }

    #[test]
    fn hash_is_64_char_lowercase_hex() {
        let (i, c) = payloads(&[entry("978A", "t", None)]);
        let h = compute_catalog_hash(&i, &c, 1);
        assert_eq!(h.len(), 64);
        assert!(
            h.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert!(!h.contains('"'));
    }

    #[test]
    fn hash_is_deterministic_for_identical_inputs() {
        let e = vec![entry("9781", "Title", Some("Auth"))];
        let (i, c) = payloads(&e);
        assert_eq!(
            compute_catalog_hash(&i, &c, 42),
            compute_catalog_hash(&i, &c, 42),
        );
    }

    #[test]
    fn hash_differs_when_book_count_changes() {
        let (i, c) = payloads(&[entry("9781", "Title", None)]);
        assert_ne!(
            compute_catalog_hash(&i, &c, 1),
            compute_catalog_hash(&i, &c, 2),
        );
    }

    #[test]
    fn hash_differs_when_catalog_payload_changes() {
        let (i1, c1) = payloads(&[entry("9781", "Old", None)]);
        let (i2, c2) = payloads(&[entry("9781", "New", None)]);
        // ISBN list unchanged, but enriched payload differs.
        assert_eq!(i1, i2);
        assert_ne!(c1, c2);
        assert_ne!(
            compute_catalog_hash(&i1, &c1, 1),
            compute_catalog_hash(&i2, &c2, 1),
        );
    }

    #[test]
    fn hash_differs_when_isbn_payload_changes() {
        let (i1, c1) = payloads(&[entry("9781", "T", None)]);
        let (i2, c2) = payloads(&[entry("9782", "T", None)]);
        assert_ne!(
            compute_catalog_hash(&i1, &c1, 1),
            compute_catalog_hash(&i2, &c2, 1),
        );
    }

    #[test]
    fn hash_is_unambiguous_against_field_boundary_collision() {
        // Without length-prefixing, moving bytes across the isbn/catalog
        // boundary could collide. Length-prefixing prevents that.
        let h1 = compute_catalog_hash("[\"A\"]", "[{\"isbn\":\"B\"}]", 1);
        let h2 = compute_catalog_hash("[\"A\"][{\"isbn\":\"B\"}]", "", 1);
        assert_ne!(h1, h2);
    }

    #[test]
    fn outcome_pushed_differs_from_skipped() {
        assert_ne!(PushCatalogOutcome::Pushed, PushCatalogOutcome::SkippedLocal);
        assert_ne!(
            PushCatalogOutcome::SkippedLocal,
            PushCatalogOutcome::SkippedRemote,
        );
    }

    #[test]
    fn local_skip_allowed_only_after_recent_network_push() {
        let now = chrono::Utc::now();
        let fresh = (now - chrono::Duration::hours(1)).to_rfc3339();
        assert!(hub_catalog_recently_pushed(Some(&fresh), now));

        // Older than the window: the hub's cached-catalog TTL needs a
        // refresh, so the fast path must yield to a real push.
        let stale = (now
            - chrono::Duration::days(CATALOG_LOCAL_SKIP_MAX_AGE_DAYS)
            - chrono::Duration::seconds(1))
        .to_rfc3339();
        assert!(!hub_catalog_recently_pushed(Some(&stale), now));
    }

    #[test]
    fn local_skip_denied_without_push_baseline() {
        let now = chrono::Utc::now();
        // Legacy configs (column added by migration 086) and post-recovery
        // resets have no timestamp: both must re-push once to establish it.
        assert!(!hub_catalog_recently_pushed(None, now));
        assert!(!hub_catalog_recently_pushed(Some("not-a-timestamp"), now));
    }
}

#[cfg(test)]
mod catalog_push_state_tests {
    //! Locks the persistence contract of `record_catalog_push_state`:
    //! a confirmed push stores hash + RFC3339 timestamp, a reset clears both.

    use sea_orm::{ConnectionTrait, Database, DatabaseConnection};

    use super::*;

    /// In-memory DB with the `hub_directory_config` schema as produced by
    /// the base CREATE TABLE plus migrations 055 (allow_borrowing),
    /// 064 (recovery_code), 068 (last_catalog_hash) and
    /// 086 (last_catalog_pushed_at) and 103 (catalog_version), seeded with the singleton row.
    pub(super) async fn db_with_config() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared(
            "CREATE TABLE hub_directory_config (
                id                     INTEGER PRIMARY KEY DEFAULT 1,
                node_id                TEXT NOT NULL,
                write_token            TEXT NOT NULL,
                is_listed              INTEGER NOT NULL DEFAULT 0,
                requires_approval      INTEGER NOT NULL DEFAULT 1,
                accept_from            TEXT NOT NULL DEFAULT 'everyone',
                allow_borrowing        INTEGER NOT NULL DEFAULT 1,
                recovery_code          TEXT,
                last_catalog_hash      TEXT,
                last_catalog_pushed_at TEXT,
                catalog_version        INTEGER NOT NULL DEFAULT 0,
                created_at             TEXT NOT NULL,
                updated_at             TEXT NOT NULL
            )",
        )
        .await
        .unwrap();
        db.execute_unprepared(
            "INSERT INTO hub_directory_config (id, node_id, write_token, created_at, updated_at)
             VALUES (1, 'test-node', 'test-token', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .await
        .unwrap();
        db
    }

    #[tokio::test]
    async fn confirmed_push_records_hash_and_rfc3339_timestamp() {
        let db = db_with_config().await;

        HubDirectoryService::record_catalog_push_state(&db, Some("abc123"))
            .await
            .unwrap();

        let cfg = HubDirectoryService::get_config(&db).await.unwrap().unwrap();
        assert_eq!(cfg.last_catalog_hash.as_deref(), Some("abc123"));
        let pushed_at = cfg.last_catalog_pushed_at.expect("timestamp recorded");
        assert!(chrono::DateTime::parse_from_rfc3339(&pushed_at).is_ok());
        // A just-recorded push must satisfy the fast-path freshness check.
        assert!(hub_catalog_recently_pushed(
            Some(&pushed_at),
            chrono::Utc::now(),
        ));
    }

    #[tokio::test]
    async fn reset_clears_hash_and_timestamp() {
        let db = db_with_config().await;
        HubDirectoryService::record_catalog_push_state(&db, Some("abc123"))
            .await
            .unwrap();

        HubDirectoryService::record_catalog_push_state(&db, None)
            .await
            .unwrap();

        let cfg = HubDirectoryService::get_config(&db).await.unwrap().unwrap();
        assert_eq!(cfg.last_catalog_hash, None);
        assert_eq!(cfg.last_catalog_pushed_at, None);
    }
}

#[cfg(test)]
mod purge_local_config_tests {
    //! The registration and the catalog key leave together (ADR-072): a key
    //! that outlived its `catalog_version` would have readers refuse the
    //! restarted history as a rollback.

    use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

    use super::*;
    use crate::services::hub_catalog_key_store::CatalogKeyStore;

    const UUID: &str = "11111111-2222-3333-4444-555555555555";

    async fn db_with_config_and_keys() -> DatabaseConnection {
        let db = super::catalog_push_state_tests::db_with_config().await;
        db.execute_unprepared(
            "CREATE TABLE crypto_keys (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id INTEGER NOT NULL,
                key_type TEXT NOT NULL,
                public_key BLOB NOT NULL,
                encrypted_secret BLOB NOT NULL,
                salt BLOB NOT NULL,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                revoked_at TEXT
            )",
        )
        .await
        .unwrap();
        db
    }

    #[tokio::test]
    async fn forgetting_the_registration_also_forgets_the_covers_already_uploaded() {
        let db = db_with_config_and_keys().await;
        let store = CatalogKeyStore::new();
        let service = HubDirectoryService::new();
        service.remember_uploaded_cover(
            "book-1",
            std::time::SystemTime::now(),
            10,
            CoverSentAs::Clear,
            "https://hub.example.org/api/directory/node/covers/book-1",
        );

        service
            .forget_registration(&db, &store)
            .await
            .expect("forget");

        assert!(
            service.uploaded_covers.lock().unwrap().is_empty(),
            "a later registration must upload the covers again"
        );
        assert!(
            HubDirectoryService::get_config(&db)
                .await
                .unwrap()
                .is_none(),
            "the registration row goes with them"
        );
    }

    async fn live_catalog_keys(db: &DatabaseConnection) -> i64 {
        db.query_one(Statement::from_string(
            db.get_database_backend(),
            "SELECT COUNT(*) AS n FROM crypto_keys WHERE key_type = 'catalog' AND revoked_at IS NULL"
                .to_owned(),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "n")
        .unwrap()
    }

    #[tokio::test]
    async fn purge_drops_the_row_and_retires_the_catalog_key() {
        let db = db_with_config_and_keys().await;
        let store = CatalogKeyStore::new();
        let before = store.load_or_create(&db, UUID).await.unwrap();
        HubDirectoryService::record_catalog_version(&db, 7)
            .await
            .unwrap();

        HubDirectoryService::purge_local_config(&db, &store)
            .await
            .unwrap();

        assert!(
            HubDirectoryService::get_config(&db)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(live_catalog_keys(&db).await, 0);
        // The cache is gone too: the next key is a new one.
        let after = store.load_or_create(&db, UUID).await.unwrap();
        assert_ne!(before.key_id_hex(), after.key_id_hex());
    }

    #[tokio::test]
    async fn purge_without_a_key_only_drops_the_row() {
        let db = db_with_config_and_keys().await;
        let store = CatalogKeyStore::new();

        HubDirectoryService::purge_local_config(&db, &store)
            .await
            .unwrap();

        assert!(
            HubDirectoryService::get_config(&db)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(live_catalog_keys(&db).await, 0);
        assert!(store.load(&db, UUID).await.unwrap().is_none());
    }
}

#[cfg(test)]
mod register_body_tests {
    //! Locks the hub upsert body contract for ADR-035 §8: clearing the city
    //! must propagate to the hub. Other Option fields keep the historical
    //! "Some = set, None = leave alone" semantics.

    use super::*;

    fn base_params() -> RegisterParams {
        RegisterParams {
            node_id: "node123".to_string(),
            display_name: "Test".to_string(),
            is_listed: Some(true),
            requires_approval: Some(false),
            accept_from: "anyone".to_string(),
            allow_borrowing: Some(true),
            ..Default::default()
        }
    }

    #[test]
    fn body_carries_the_visibility_flags_when_set() {
        let body = HubDirectoryService::build_register_body(&base_params(), 0);
        assert_eq!(body["is_listed"], serde_json::json!(true));
        assert_eq!(body["requires_approval"], serde_json::json!(false));
        assert_eq!(body["allow_borrowing"], serde_json::json!(true));
    }

    #[test]
    fn body_omits_the_visibility_flags_when_none() {
        // A registration made for another reason (relay, rename, silent
        // registration after a purge) must leave the hub's stored settings
        // alone: the hub reads these keys with isset.
        let params = RegisterParams {
            is_listed: None,
            requires_approval: None,
            allow_borrowing: None,
            ..base_params()
        };
        let body = HubDirectoryService::build_register_body(&params, 0);
        assert!(body.get("is_listed").is_none());
        assert!(body.get("requires_approval").is_none());
        assert!(body.get("allow_borrowing").is_none());
        assert_eq!(body["accept_from"], serde_json::json!("anyone"));
    }

    #[test]
    fn every_body_with_the_key_declares_the_sealed_borrow_capability() {
        // ADR-076 D5: the hub resets `sealed_borrow` on any body without it,
        // so it must ride on every registration that carries the identity's
        // key, and only on those: the capability never stands without its
        // key, nor with a key whose identity is not loaded.
        let key = "ab".repeat(32);
        for params in [
            base_params(),
            RegisterParams {
                is_listed: None,
                requires_approval: None,
                allow_borrowing: None,
                relay_url: Some("https://relay.example".to_string()),
                ..base_params()
            },
        ] {
            let with_key = RegisterParams {
                x25519_public_key: Some(key.clone()),
                declare_sealed_borrow: true,
                ..params.clone()
            };
            let body = HubDirectoryService::build_register_body(&with_key, 0);
            assert_eq!(body["sealed_borrow"], serde_json::json!(true));
            assert_eq!(body["x25519_public_key"], serde_json::json!(key));

            // The key alone, read from the database while the identity is
            // not loaded, declares nothing.
            let key_only = RegisterParams {
                declare_sealed_borrow: false,
                ..with_key.clone()
            };
            let body = HubDirectoryService::build_register_body(&key_only, 0);
            assert!(body.get("sealed_borrow").is_none());
            assert_eq!(body["x25519_public_key"], serde_json::json!(key));

            let without_key = RegisterParams {
                x25519_public_key: None,
                declare_sealed_borrow: true,
                ..params
            };
            let body = HubDirectoryService::build_register_body(&without_key, 0);
            assert!(body.get("sealed_borrow").is_none());
            assert!(body.get("x25519_public_key").is_none());
        }
    }

    #[test]
    fn body_includes_city_id_when_some() {
        let params = RegisterParams {
            location_city_id: Some(2_988_507),
            ..base_params()
        };
        let body = HubDirectoryService::build_register_body(&params, 0);
        assert_eq!(body["location_city_id"], serde_json::json!(2_988_507));
    }

    #[test]
    fn body_sends_null_city_id_when_none() {
        // ADR-035 §8: None must serialize as JSON null so the hub clears
        // the stored value (its upsert uses array_key_exists to detect
        // the field). Omitting the key would silently leave the previous
        // value in place after the user toggles off "Partager ma ville".
        let params = RegisterParams {
            location_city_id: None,
            ..base_params()
        };
        let body = HubDirectoryService::build_register_body(&params, 0);
        assert!(body.get("location_city_id").is_some());
        assert_eq!(body["location_city_id"], serde_json::Value::Null);
    }

    #[test]
    fn body_omits_country_when_none() {
        // Counter-test: the city carve-out must NOT spread to other
        // optional fields. location_country still follows the legacy
        // "absent key = preserve" contract; only city_id is special.
        let params = RegisterParams {
            location_country: None,
            ..base_params()
        };
        let body = HubDirectoryService::build_register_body(&params, 0);
        assert!(body.get("location_country").is_none());
    }
}

#[cfg(test)]
mod catalog_parse_tests {
    use super::parse_catalog_entries;

    #[test]
    fn numeric_book_id_from_pre_uuid_builds_decodes() {
        let payload = r#"[
            {"isbn":"9782020086929","book_id":42,"title":"La Peste","author":"Camus"},
            {"isbn":"2221001885","book_id":"0197f2a4","title":"Dolto","author":null}
        ]"#;
        let entries = parse_catalog_entries(payload).expect("array parses");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].book_id.as_deref(), Some("42"));
        assert_eq!(entries[0].title, "La Peste");
        assert_eq!(entries[1].book_id.as_deref(), Some("0197f2a4"));
    }

    #[test]
    fn malformed_entry_degrades_alone_not_the_whole_catalog() {
        // First entry has a null title (undecodable), second is healthy. The
        // old all-or-nothing decode blanked BOTH; now only the broken one
        // degrades to ISBN-only.
        let payload = r#"[
            {"isbn":"2221001885","title":null},
            {"isbn":"9782020086929","title":"La Peste","author":"Camus"}
        ]"#;
        let entries = parse_catalog_entries(payload).expect("array parses");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].isbn, "2221001885");
        assert_eq!(entries[0].title, "");
        assert_eq!(entries[1].title, "La Peste");
    }

    #[test]
    fn numeric_isbn_is_recovered_on_degraded_entries() {
        let payload = r#"[{"isbn":2221001885,"title":"X"}]"#;
        let entries = parse_catalog_entries(payload).expect("array parses");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].isbn, "2221001885");
        assert_eq!(entries[0].title, "");
    }

    #[test]
    fn entry_without_recoverable_isbn_is_dropped() {
        let payload =
            r#"[{"title":null},{"isbn":"9782020086929","title":"La Peste","author":null}]"#;
        let entries = parse_catalog_entries(payload).expect("array parses");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "La Peste");
    }

    #[test]
    fn non_array_payload_errors() {
        assert!(parse_catalog_entries("{\"oops\":1}").is_err());
        assert!(parse_catalog_entries("not json").is_err());
    }

    #[test]
    fn book_uuid_wire_name_is_read_and_written() {
        // Current builds write `book_uuid` (old readers ignore the unknown
        // key instead of failing on a string `book_id`) and read both names.
        let payload = r#"[{
            "isbn":"9782020086929",
            "book_uuid":"0197f2a4-1111-7222-8333-444455556666",
            "title":"La Peste","author":null
        }]"#;
        let entries = parse_catalog_entries(payload).expect("array parses");
        assert_eq!(
            entries[0].book_id.as_deref(),
            Some("0197f2a4-1111-7222-8333-444455556666")
        );

        let json = serde_json::to_string(&entries[0]).expect("serializes");
        assert!(json.contains("\"book_uuid\""), "writes book_uuid: {json}");
        assert!(
            !json.contains("\"book_id\""),
            "never writes book_id: {json}"
        );
    }
}

#[cfg(test)]
mod follow_revocation_tests {
    //! ADR-053 follow-up: ending a pairing revokes the hub follow this
    //! library holds toward the peer. The decision (skip, revoke, fail) is
    //! locked here against a mock hub; callers run it fire-and-forget.

    use serial_test::serial;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use sea_orm::{ConnectionTrait, Database};

    use super::catalog_push_state_tests::db_with_config;
    use super::*;

    fn point_hub_at(server: &MockServer) {
        // SAFETY: tests touching HUB_URL are serialised with #[serial].
        unsafe { std::env::set_var("HUB_URL", server.uri()) };
    }

    #[tokio::test]
    #[serial]
    async fn skips_without_a_hub_identity_and_never_calls_the_hub() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let db = db_with_config().await;
        let svc = HubDirectoryService::new();

        assert_eq!(
            svc.revoke_follow_for_peer(&db, None).await,
            FollowRevocation::Skipped
        );
        assert_eq!(
            svc.revoke_follow_for_peer(&db, Some("  ")).await,
            FollowRevocation::Skipped
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn revokes_through_the_authenticated_unfollow_route() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        Mock::given(method("DELETE"))
            .and(path("/api/directory/follows/peer-uuid-1"))
            .and(header("Authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let db = db_with_config().await;
        let svc = HubDirectoryService::new();

        assert_eq!(
            svc.revoke_follow_for_peer(&db, Some("peer-uuid-1")).await,
            FollowRevocation::Revoked
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_cover_deleted_from_the_hub_is_not_replayed_from_the_upload_cache() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        Mock::given(method("DELETE"))
            .and(path("/api/directory/test-node/covers/book-gone"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let db = db_with_config().await;
        // The sync's instance remembers the upload; the deletion comes from
        // another one, as it does when a book is made private.
        let sync = HubDirectoryService::new();
        let when = std::time::SystemTime::now();
        let url = format!("{}/api/directory/test-node/covers/book-gone", server.uri());
        sync.remember_uploaded_cover("book-gone", when, 10, CoverSentAs::Clear, &url);
        assert_eq!(
            sync.cached_cover_url("book-gone", when, 10, &CoverSentAs::Clear),
            Some(url)
        );

        HubDirectoryService::new()
            .delete_cover(&db, "book-gone")
            .await
            .unwrap();

        assert_eq!(
            sync.cached_cover_url("book-gone", when, 10, &CoverSentAs::Clear),
            None,
            "the next sync must upload the cover again"
        );
    }

    /// A registered library holding one public book, behind a hub that
    /// accepts uploads.
    async fn public_book_behind(server: &MockServer) -> (DatabaseConnection, String) {
        point_hub_at(server);
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(server)
            .await;
        let db = crate::db::init_db("sqlite::memory:").await.unwrap();
        db.execute_unprepared(
            "INSERT INTO hub_directory_config (id, node_id, write_token, created_at, updated_at)
             VALUES (1, 'test-node', 'test-token', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .await
        .unwrap();
        let id = crate::services::book_service::create_book(
            &db,
            crate::models::Book {
                title: "Shown".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .id
        .unwrap();
        (db, id)
    }

    fn spawn_upload(
        db: &DatabaseConnection,
        id: &str,
    ) -> tokio::task::JoinHandle<Result<Option<String>, HubDirectoryError>> {
        let db = db.clone();
        let id = id.to_owned();
        tokio::spawn(async move {
            HubDirectoryService::new()
                .upload_cover(&db, &id, vec![0xFF, 0xD8])
                .await
        })
    }

    async fn nothing_sent_for_a_while(server: &MockServer) -> bool {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        server.received_requests().await.unwrap().is_empty()
    }

    #[tokio::test]
    #[serial]
    async fn an_upload_waits_while_a_withdrawal_of_its_book_is_pending() {
        let server = MockServer::start().await;
        let (db, id) = public_book_behind(&server).await;

        // A withdrawal listed but whose task has not taken the lock yet.
        let pending = PendingWithdrawal::begin(&id);
        let upload = spawn_upload(&db, &id);
        assert!(
            nothing_sent_for_a_while(&server).await,
            "the upload went out ahead of the pending deletion"
        );

        drop(pending);
        assert!(upload.await.unwrap().unwrap().is_some());
    }

    #[tokio::test]
    #[serial]
    async fn an_upload_waits_for_every_overlapping_withdrawal_of_its_book() {
        let server = MockServer::start().await;
        let (db, id) = public_book_behind(&server).await;

        let first = PendingWithdrawal::begin(&id);
        let second = PendingWithdrawal::begin(&id);
        let upload = spawn_upload(&db, &id);
        drop(first);
        assert!(
            nothing_sent_for_a_while(&server).await,
            "the end of one withdrawal released the wait on the other"
        );

        drop(second);
        assert!(upload.await.unwrap().unwrap().is_some());
    }

    #[tokio::test]
    #[serial]
    async fn a_withdrawal_whose_task_panics_does_not_hold_uploads() {
        let server = MockServer::start().await;
        let (db, id) = public_book_behind(&server).await;

        let pending = PendingWithdrawal::begin(&id);
        let task = tokio::spawn(async move {
            let _pending = pending;
            panic!("withdrawal task died");
        });
        assert!(task.await.is_err());

        let upload =
            tokio::time::timeout(std::time::Duration::from_secs(2), spawn_upload(&db, &id))
                .await
                .expect("the upload is still waiting on a dead withdrawal");
        assert!(upload.unwrap().unwrap().is_some());
    }

    #[tokio::test]
    #[serial]
    async fn a_withdrawal_notes_the_deletion_again_once_it_is_done() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .respond_with(
                ResponseTemplate::new(204).set_delay(std::time::Duration::from_millis(300)),
            )
            .mount(&server)
            .await;
        let (db, id) = public_book_behind(&server).await;

        HubDirectoryService::withdraw_cover_in_background(&db, &id);
        // An upload that runs while the DELETE is on the wire takes every
        // note written so far...
        while server.received_requests().await.unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(take_hub_cover_deleted(&id));
        while withdrawal_pending(&id) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // ...and the deletion may land after it, so the next push must upload
        // the cover again rather than replay its URL.
        assert!(take_hub_cover_deleted(&id));
    }

    #[tokio::test]
    #[serial]
    async fn reports_a_hub_failure_without_panicking() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let db = db_with_config().await;
        let svc = HubDirectoryService::new();

        assert!(matches!(
            svc.revoke_follow_for_peer(&db, Some("peer-uuid-1")).await,
            FollowRevocation::Failed(_)
        ));
    }

    #[tokio::test]
    #[serial]
    async fn skips_when_this_library_is_not_registered() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared(
            "CREATE TABLE hub_directory_config (
                id INTEGER PRIMARY KEY DEFAULT 1, node_id TEXT NOT NULL,
                write_token TEXT NOT NULL, is_listed INTEGER NOT NULL DEFAULT 0,
                requires_approval INTEGER NOT NULL DEFAULT 1,
                accept_from TEXT NOT NULL DEFAULT 'everyone',
                allow_borrowing INTEGER NOT NULL DEFAULT 1, recovery_code TEXT,
                last_catalog_hash TEXT, last_catalog_pushed_at TEXT,
                catalog_version INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
        )
        .await
        .unwrap();
        let svc = HubDirectoryService::new();

        assert_eq!(
            svc.revoke_follow_for_peer(&db, Some("peer-uuid-1")).await,
            FollowRevocation::Skipped
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}

#[cfg(test)]
mod error_format_tests {
    use super::HubDirectoryError;

    /// The app tells a refused write token from any other failure by this
    /// text, which reaches it as a plain string through the FFI: it then
    /// registers again. Changing the wording silently turns that off.
    #[test]
    fn a_refused_token_reads_hub_error_401() {
        let message = HubDirectoryError::Hub(401, "Unauthorized".to_string()).to_string();
        assert!(message.starts_with("Hub error 401:"), "{message}");
    }
}
