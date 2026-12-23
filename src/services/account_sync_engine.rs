//! Account sync engine — the local sync pipeline.
//!
//! Orchestrates one sync cycle: pull other devices' encrypted lanes, decrypt and
//! merge them locally, then encrypt and push our own changed entities. The pipeline
//! is engine-agnostic: it depends on three seams so it can be exercised end-to-end
//! without a database, a network, or the cr-sqlite native extension.
//!
//! - [`MergeEngine`] — produces/applies opaque per-entity changesets and exposes the
//!   local merge clock. The production impl wraps cr-sqlite (`crsql_as_crr`,
//!   `crsql_changes`, `db_version`); the tests use an in-memory LWW engine.
//! - [`LaneTransport`] — push/pull lanes against the hub. The production impl wraps
//!   [`AccountSyncClient`]; the tests use an in-memory stateful hub.
//! - [`SyncStateStore`] — persists the pull cursor (hub `change_seq`) and the push
//!   watermark (local `db_version`), plus one [`PeerCursor`] per other device of
//!   the account for the exchange over the local network. The production impl is
//!   SQLite (migrations 080 and 109); the tests use an in-memory store.
//!
//! The entity type/uuid and the merge clock live INSIDE the encrypted blob (the hub's
//! `opaque_id` is a non-invertible HMAC), so the receiver learns what to apply only
//! after decrypting — consistent with ADR-042 §6.

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::crypto::account_keys::AccountKeyBundle;
use crate::crypto::device_registry::{DeviceEntry, DeviceRegistry, SEALED_PREFIX};
use crate::services::account_sync_client::{
    AccountSyncClient, LanePull, LanePush, PullResponse, PushResponse, RegistryResponse,
    decode_blob_standard, encode_b64url, encode_blob_standard,
};

/// Hub pull page size (the hub caps at 200).
const PULL_PAGE_LIMIT: u32 = 200;

/// Hub per-push lane cap (`AccountSyncController::MAX_LANES_PER_PUSH`).
const MAX_LANES_PER_PUSH: usize = 500;

/// How many cycles a row lane that failed to merge is retried before this device
/// gives up on it (ADR-058). A transient cause (a full disk, a locked database, a
/// cr-sqlite connection released out from under the merge) clears within a few
/// cycles, and one that survives ten is not transient. Giving up restores exactly
/// the ADR-056 behaviour: the anti-rollback floor stays unraised, so the entity is
/// still repaired by the sender's next push, whenever that comes.
const MAX_PENDING_LANE_ATTEMPTS: i64 = 10;

/// Hard ceiling on the per-account retry queue (ADR-058). The queue holds one row
/// per lane, carrying that entity's changeset, so it is bounded by design; this cap
/// bounds it against a receiver that refuses everything (a wedged connection during
/// a bootstrap pull can produce thousands of failures in one cycle). Past the cap a
/// failing lane is logged and NOT queued, which is the pre-ADR-058 behaviour rather
/// than a loss: the floor stays unraised either way.
const MAX_PENDING_LANES: usize = 500;

/// Lane entity type carrying a custom cover's image bytes (ADR-046). cr-sqlite
/// replicates rows, not files, so a hand-photographed cover's bytes ride their
/// own lane alongside the `"book"` row lane: same opaque-id derivation, same
/// sealing, same anti-replay floor, but the payload is the JPEG and the receiver
/// writes a file instead of merging a changeset.
pub const COVER_ENTITY_TYPE: &str = "cover";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum SyncError {
    Transport(String),
    Crypto(String),
    Merge(String),
    State(String),
    Encoding(String),
    /// Device-registry verification/adoption failed (bad signature, wrong account, or a
    /// rollback / replay attempt).
    Registry(String),
    /// The peer answered "busy" or "rate limited" to every try of an exchange on the local
    /// network (it holds its session for an exchange of its own). Nothing is wrong: the
    /// person tries again, and the screen says so.
    PeerBusy,
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "Transport error: {e}"),
            Self::Crypto(e) => write!(f, "Crypto error: {e}"),
            Self::Merge(e) => write!(f, "Merge error: {e}"),
            Self::State(e) => write!(f, "Sync state error: {e}"),
            Self::Encoding(e) => write!(f, "Encoding error: {e}"),
            Self::Registry(e) => write!(f, "Device registry error: {e}"),
            Self::PeerBusy => write!(f, "The peer stayed busy: try again later"),
        }
    }
}

impl std::error::Error for SyncError {}

// ---------------------------------------------------------------------------
// Domain types
// ---------------------------------------------------------------------------

/// Identifies one synced entity (the lane the hub keys by its opaque id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityRef {
    pub entity_type: String,
    pub entity_uuid: String,
}

/// A local change to push: the engine's current changeset for one entity.
#[derive(Debug, Clone)]
pub struct OutboundChange {
    pub entity: EntityRef,
    pub deleted: bool,
    /// Opaque changeset bytes (cr-sqlite `crsql_changes` rows for this entity).
    pub changeset: Vec<u8>,
    /// This change's merge clock (cr-sqlite `db_version`), monotonic per sending
    /// device. Sealed into the lane blob so the receiver can reject a stale replay
    /// (ADR-042 §14 / ADR-044 §7 rollback detection).
    pub hlc: i64,
}

/// A remote change pulled from another device's lane, decrypted, to apply locally.
#[derive(Debug, Clone)]
pub struct InboundChange {
    pub entity: EntityRef,
    pub deleted: bool,
    pub changeset: Vec<u8>,
}

/// Context for a sync cycle. `account_id`/`device_id` are bound into the blob AAD.
#[derive(Debug, Clone)]
pub struct SyncContext {
    /// Opaque hub account id (also bound into the blob AAD).
    pub account_id: String,
    /// This device's lane key (base64url), also used to exclude our own lanes on pull.
    pub device_id: String,
    /// Verified signed device registry for H3 enforcement: pulled lanes whose
    /// `device_id` is absent are ignored (ADR-043 H3). `None` accepts all lanes
    /// (e.g. before the registry has been fetched); clients SHOULD set it once known.
    pub authorized_devices: Option<DeviceRegistry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncStats {
    pub applied: usize,
    pub pushed: usize,
    /// Row lanes this device is still behind on when the cycle ends: those pulled
    /// this cycle and refused by the engine, plus those a previous cycle queued
    /// whose retry failed again (ADR-056 isolation, ADR-058 retry). Each is logged
    /// and skipped without raising the anti-rollback floor, so the rest of the
    /// cycle still converged and the entity stays repairable. Reported to the
    /// caller so a mixed-version fleet is visible instead of silent. Cover lanes
    /// are not counted here: their bytes are re-offered by the cover source every
    /// cycle, so a failed cover write retries on its own.
    pub failed: usize,
    /// `(book_uuid, file_mtime)` of every custom cover whose bytes pushed
    /// successfully this cycle (ADR-046). The caller records these in the local
    /// cover dedup state AFTER the cycle succeeds, so an unchanged cover is not
    /// re-encoded and re-uploaded on the next (e.g. periodic) sync. Empty for
    /// row-only entrypoints. Kept out of the `CoverSource` trait so the
    /// flutter_rust_bridge parser never has to materialize its impls.
    pub pushed_covers: Vec<(String, i64)>,
}

/// A row lane pulled, authenticated and decrypted, that the engine refused to
/// merge, kept locally so later cycles can retry it (ADR-058).
///
/// The pull cursor advances over a skipped lane and the sender's push watermark
/// advances too, so without this nothing ever re-delivers that entity: a transient
/// refusal would be as permanent as a definitive one. The queue is this device's
/// own copy of the lane's LAST self-contained blob (ADR-056), which is exactly
/// what the hub itself retains, so replaying it applies the same snapshot the
/// sender published rather than a diff against a state nobody kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLane {
    /// The hub's non-invertible lane id, as pulled. Half of the lane identity.
    pub opaque_id: String,
    /// The device that published this blob. The other half of the lane identity,
    /// and the AAD binding under which it was opened.
    pub device_id: String,
    pub entity: EntityRef,
    pub deleted: bool,
    pub changeset: Vec<u8>,
    /// The in-ciphertext HLC this blob carried. Re-checked against the lane floor
    /// on every retry: a queued blob that a fresher one has overtaken is dropped,
    /// never replayed (that replay is precisely the H5 rollback, ADR-042 §14).
    pub hlc: i64,
    /// Retries already spent, capped by [`MAX_PENDING_LANE_ATTEMPTS`].
    pub attempts: i64,
}

/// How far this device has received the lanes of one other device of its
/// account, directly over the local network rather than through the hub.
///
/// The hub orders every lane of the account under one `change_seq`, which is
/// what [`SyncStateStore::pull_cursor`] follows. A device reached directly has no
/// such counter, so the requester keeps its position in the peer's own clocks:
/// the peer only serves the lanes it authored, and their HLCs are its
/// `db_version` (rows) and the cover file's mtime (covers, ADR-046). The
/// requester holds the cursor and the serving device keeps no per-peer state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeerCursor {
    /// The peer's `db_version` up to which its row lanes were received in full
    /// (0 = from the start).
    pub row_version: i64,
    /// The highest cover HLC received from the peer (0 = from the start).
    pub cover_hlc: i64,
}

/// Lanes in one page of the local-network exchange (ADR-075, "Before PR 2", point 4).
pub const CHANGE_PAGE_LANES: usize = 500;

/// A position in the order a device serves the entities it authored: by the highest
/// `db_version` it authored for each entity, then by table, then by packed primary
/// key (ADR-075, "Before PR 2", point 4).
///
/// The lanes of one push all carry the same HLC, and `crsql_as_crr` gives every row
/// that existed before it the same version, so a version alone cannot be paged on:
/// the cursor may fall inside a version. Only a COMPLETE version is worth keeping
/// (it is [`PeerCursor::row_version`]); `last` lives in memory for the time of one
/// exchange, and an interrupted copy starts that version again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeCursor {
    /// Entities whose highest authored version is above this are all still to come.
    pub version: i64,
    /// The last entity served at exactly `version` as `(table, packed pk)`, or `None`
    /// when `version` was served in full (or never started): then only the entities
    /// above it follow.
    pub last: Option<(String, Vec<u8>)>,
}

impl ChangeCursor {
    /// Everything strictly above a version that was received in full.
    pub fn after_version(version: i64) -> Self {
        Self {
            version,
            last: None,
        }
    }
}

/// One page of [`MergeEngine::changes_page`].
#[derive(Debug, Clone)]
pub struct ChangePage {
    /// The entities of this page, each with its FULL changeset, in cursor order.
    pub changes: Vec<OutboundChange>,
    /// Where the next page starts, or `None` when this was the last one.
    pub next: Option<ChangeCursor>,
    /// The device's `db_version` read BEFORE the page was built. Once the last page is
    /// applied this is the complete version to keep: an edit made while the copy ran
    /// is above it and comes with the next exchange.
    pub version: i64,
}

/// One custom cover's bytes to publish this cycle (ADR-046, producer side).
#[derive(Debug, Clone)]
pub struct OutboundCover {
    /// The book the cover belongs to (the lane's entity uuid).
    pub book_uuid: String,
    /// The cover image bytes, already re-encoded to fit a lane blob.
    pub bytes: Vec<u8>,
    /// Freshness clock for this cover lane (the file's mtime in seconds). It
    /// advances when the user replaces the photo, so the receiver's anti-replay
    /// floor rewrites the file only on a real change, not on every cycle.
    pub hlc: i64,
}

// ---------------------------------------------------------------------------
// Seams
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct MergeEngineError(pub String);

/// What [`MergeEngine::apply`] observed about the change it merged.
#[derive(Debug, Clone, Copy)]
pub struct ApplyOutcome {
    /// `false` when the changeset created a row without carrying every `NOT NULL`
    /// column the table declares. The missing ones fell back to the CRR-ready
    /// defaults, so the row exists, is well typed, and is wrong (ADR-056). The
    /// caller must NOT raise the anti-rollback floor for such a lane, so a later
    /// complete blob can still repair the row.
    pub complete: bool,
}

impl ApplyOutcome {
    /// The ordinary case: nothing was silently defaulted.
    pub fn complete() -> Self {
        Self { complete: true }
    }
}

/// Local merge engine. cr-sqlite in production; an in-memory LWW store in tests.
#[async_trait]
pub trait MergeEngine: Send + Sync {
    /// Current local merge clock (cr-sqlite `db_version`), monotonic.
    async fn local_version(&self) -> std::result::Result<i64, MergeEngineError>;
    /// Entities changed strictly after `since`, each with the FULL changeset of its
    /// current state. `since` selects WHICH entities to send, never which columns:
    /// a lane blob must be applicable to an empty database (ADR-056).
    async fn changes_since(
        &self,
        since: i64,
    ) -> std::result::Result<Vec<OutboundChange>, MergeEngineError>;
    /// One page of the entities this device authored, in [`ChangeCursor`] order, at
    /// most `max_lanes` of them and closing once `max_bytes` of changesets are
    /// reached (ADR-075, point 4). Same content per entity as [`Self::changes_since`]:
    /// the cursor selects WHICH entities, never which columns.
    ///
    /// Default: everything above `after.version` in one page, for an engine with no
    /// per-entity version order (the in-memory test store).
    async fn changes_page(
        &self,
        after: &ChangeCursor,
        _max_lanes: usize,
        _max_bytes: usize,
    ) -> std::result::Result<ChangePage, MergeEngineError> {
        let version = self.local_version().await?;
        let changes = self.changes_since(after.version).await?;
        Ok(ChangePage {
            changes,
            next: None,
            version,
        })
    }

    /// The entities holding at least one row another device wrote, among those
    /// `keep` lets through, each with the FULL changeset of its current state, a
    /// deleted entity included. [`Self::changes_since`] never returns them: a device
    /// pushes what it wrote. This is for the one case where it must push what it
    /// received: taking over the lanes of a device leaving the account
    /// ([`take_over_lanes`]).
    ///
    /// Default: none, for an engine that does not record who wrote a row.
    async fn received_changes(
        &self,
        _keep: &(dyn for<'e> Fn(&'e EntityRef) -> bool + Send + Sync),
    ) -> std::result::Result<Vec<OutboundChange>, MergeEngineError> {
        Ok(Vec::new())
    }

    /// Apply a remote changeset; the engine merges (field-level LWW, OR-Set, tombstones).
    ///
    /// Borrowed, not consumed: a lane the engine refuses is queued for retry with
    /// the very bytes it was handed (ADR-058), and the caller cannot get them back
    /// from a value it gave away. Every implementation reads the changeset (it
    /// deserializes it) rather than storing it, so ownership buys nothing.
    async fn apply(
        &self,
        change: &InboundChange,
    ) -> std::result::Result<ApplyOutcome, MergeEngineError>;

    /// Repair referential integrity right after [`MergeEngine::apply`] merged a
    /// change: if the change deleted a parent entity, remove the orphan children
    /// it left behind on this device (cascade-on-inbound-delete). Acts only when
    /// a real delete was merged in, never on a parent that is merely not-yet
    /// synced, so it cannot drop a legitimately in-flight row.
    ///
    /// Default no-op: the in-memory test store and the single-table spike have no
    /// child relationships. The production library engine overrides this to run
    /// `referential_integrity::cascade_inbound_delete` on the real schema.
    async fn repair_after_apply(
        &self,
        _entity_type: &str,
        _entity_uuid: &str,
    ) -> std::result::Result<(), MergeEngineError> {
        Ok(())
    }

    /// Whether this build replicates `entity_type` at all. A lane of a type it
    /// lacks was sealed by a newer build (a mixed fleet, the normal state for
    /// users): it is skipped without counting as a failure and without raising
    /// its anti-rollback floor, and the pull replay that follows the upgrade
    /// bringing the type applies it (see [`MergeEngine::replicated_set_fingerprint`]).
    ///
    /// Default: every type, for an engine without a fixed table set.
    fn knows(&self, _entity_type: &str) -> bool {
        true
    }

    /// A stable fingerprint of the set of replicated types, or `None` for an
    /// engine without a fixed set. When it differs from the one recorded at the
    /// last pull, the pull is replayed from the start once, so the lanes skipped
    /// by [`MergeEngine::knows`] before an upgrade are applied after it.
    fn replicated_set_fingerprint(&self) -> Option<i64> {
        None
    }
}

/// Hub lane transport. Wraps [`AccountSyncClient`] in production; in-memory in tests.
#[async_trait]
pub trait LaneTransport: Send + Sync {
    async fn push(
        &self,
        device_id: &str,
        lanes: &[LanePush],
    ) -> std::result::Result<PushResponse, SyncError>;
    async fn pull(
        &self,
        device_id: &str,
        cursor: i64,
        limit: u32,
    ) -> std::result::Result<PullResponse, SyncError>;
    /// Fetch the opaque signed device registry (H3). `blob` is `None` if never published.
    async fn fetch_registry(&self) -> std::result::Result<RegistryResponse, SyncError>;
    /// Publish a new opaque signed registry blob (standard base64); returns the hub's
    /// new server-side `registry_seq` (informational — the signed seq inside the blob is
    /// the source of truth for anti-rollback).
    async fn publish_registry(&self, blob_b64: &str) -> std::result::Result<i64, SyncError>;
}

#[async_trait]
impl LaneTransport for AccountSyncClient {
    async fn push(
        &self,
        device_id: &str,
        lanes: &[LanePush],
    ) -> std::result::Result<PushResponse, SyncError> {
        AccountSyncClient::push(self, device_id, lanes)
            .await
            .map_err(|e| SyncError::Transport(e.to_string()))
    }

    async fn pull(
        &self,
        device_id: &str,
        cursor: i64,
        limit: u32,
    ) -> std::result::Result<PullResponse, SyncError> {
        AccountSyncClient::pull(self, device_id, cursor, limit)
            .await
            .map_err(|e| SyncError::Transport(e.to_string()))
    }

    async fn fetch_registry(&self) -> std::result::Result<RegistryResponse, SyncError> {
        AccountSyncClient::get_registry(self)
            .await
            .map_err(|e| SyncError::Transport(e.to_string()))
    }

    async fn publish_registry(&self, blob_b64: &str) -> std::result::Result<i64, SyncError> {
        AccountSyncClient::post_registry(self, blob_b64)
            .await
            .map_err(|e| SyncError::Transport(e.to_string()))
    }
}

/// Persists the per-account sync cursors. SQLite in production; in-memory in tests.
#[async_trait]
pub trait SyncStateStore: Send + Sync {
    /// Hub `change_seq` high-water mark consumed so far (0 = full bootstrap).
    async fn pull_cursor(&self, account_id: &str) -> std::result::Result<i64, SyncError>;
    async fn set_pull_cursor(
        &self,
        account_id: &str,
        cursor: i64,
    ) -> std::result::Result<(), SyncError>;
    /// Local `db_version` up to which our own changes were already pushed.
    async fn push_version(&self, account_id: &str) -> std::result::Result<i64, SyncError>;
    async fn set_push_version(
        &self,
        account_id: &str,
        version: i64,
    ) -> std::result::Result<(), SyncError>;
    /// Last adopted signed-registry `registry_seq` (0 = none adopted yet). The anti-
    /// rollback floor passed to [`DeviceRegistry::adopt`].
    async fn registry_seq(&self, account_id: &str) -> std::result::Result<i64, SyncError>;
    async fn set_registry_seq(
        &self,
        account_id: &str,
        seq: i64,
    ) -> std::result::Result<(), SyncError>;
    /// The last adopted registry, byte for byte as it was adopted (plain signed or
    /// sealed), `None` when none was kept: never adopted, signed out, or adopted by a
    /// build older than ADR-075. Served as is to a peer on the local network and read
    /// back through [`DeviceRegistry::adopt`], never trusted without it.
    async fn registry_blob(
        &self,
        account_id: &str,
    ) -> std::result::Result<Option<Vec<u8>>, SyncError>;
    /// Record an adopted registry: its signed `registry_seq` and its blob, in ONE
    /// statement. A stop between two writes would leave a blob [`DeviceRegistry::adopt`]
    /// refuses as a rollback (or a sequence with no blob), and no local exchange would
    /// work until the hub answered.
    async fn store_registry(
        &self,
        account_id: &str,
        seq: i64,
        blob: &[u8],
    ) -> std::result::Result<(), SyncError>;
    /// The [`MergeEngine::replicated_set_fingerprint`] the last pull ran with
    /// (0 = never recorded: an account enrolled before fingerprints existed).
    async fn replicated_set_fingerprint(
        &self,
        account_id: &str,
    ) -> std::result::Result<i64, SyncError>;
    async fn set_replicated_set_fingerprint(
        &self,
        account_id: &str,
        fingerprint: i64,
    ) -> std::result::Result<(), SyncError>;
    /// Where this device stands in the lanes of `peer_device_id` received over
    /// the local network (all zeros = never received).
    async fn peer_cursor(
        &self,
        account_id: &str,
        peer_device_id: &str,
    ) -> std::result::Result<PeerCursor, SyncError>;
    /// Record the cursor a peer returned, once the lanes it served are applied. A walk
    /// that ends here leaves no position to resume from.
    async fn set_peer_cursor(
        &self,
        account_id: &str,
        peer_device_id: &str,
        cursor: PeerCursor,
    ) -> std::result::Result<(), SyncError>;
    /// Where a copy of `peer_device_id`'s rows was left, when it stopped before its last
    /// page: the position after the last page applied. `None` = no copy in flight, the
    /// next walk starts after the version `peer_cursor` holds.
    async fn peer_resume(
        &self,
        account_id: &str,
        peer_device_id: &str,
    ) -> std::result::Result<Option<ChangeCursor>, SyncError>;
    /// Keep the position of a copy in flight (`None` clears it), once the page before it
    /// is applied. It leaves the version of `peer_cursor` alone: only a walk that ends
    /// moves that ([`SyncStateStore::set_peer_cursor`] clears this one). The position
    /// means "after this entity, in the order the serving side pages in": a change of
    /// that order must clear the positions kept (as a change of the replicated tables
    /// does, through [`SyncStateStore::reset_peer_cursors`]).
    async fn set_peer_resume(
        &self,
        account_id: &str,
        peer_device_id: &str,
        cursor: Option<&ChangeCursor>,
    ) -> std::result::Result<(), SyncError>;
    /// Forget every peer cursor of the account, so the next exchange with each
    /// peer starts from the start. Paired with the hub cursor reset when the
    /// replicated table set changes (see [`replay_if_replicated_set_changed`]).
    async fn reset_peer_cursors(&self, account_id: &str) -> std::result::Result<(), SyncError>;
    /// Highest in-ciphertext HLC already applied for a lane `(opaque_id, device_id)`
    /// (0 = never applied). The anti-rollback floor for H5: a pulled blob whose HLC
    /// is `<=` this value is a stale replay and must be rejected.
    async fn lane_hlc(
        &self,
        account_id: &str,
        opaque_id: &str,
        device_id: &str,
    ) -> std::result::Result<i64, SyncError>;
    async fn set_lane_hlc(
        &self,
        account_id: &str,
        opaque_id: &str,
        device_id: &str,
        hlc: i64,
    ) -> std::result::Result<(), SyncError>;
    /// The lanes this device applied from any of `device_ids`, as their opaque ids:
    /// those it holds a floor for under one of these devices.
    async fn lanes_applied_from(
        &self,
        account_id: &str,
        device_ids: &[String],
    ) -> std::result::Result<std::collections::HashSet<String>, SyncError>;
    /// The freshest lane seen for an entity across every device of the account, as
    /// `(hlc, device_id)`; `None` when no device has a floor for it. For a cover,
    /// whose lane is the same for all devices, this is the cover this device holds
    /// from the account (see [`cover_beats`]).
    async fn highest_lane_hlc(
        &self,
        account_id: &str,
        opaque_id: &str,
    ) -> std::result::Result<Option<(i64, String)>, SyncError>;

    /// Lanes an earlier cycle pulled but could not merge, oldest first, each paired
    /// with its lane's current anti-rollback floor (ADR-058). Retried at the start
    /// of every cycle, before the pull leg.
    ///
    /// The floor rides along because every entry must be re-gated on it before
    /// being replayed, and reading it per entry would be one extra query per queued
    /// lane on every cycle.
    async fn pending_lanes(
        &self,
        account_id: &str,
    ) -> std::result::Result<Vec<(PendingLane, i64)>, SyncError>;
    /// Queue a lane for retry, or replace the one already queued for the same
    /// `(opaque_id, device_id)`. One row per lane: the newest blob supersedes the
    /// older one, exactly as it does in the hub's snapshot store. The caller owns
    /// `attempts` (0 on a fresh failure, incremented on each retry).
    async fn put_pending_lane(
        &self,
        account_id: &str,
        lane: &PendingLane,
    ) -> std::result::Result<(), SyncError>;
    /// Forget a queued lane: it merged, a fresher blob overtook it, or its retries
    /// ran out.
    async fn drop_pending_lane(
        &self,
        account_id: &str,
        opaque_id: &str,
        device_id: &str,
    ) -> std::result::Result<(), SyncError>;
}

/// Produces this device's custom covers to push (ADR-046). cr-sqlite replicates
/// the `books` row (including the normalized `cover_url`) but not the cover file
/// itself, so the bytes come from here. The production impl reads the local
/// `covers/` directory; the row-only sync entrypoints use `NoopCovers`.
#[async_trait]
pub trait CoverSource: Send + Sync {
    async fn pending_covers(&self) -> std::result::Result<Vec<OutboundCover>, SyncError>;

    /// The books whose cover this device holds because another device sent it.
    /// [`Self::pending_covers`] never offers those; [`take_over_lanes`] asks for
    /// them when their author leaves the account.
    async fn received_cover_books(&self) -> std::result::Result<Vec<String>, SyncError> {
        Ok(Vec::new())
    }

    /// The bytes of the cover of `book_uuid`, fit for a lane blob, `None` when
    /// there is no file or it cannot be encoded.
    async fn received_cover(
        &self,
        _book_uuid: &str,
    ) -> std::result::Result<Option<Vec<u8>>, SyncError> {
        Ok(None)
    }
}

/// Persists a custom cover received from another device (ADR-046). The bytes are
/// written under the book's uuid so the existing resolver finds them once the
/// already-replicated `cover_url` row lands. The production impl writes the local
/// `covers/` directory; the row-only sync entrypoints use `NoopCovers`.
#[async_trait]
pub trait CoverSink: Send + Sync {
    async fn write_cover(
        &self,
        book_uuid: &str,
        bytes: &[u8],
        hlc: i64,
    ) -> std::result::Result<(), SyncError>;

    /// The freshness clock of the cover this device holds for the book when the
    /// device put it there itself (the user's own photo), `None` when it holds none
    /// or only a received one. A received cover is dated by the lane it came from,
    /// never by its file: the file is written at reception time, which is always later
    /// than the lane's clock.
    async fn local_cover_hlc(
        &self,
        _book_uuid: &str,
    ) -> std::result::Result<Option<i64>, SyncError> {
        Ok(None)
    }
}

/// Whether a cover made at `hlc` by `author` replaces the one held, made at
/// `held_hlc` by `held_author`: the latest wins, and when two covers share the same
/// second the greater device id wins. Every device applies the same rule, so they all
/// end on the same cover whatever order the lanes reach them in.
pub(crate) fn cover_beats(hlc: i64, author: &str, held_hlc: i64, held_author: &str) -> bool {
    (hlc, author) > (held_hlc, held_author)
}

/// A cover source/sink that produces and persists nothing. Used by the row-only
/// entrypoints (`sync_once`, `refresh_then_sync`) and by tests/engines that do
/// not transport cover bytes.
pub struct NoopCovers {}

#[async_trait]
impl CoverSource for NoopCovers {
    async fn pending_covers(&self) -> std::result::Result<Vec<OutboundCover>, SyncError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl CoverSink for NoopCovers {
    async fn write_cover(
        &self,
        _book_uuid: &str,
        _bytes: &[u8],
        _hlc: i64,
    ) -> std::result::Result<(), SyncError> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Sealed blob framing (the encrypted plaintext)
// ---------------------------------------------------------------------------

/// What is encrypted into a lane blob. The entity identity and the deletion flag are
/// INSIDE the ciphertext (the hub's opaque_id is non-invertible), alongside the
/// engine's changeset which itself carries the merge clock.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct LaneBlob {
    /// entity type.
    pub(crate) t: String,
    /// entity uuid.
    pub(crate) u: String,
    /// deleted (tombstone) flag.
    pub(crate) d: bool,
    /// opaque payload: a cr-sqlite changeset for a row, or the image bytes for a
    /// cover. Encoded as a msgpack `bin` (not an int array) so a large cover does
    /// not inflate ~1.5x — the difference between fitting the hub blob cap and not.
    #[serde(with = "serde_bytes")]
    pub(crate) c: Vec<u8>,
    /// sender merge clock (HLC). Monotonic per lane; the receiver rejects a blob
    /// whose `h` does not advance past the last applied one (anti-rollback, H5).
    pub(crate) h: i64,
}

fn decode_opaque_id(b64url: &str) -> std::result::Result<[u8; 32], SyncError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(b64url)
        .map_err(|e| SyncError::Encoding(format!("bad opaque_id: {e}")))?;
    bytes
        .try_into()
        .map_err(|_| SyncError::Encoding("opaque_id is not 32 bytes".to_string()))
}

/// Frame, seal, and encode one entity (a row change or a cover) into a push lane.
/// Shared by the row-change and cover legs of the push so both seal identically.
#[allow(clippy::too_many_arguments)]
pub(crate) fn seal_lane(
    bundle: &AccountKeyBundle,
    account_aad: &[u8],
    device_id: &[u8],
    entity_type: String,
    entity_uuid: String,
    deleted: bool,
    payload: Vec<u8>,
    hlc: i64,
) -> std::result::Result<LanePush, SyncError> {
    let oid = bundle.opaque_id(&entity_type, &entity_uuid);
    let frame = LaneBlob {
        t: entity_type,
        u: entity_uuid,
        d: deleted,
        c: payload,
        h: hlc,
    };
    let plaintext = Zeroizing::new(
        rmp_serde::to_vec(&frame).map_err(|e| SyncError::Encoding(format!("frame encode: {e}")))?,
    );
    let blob = bundle
        .seal_entity(account_aad, &oid, device_id, &plaintext)
        .map_err(|e| SyncError::Crypto(e.to_string()))?;
    Ok(LanePush {
        opaque_id: encode_b64url(&oid),
        deleted,
        size_bucket: blob.len() as i64,
        blob: Some(encode_blob_standard(&blob)),
    })
}

// ---------------------------------------------------------------------------
// The pipeline
// ---------------------------------------------------------------------------

/// Which half of a lane's merge refused it. Both are isolated on the same terms,
/// but they are not the same event and the log must not conflate them: an `Apply`
/// failure changed nothing, a `Repair` failure left the changeset merged with its
/// referential cleanup unfinished.
#[derive(Debug)]
enum LaneMergeFailure {
    Apply(String),
    Repair(String),
}

impl LaneMergeFailure {
    fn stage(&self) -> &'static str {
        match self {
            Self::Apply(_) => "merge",
            Self::Repair(_) => "post-merge referential repair",
        }
    }

    fn message(&self) -> &str {
        match self {
            Self::Apply(e) | Self::Repair(e) => e,
        }
    }
}

/// Merge one inbound row lane: apply the changeset, then repair the referential
/// integrity it may have broken. Shared by the pull leg and the retry queue so a
/// replayed lane goes through exactly the same two steps as a freshly pulled one.
///
/// Takes the change by reference so the caller keeps the bytes: on refusal they go
/// into the retry queue unchanged, with no copy made on the path where the merge
/// succeeds (ADR-058).
async fn merge_lane(
    engine: &dyn MergeEngine,
    change: &InboundChange,
) -> std::result::Result<ApplyOutcome, LaneMergeFailure> {
    let outcome = engine
        .apply(change)
        .await
        .map_err(|e| LaneMergeFailure::Apply(e.0))?;
    // If this change deleted a parent entity, cascade the orphan children it left
    // behind (the database no longer enforces foreign keys since the replicated
    // tables were rebuilt without them, ADR-044).
    engine
        .repair_after_apply(&change.entity.entity_type, &change.entity.entity_uuid)
        .await
        .map_err(|e| LaneMergeFailure::Repair(e.0))?;
    Ok(outcome)
}

/// Retry the lanes an earlier cycle pulled but could not merge (ADR-058).
///
/// Runs before the pull leg, so a lane freshly refused this cycle gets its first
/// retry on the next one rather than twice in a row. Each entry is re-gated on the
/// lane's anti-rollback floor before being replayed: the floor may have moved since
/// the blob was queued (a later blob for the same lane merged), and replaying a
/// blob the floor has overtaken is exactly the rollback H5 forbids (ADR-042 §14).
///
/// Returns how many lanes are still queued afterwards, so the pull leg can enforce
/// [`MAX_PENDING_LANES`] without a second count.
///
/// Queue bookkeeping (dropping an entry, spending an attempt) is best-effort: it
/// must never abort the cycle. Propagating it would freeze every other lane of the
/// account, which is the failure ADR-056 removed, and the conditions that make a
/// local write fail are the same ones that make a merge fail. Every one of those
/// failures is self-correcting on the next cycle. Raising the anti-rollback floor
/// is NOT bookkeeping and stays fatal: it is the H5 obligation.
pub(crate) async fn retry_pending_lanes(
    engine: &dyn MergeEngine,
    state: &dyn SyncStateStore,
    account_id: &str,
    stats: &mut SyncStats,
) -> std::result::Result<usize, SyncError> {
    let mut still_queued = 0usize;
    for (lane, floor) in state.pending_lanes(account_id).await? {
        if lane.hlc <= floor {
            // A fresher blob for this lane merged in the meantime, so this one is
            // stale. Dropping it is not a loss: the lane blob is self-contained
            // (ADR-056), so the newer one already carries everything this one did.
            forget_pending_lane(state, account_id, &lane.opaque_id, &lane.device_id).await;
            continue;
        }
        if !engine.knows(&lane.entity.entity_type) {
            // Queued by an older build, which counted a type it did not replicate
            // as a failure. Not one: the pull replay that follows the upgrade
            // bringing the type re-delivers it, so the queue slot is freed now.
            forget_pending_lane(state, account_id, &lane.opaque_id, &lane.device_id).await;
            continue;
        }
        let change = InboundChange {
            entity: lane.entity,
            deleted: lane.deleted,
            changeset: lane.changeset,
        };
        match merge_lane(engine, &change).await {
            Ok(outcome) => {
                if outcome.complete {
                    // Before the drop below, so a failure here leaves the entry
                    // queued rather than losing both the entry and the floor.
                    state
                        .set_lane_hlc(account_id, &lane.opaque_id, &lane.device_id, lane.hlc)
                        .await?;
                } else {
                    tracing::warn!(
                        entity_type = %change.entity.entity_type,
                        entity_uuid = %change.entity.entity_uuid,
                        "a retried lane applied an incomplete changeset: NOT NULL columns \
                         fell back to their defaults; the anti-rollback floor is left \
                         unraised so a complete changeset can still repair this row"
                    );
                }
                tracing::info!(
                    entity_type = %change.entity.entity_type,
                    entity_uuid = %change.entity.entity_uuid,
                    attempts = lane.attempts + 1,
                    "a lane an earlier cycle could not merge was applied on retry"
                );
                stats.applied += 1;
                // A failed drop costs one futile replay next cycle, which the
                // freshly raised floor then discards as superseded.
                forget_pending_lane(state, account_id, &lane.opaque_id, &lane.device_id).await;
            }
            Err(e) => {
                stats.failed += 1;
                let attempts = lane.attempts + 1;
                if attempts >= MAX_PENDING_LANE_ATTEMPTS {
                    // Out of retries. This is where a definitive refusal ends up,
                    // which is why the engine is not asked to tell a transient
                    // failure from a permanent one: the queue finds out by trying.
                    // Giving up returns this lane to the ADR-056 state exactly, an
                    // unraised floor waiting for the sender's next push, and says so.
                    tracing::warn!(
                        entity_type = %change.entity.entity_type,
                        entity_uuid = %change.entity.entity_uuid,
                        stage = e.stage(),
                        error = %e.message(),
                        attempts,
                        "giving up on a lane after its retries ran out; it stays behind on \
                         this device until its sender pushes that entity again"
                    );
                    forget_pending_lane(state, account_id, &lane.opaque_id, &lane.device_id).await;
                } else {
                    tracing::warn!(
                        entity_type = %change.entity.entity_type,
                        entity_uuid = %change.entity.entity_uuid,
                        stage = e.stage(),
                        error = %e.message(),
                        attempts,
                        "a queued lane failed to merge again; it stays queued for a later cycle"
                    );
                    let spent = PendingLane {
                        opaque_id: lane.opaque_id,
                        device_id: lane.device_id,
                        entity: change.entity,
                        deleted: change.deleted,
                        changeset: change.changeset,
                        hlc: lane.hlc,
                        attempts,
                    };
                    // A failed write leaves the entry with its previous attempt
                    // count, so the lane is retried once more than its budget
                    // rather than escaping it.
                    if let Err(e) = state.put_pending_lane(account_id, &spent).await {
                        tracing::warn!(
                            entity_type = %spent.entity.entity_type,
                            entity_uuid = %spent.entity.entity_uuid,
                            error = %e,
                            "could not record a spent retry attempt"
                        );
                    }
                    still_queued += 1;
                }
            }
        }
    }
    Ok(still_queued)
}

/// Drop a queued lane, tolerating a failure. See [`retry_pending_lanes`] for why
/// queue bookkeeping must not abort a cycle.
async fn forget_pending_lane(
    state: &dyn SyncStateStore,
    account_id: &str,
    opaque_id: &str,
    device_id: &str,
) {
    if let Err(e) = state
        .drop_pending_lane(account_id, opaque_id, device_id)
        .await
    {
        tracing::warn!(error = %e, "could not drop a lane from the retry queue");
    }
}

/// Replay the pull from the start, once, when this build replicates a type the
/// last pull did not know.
///
/// The lanes of that type were skipped while this device lacked it (see the
/// `knows` gate in [`apply_pulled_lanes`]), their floor left unraised, and
/// nothing else re-delivers them: their sender has no reason to push them
/// again. The replay costs one full download; lanes already applied are dropped
/// by their floor. An account that never recorded a fingerprint (0) replays
/// too, which is what recovers the lanes an older build gave up on.
///
/// Every source of the account is reset in the same step: the hub cursor and
/// the cursor held for each device reached over the local network. The
/// fingerprint is stored once per account, so a source that checked it on its
/// own would consume the change, and the other sources would never replay.
pub(crate) async fn replay_if_replicated_set_changed(
    engine: &dyn MergeEngine,
    state: &dyn SyncStateStore,
    account_id: &str,
) -> std::result::Result<(), SyncError> {
    let Some(fingerprint) = engine.replicated_set_fingerprint() else {
        return Ok(());
    };
    if state.replicated_set_fingerprint(account_id).await? == fingerprint {
        return Ok(());
    }
    tracing::info!(
        "the replicated table set changed since the last pull; replaying the pull \
         from the start once"
    );
    state.set_pull_cursor(account_id, 0).await?;
    state.reset_peer_cursors(account_id).await?;
    // Last, so a failure above leaves the change unconsumed and the next cycle
    // tries the whole reset again.
    state
        .set_replicated_set_fingerprint(account_id, fingerprint)
        .await
}

/// Counters carried across the pages of one cycle's pull.
#[derive(Debug, Default)]
pub(crate) struct PullProgress {
    /// Lanes in the retry queue, kept under [`MAX_PENDING_LANES`].
    pub(crate) queued: usize,
    /// Lanes skipped because this build does not replicate their type, logged
    /// once at the end of the cycle.
    pub(crate) skipped_unknown: usize,
}

/// Whether a pulled cover lane replaces the cover this device holds for the book.
async fn cover_wins(
    state: &dyn SyncStateStore,
    cover_sink: &dyn CoverSink,
    ctx: &SyncContext,
    lane: &LanePull,
    frame: &LaneBlob,
) -> std::result::Result<bool, SyncError> {
    if let Some((held_hlc, held_device)) = state
        .highest_lane_hlc(&ctx.account_id, &lane.opaque_id)
        .await?
        && !cover_beats(frame.h, &lane.device_id, held_hlc, &held_device)
    {
        return Ok(false);
    }
    // A photo put on this device itself is dated by its file, the only clock it has.
    if let Some(own_hlc) = cover_sink.local_cover_hlc(&frame.u).await?
        && !cover_beats(frame.h, &lane.device_id, own_hlc, &ctx.device_id)
    {
        return Ok(false);
    }
    Ok(true)
}

/// Authenticate, open and apply a page of other devices' sealed lanes.
///
/// The checks do not depend on where the lanes came from: H3 against the
/// verified registry, the AEAD bound to the account and the author device, the
/// H5 per-lane floor, the ADR-058 retry queue, and covers through `cover_sink`.
/// The hub's pull is one source; a device of the account reached directly on the
/// local network serves the same sealed lanes and goes through the same path, so
/// a lane received by both roads gives the result of receiving it once.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_pulled_lanes(
    engine: &dyn MergeEngine,
    bundle: &AccountKeyBundle,
    state: &dyn SyncStateStore,
    ctx: &SyncContext,
    cover_sink: &dyn CoverSink,
    lanes: &[LanePull],
    stats: &mut SyncStats,
    progress: &mut PullProgress,
) -> std::result::Result<(), SyncError> {
    let account_aad = ctx.account_id.as_bytes();
    for lane in lanes {
        // H3: ignore lanes from devices absent from the signed registry. A
        // malicious hub cannot forge the registry (signed by account_auth_sk),
        // so it cannot smuggle a lane from an unauthorized/revoked device.
        if ctx
            .authorized_devices
            .as_ref()
            .is_some_and(|reg| !reg.is_authorized(&lane.device_id))
        {
            continue;
        }
        // A blob-less tombstone (blob GC'd by the hub) cannot be applied: the
        // opaque_id is non-invertible, so we have no entity ref. Skip it.
        let Some(blob_b64) = lane.blob.as_deref() else {
            continue;
        };
        let oid = decode_opaque_id(&lane.opaque_id)?;
        let blob = decode_blob_standard(blob_b64).map_err(|e| SyncError::Crypto(e.to_string()))?;
        // The sender bound its OWN device_id into the AAD at seal time; pull
        // reports it as lane.device_id.
        let plaintext = Zeroizing::new(
            bundle
                .open_entity(account_aad, &oid, lane.device_id.as_bytes(), &blob)
                .map_err(|e| SyncError::Crypto(e.to_string()))?,
        );
        let frame: LaneBlob = rmp_serde::from_slice(&plaintext)
            .map_err(|e| SyncError::Encoding(format!("bad lane frame: {e}")))?;
        // H5 rollback detection (ADR-042 §14 / ADR-044 §7): the AEAD binds a blob
        // to its lane but NOT to a sequence, so a hostile hub can re-serve an
        // old-but-valid blob that still decrypts. Reject any blob whose
        // in-ciphertext HLC does not advance past the last one we applied for
        // this lane. This closes the per-lane-regression gap that the monotonic
        // pull cursor + LWW leave open: the floor outlives a reset of the pull
        // cursor (the replay after a new replicated table), so a stale or
        // duplicate blob is dropped rather than rolling the entity back.
        // Joining an account clears the floors along with the cursor
        // (`reset_join_cursors`): until the device has read the account again,
        // it is as exposed to a replay as a new device (ADR-042 §14, H5).
        let last_hlc = state
            .lane_hlc(&ctx.account_id, &lane.opaque_id, &lane.device_id)
            .await?;
        if frame.h <= last_hlc {
            continue;
        }
        if frame.t == COVER_ENTITY_TYPE {
            // A custom cover lane (ADR-046): the payload is the image bytes,
            // not a changeset. Write the file under the book uuid; the
            // already-replicated cover_url row points the resolver at it. The
            // HLC floor below makes this idempotent — the file is written once
            // per content change, not on every cycle.
            //
            // A cover write failure (e.g. a full disk) is isolated: log and skip
            // this lane WITHOUT raising the HLC floor, so the cover is retried on
            // the next cycle and one bad cover never blocks row convergence.
            //
            // Two devices can replace the cover of the same book, on lanes of their
            // own, so the floor above does not compare them: the latest cover wins
            // (`cover_beats`), against the best lane already seen for this cover and
            // against a photo put on this device itself. A cover that loses is
            // settled all the same, floor raised and nothing written, so it is not
            // looked at again. The best lane is read from the floors, never from the
            // file on disk: the file is written when the lane is received, which is
            // always later than the lane's clock.
            if !cover_wins(state, cover_sink, ctx, lane, &frame).await? {
                state
                    .set_lane_hlc(&ctx.account_id, &lane.opaque_id, &lane.device_id, frame.h)
                    .await?;
                continue;
            }
            if let Err(e) = cover_sink.write_cover(&frame.u, &frame.c, frame.h).await {
                tracing::warn!(book = %frame.u, error = %e, "failed to write a synced cover; will retry next cycle");
                continue;
            }
        } else {
            // A type this build does not replicate comes from a newer build.
            // Not a failure: skip it with its floor unraised, and the replay
            // that follows the upgrade bringing the type applies it.
            if !engine.knows(&frame.t) {
                progress.skipped_unknown += 1;
                continue;
            }
            let entity = EntityRef {
                entity_type: frame.t,
                entity_uuid: frame.u,
            };
            // A lane this device cannot merge is isolated, exactly as a cover
            // lane is: log it, skip it WITHOUT raising the anti-rollback floor,
            // and carry on with the cycle. Propagating the error instead would
            // abort the whole cycle before the pull cursor advances, so a single
            // unappliable entity would freeze every other lane of the account for
            // good. The engine can refuse a merge for reasons this pipeline
            // cannot anticipate (a changeset the local schema does not fit, a
            // cr-sqlite connection whose per-connection state was released), and
            // a mixed-version fleet is the normal state for users, so a refusal
            // is an expected event rather than an exceptional one. A repair
            // failure counts too: the changeset landed, but the entity is left in
            // a state this cycle could not finish.
            //
            // The skip is deliberately loud. Silence is what let ADR-056's
            // divergence run for seven weeks; a warning per lane plus the
            // `failed` counter returned to the caller is the minimum that makes
            // the condition observable.
            //
            // Leaving the floor unraised is what keeps the entity repairable from
            // the sender's side: the cursor advances over this blob, but the
            // sender's next push of the same entity arrives under a new
            // `change_seq` and is accepted rather than discarded as a stale
            // replay. That alone leaves the entity waiting for an edit that may
            // never come, so on refusal the blob is ALSO queued locally and
            // replayed on later cycles (ADR-058). The merge borrows it, so the
            // bytes are still here to hand over, and nothing is copied on the
            // path where the merge succeeds.
            let change = InboundChange {
                entity,
                deleted: frame.d,
                changeset: frame.c,
            };
            let outcome = match merge_lane(engine, &change).await {
                Ok(outcome) => outcome,
                Err(e) => {
                    tracing::warn!(
                        entity_type = %change.entity.entity_type,
                        entity_uuid = %change.entity.entity_uuid,
                        stage = e.stage(),
                        error = %e.message(),
                        "could not merge an inbound lane; skipping it and leaving the \
                         anti-rollback floor unraised so a later push can still apply it"
                    );
                    stats.failed += 1;
                    if progress.queued < MAX_PENDING_LANES {
                        let pending = PendingLane {
                            opaque_id: lane.opaque_id.clone(),
                            device_id: lane.device_id.clone(),
                            entity: change.entity,
                            deleted: change.deleted,
                            changeset: change.changeset,
                            hlc: frame.h,
                            attempts: 0,
                        };
                        // Best-effort, like every queue write: propagating this
                        // would abort the cycle before the pull cursor advances
                        // and freeze every other lane of the account, which is
                        // the failure ADR-056 removed. Worse, the causes that
                        // make this INSERT fail (a full disk, a locked database)
                        // are the very ones the queue exists to survive. On
                        // failure the lane simply falls back to waiting for its
                        // sender, which is where it was before ADR-058.
                        match state.put_pending_lane(&ctx.account_id, &pending).await {
                            Ok(()) => progress.queued += 1,
                            Err(e) => tracing::warn!(
                                entity_type = %pending.entity.entity_type,
                                entity_uuid = %pending.entity.entity_uuid,
                                error = %e,
                                "could not queue a refused lane for retry; it waits for \
                                 its sender to push that entity again"
                            ),
                        }
                    } else {
                        // Never silently: a lane that is not queued is one this
                        // device only recovers if its sender pushes it again.
                        tracing::warn!(
                            entity_type = %change.entity.entity_type,
                            entity_uuid = %change.entity.entity_uuid,
                            cap = MAX_PENDING_LANES,
                            "the lane retry queue is full; this lane is not queued and \
                             waits for its sender to push that entity again"
                        );
                    }
                    continue;
                }
            };
            // A changeset that materialized a row without all its NOT NULL columns
            // came from a sender predating ADR-056. Keep the partial row (the
            // columns it does carry are correct) but leave the anti-rollback floor
            // where it is.
            //
            // This does NOT re-deliver the blob: the pull cursor advances over it
            // like any other. What the unraised floor buys is that the sender's
            // next push of that entity, which carries the whole row under a new
            // `change_seq`, is accepted instead of being discarded as a stale
            // replay. Raising the floor here would freeze the amputated row for
            // good, since nothing ever lowers it again.
            if !outcome.complete {
                tracing::warn!(
                    entity_type = %change.entity.entity_type,
                    entity_uuid = %change.entity.entity_uuid,
                    device = %lane.device_id,
                    "applied an incomplete changeset: NOT NULL columns fell back to \
                     their defaults; the anti-rollback floor is left unraised so a \
                     complete changeset can still repair this row"
                );
                stats.applied += 1;
                continue;
            }
        }
        // Raise the per-lane anti-rollback floor only after a successful apply.
        state
            .set_lane_hlc(&ctx.account_id, &lane.opaque_id, &lane.device_id, frame.h)
            .await?;
        stats.applied += 1;
    }
    Ok(())
}

/// Run one full sync cycle: pull + apply remote lanes, then push local changes.
///
/// Idempotent across cycles via the persisted cursors: pull resumes from the hub
/// `change_seq` watermark, push resends only entities changed after the local
/// `db_version` watermark. Safe to call repeatedly (markDirty / periodic / on-resume).
///
/// Row-only: custom cover bytes are not transported. Use
/// [`refresh_then_sync_with_covers`] (or [`sync_once_with_covers`]) to also carry
/// covers (ADR-046).
pub async fn sync_once(
    transport: &dyn LaneTransport,
    engine: &dyn MergeEngine,
    bundle: &AccountKeyBundle,
    state: &dyn SyncStateStore,
    ctx: &SyncContext,
) -> std::result::Result<SyncStats, SyncError> {
    sync_once_with_covers(
        transport,
        engine,
        bundle,
        state,
        ctx,
        &NoopCovers {},
        &NoopCovers {},
    )
    .await
}

/// [`sync_once`] that also pulls/pushes custom cover bytes through the given
/// cover seams (ADR-046). A pulled lane of type [`COVER_ENTITY_TYPE`] is written
/// via `cover_sink` instead of merged into the engine; `cover_source`'s covers
/// are sealed and pushed alongside the engine's row changes.
#[allow(clippy::too_many_arguments)]
pub async fn sync_once_with_covers(
    transport: &dyn LaneTransport,
    engine: &dyn MergeEngine,
    bundle: &AccountKeyBundle,
    state: &dyn SyncStateStore,
    ctx: &SyncContext,
    cover_source: &dyn CoverSource,
    cover_sink: &dyn CoverSink,
) -> std::result::Result<SyncStats, SyncError> {
    let mut stats = SyncStats::default();
    let account_aad = ctx.account_id.as_bytes();

    replay_if_replicated_set_changed(engine, state, &ctx.account_id).await?;

    // 0. RETRY the lanes an earlier cycle pulled but could not merge (ADR-058).
    // Nothing else re-delivers them: the pull cursor advanced over them and the
    // sender's push watermark advanced too, so a transient refusal would otherwise
    // be as permanent as a definitive one.
    let mut progress = PullProgress {
        queued: retry_pending_lanes(engine, state, &ctx.account_id, &mut stats).await?,
        skipped_unknown: 0,
    };

    // 1. PULL + apply other devices' lanes, paging until the cursor stops moving.
    let mut cursor = state.pull_cursor(&ctx.account_id).await?;
    loop {
        let resp = transport
            .pull(&ctx.device_id, cursor, PULL_PAGE_LIMIT)
            .await?;
        if resp.lanes.is_empty() {
            break;
        }

        apply_pulled_lanes(
            engine,
            bundle,
            state,
            ctx,
            cover_sink,
            &resp.lanes,
            &mut stats,
            &mut progress,
        )
        .await?;

        let advanced = resp.next_cursor > cursor;
        cursor = resp.next_cursor;
        state.set_pull_cursor(&ctx.account_id, cursor).await?;
        // Stop when the page was short or the cursor did not advance (defends against
        // a hub that returns a non-increasing next_cursor).
        if resp.lanes.len() < PULL_PAGE_LIMIT as usize || !advanced {
            break;
        }
    }

    // One line per cycle rather than one per lane: a device behind on the app
    // version shows up in the logs without flooding them.
    if progress.skipped_unknown > 0 {
        tracing::info!(
            skipped = progress.skipped_unknown,
            "skipped lanes of types this build does not replicate yet; they apply \
             after the upgrade that brings them"
        );
    }

    // 2. PUSH our own changed entities since the last pushed db_version.
    let since = state.push_version(&ctx.account_id).await?;
    let current_version = engine
        .local_version()
        .await
        .map_err(|e| SyncError::Merge(e.0))?;
    let changes = engine
        .changes_since(since)
        .await
        .map_err(|e| SyncError::Merge(e.0))?;

    let device_id_bytes = ctx.device_id.as_bytes();
    let mut lanes = Vec::with_capacity(changes.len());
    for change in changes {
        lanes.push(seal_lane(
            bundle,
            account_aad,
            device_id_bytes,
            change.entity.entity_type,
            change.entity.entity_uuid,
            change.deleted,
            change.changeset,
            change.hlc,
        )?);
    }

    // Custom cover bytes (ADR-046). cr-sqlite carries the cover_url row but not the
    // file, so the bytes ride their own "cover" lanes here. The source dedups
    // against its local `cover_sync_state`, so only covers that changed since the
    // last successful push are re-encoded and uploaded. We report the ones pushed
    // this cycle in `stats.pushed_covers`; the caller records them in the dedup
    // state AFTER the whole cycle succeeds. The source has already re-encoded each
    // returned cover to fit a lane blob.
    for cover in cover_source.pending_covers().await? {
        stats
            .pushed_covers
            .push((cover.book_uuid.clone(), cover.hlc));
        lanes.push(seal_lane(
            bundle,
            account_aad,
            device_id_bytes,
            COVER_ENTITY_TYPE.to_string(),
            cover.book_uuid,
            false,
            cover.bytes,
            cover.hlc,
        )?);
    }

    if !lanes.is_empty() {
        stats.pushed = lanes.len();
        // The hub caps each push at MAX_LANES_PER_PUSH and in body size; a first sync
        // of an existing library easily exceeds both, so push in batches.
        for batch in push_batches(&lanes) {
            transport.push(&ctx.device_id, batch).await?;
        }
    }

    // Advance the push watermark to the version we observed before pushing, so a
    // concurrent local edit during the push is re-sent next cycle (never skipped).
    state
        .set_push_version(&ctx.account_id, current_version)
        .await?;

    Ok(stats)
}

// ---------------------------------------------------------------------------
// Device registry (H3): fetch/adopt and enroll
// ---------------------------------------------------------------------------

/// A registry adopted from the hub, with the wire format it was published in.
struct AdoptedRegistry {
    registry: DeviceRegistry,
    sealed: bool,
    /// The blob as the hub served it, kept byte for byte (ADR-075).
    blob: Vec<u8>,
}

/// Fetch the signed registry from the hub and adopt it: verify the account signature and
/// reject a cross-account or rolled-back registry (anti-rollback compares against the
/// persisted signed `registry_seq`, NEVER the hub's server-side counter). Returns `None`
/// if the hub has no registry yet. Does NOT persist — the caller decides which seq becomes
/// the new floor (the adopted one on refresh, or the bumped one after enroll publishes).
async fn fetch_and_adopt(
    transport: &dyn LaneTransport,
    state: &dyn SyncStateStore,
    account_id: &str,
    bundle: &AccountKeyBundle,
) -> std::result::Result<Option<AdoptedRegistry>, SyncError> {
    let Some(blob_b64) = transport.fetch_registry().await?.blob else {
        return Ok(None);
    };
    let blob = decode_blob_standard(&blob_b64).map_err(|e| SyncError::Crypto(e.to_string()))?;
    let last_seen = state.registry_seq(account_id).await?.max(0) as u64;
    let registry = DeviceRegistry::adopt(&blob, bundle, account_id, last_seen)
        .map_err(|e| SyncError::Registry(e.to_string()))?;
    Ok(Some(AdoptedRegistry {
        registry,
        sealed: blob.starts_with(SEALED_PREFIX),
        blob,
    }))
}

/// Sign `updated` and publish it in the format the adopted registry was read in. A sealed
/// registry only exists once every device can read that format (ADR-042 section 13.5ter),
/// so it is kept sealed: writing it back in the plain format would show the hub the
/// devices' keys and names again. Persists the new signed seq so our own publish is not
/// seen as a rollback on the next refresh (the hub's returned counter is not the signed
/// seq, so it is ignored).
async fn publish_updated_registry(
    transport: &dyn LaneTransport,
    state: &dyn SyncStateStore,
    bundle: &AccountKeyBundle,
    account_id: &str,
    updated: &DeviceRegistry,
    sealed: bool,
) -> std::result::Result<(), SyncError> {
    let blob = if sealed {
        updated.seal(bundle)
    } else {
        updated.sign(&bundle.signing_key())
    }
    .map_err(|e| SyncError::Crypto(e.to_string()))?;
    transport
        .publish_registry(&encode_blob_standard(&blob))
        .await?;
    state
        .store_registry(account_id, updated.registry_seq as i64, &blob)
        .await?;
    Ok(())
}

/// Fetch the signed device registry from the hub, adopt it, and persist the adopted
/// signed `registry_seq`. Returns the verified registry to populate
/// [`SyncContext::authorized_devices`] before [`sync_once`] (so H3 is enforceable);
/// `None` means the hub has no registry yet (e.g. before the first device signs up).
pub async fn refresh_authorized_devices(
    transport: &dyn LaneTransport,
    state: &dyn SyncStateStore,
    account_id: &str,
    bundle: &AccountKeyBundle,
) -> std::result::Result<Option<DeviceRegistry>, SyncError> {
    let Some(AdoptedRegistry {
        registry: reg,
        blob,
        ..
    }) = fetch_and_adopt(transport, state, account_id, bundle).await?
    else {
        return Ok(None);
    };
    state
        .store_registry(account_id, reg.registry_seq as i64, &blob)
        .await?;
    Ok(Some(reg))
}

/// The registry this device kept at its last adoption, read back without the hub
/// (ADR-075, "Before PR 2", point 1). The blob goes through [`DeviceRegistry::adopt`]
/// with the same `registry_seq` floor as a hub refresh: a stale copy is refused as a
/// rollback, one of another account or signed by another key is refused too.
///
/// `Ok(None)` only for a device that never adopted one (`registry_seq == 0`): there the
/// caller may fall back to "accept every lane" exactly as the hub road does. A device
/// that holds a sequence but no blob (updated from an older build, or signed out and in
/// again before the hub answered) gets [`SyncError::Registry`]: an absent registry means
/// "accept every lane" in [`apply_pulled_lanes`], which a peer must not be able to
/// obtain by exchanging before the registry is back.
pub async fn local_authorized_devices(
    state: &dyn SyncStateStore,
    account_id: &str,
    bundle: &AccountKeyBundle,
) -> std::result::Result<Option<DeviceRegistry>, SyncError> {
    Ok(local_registry_copy(state, account_id, bundle)
        .await?
        .map(|(registry, _blob)| registry))
}

/// [`local_authorized_devices`] with the blob it was read from, for the serving side of
/// the local exchange: it hands that blob to a requester whose registry is older, byte
/// for byte as it was adopted (ADR-075, "Before PR 2", point 1).
pub async fn local_registry_copy(
    state: &dyn SyncStateStore,
    account_id: &str,
    bundle: &AccountKeyBundle,
) -> std::result::Result<Option<(DeviceRegistry, Vec<u8>)>, SyncError> {
    let last_seen = state.registry_seq(account_id).await?.max(0) as u64;
    let Some(blob) = state.registry_blob(account_id).await? else {
        if last_seen > 0 {
            return Err(SyncError::Registry(
                "no local copy of the device registry for an enrolled account".to_string(),
            ));
        }
        return Ok(None);
    };
    let registry = DeviceRegistry::adopt(&blob, bundle, account_id, last_seen)
        .map_err(|e| SyncError::Registry(e.to_string()))?;
    Ok(Some((registry, blob)))
}

/// One full sync cycle: refresh the signed device registry (H3) FIRST, then run
/// the data sync with that registry bound into the context.
///
/// Centralizes the "always refresh authorized devices before `sync_once`"
/// invariant (ADR-043 H3) in a single place, so no caller can sync against a
/// stale registry. An enrolled device (one that has already adopted a signed
/// registry, `registry_seq > 0`) that gets `None` back from the refresh REFUSES
/// the cycle with [`SyncError::Registry`] instead of falling back to "accept all
/// lanes": otherwise a hostile or buggy hub could disable device authorization by
/// simply withholding the registry. The `None`-accepts-all fallback survives only
/// for a device that has never adopted a registry (true first bootstrap), where no
/// authorization baseline exists yet.
///
/// This is the seam the account FFI entrypoint
/// (`account_sync_now_ffi`) and the future periodic/on-resume triggers call;
/// the production merge `engine` is supplied by the caller (future work).
pub async fn refresh_then_sync(
    transport: &dyn LaneTransport,
    engine: &dyn MergeEngine,
    bundle: &AccountKeyBundle,
    state: &dyn SyncStateStore,
    account_id: &str,
    device_id: &str,
) -> std::result::Result<SyncStats, SyncError> {
    refresh_then_sync_with_covers(
        transport,
        engine,
        bundle,
        state,
        account_id,
        device_id,
        &NoopCovers {},
        &NoopCovers {},
    )
    .await
}

/// [`refresh_then_sync`] that also transports custom cover bytes through the given
/// cover seams (ADR-046). This is the entrypoint the account FFI uses on the real
/// build so a hand-photographed cover reaches the user's other devices.
#[allow(clippy::too_many_arguments)]
pub async fn refresh_then_sync_with_covers(
    transport: &dyn LaneTransport,
    engine: &dyn MergeEngine,
    bundle: &AccountKeyBundle,
    state: &dyn SyncStateStore,
    account_id: &str,
    device_id: &str,
    cover_source: &dyn CoverSource,
    cover_sink: &dyn CoverSink,
) -> std::result::Result<SyncStats, SyncError> {
    let authorized_devices =
        refresh_authorized_devices(transport, state, account_id, bundle).await?;
    // H3 hardening: once this device has adopted a signed registry it must never
    // sync against an absent one. A hub that withholds the registry would otherwise
    // re-enable the "accept all lanes" fallback and smuggle in revoked/unauthorized
    // lanes; refuse the cycle instead.
    if authorized_devices.is_none() && state.registry_seq(account_id).await? > 0 {
        return Err(SyncError::Registry(
            "hub served no device registry for an enrolled account".to_string(),
        ));
    }
    let ctx = SyncContext {
        account_id: account_id.to_string(),
        device_id: device_id.to_string(),
        authorized_devices,
    };
    sync_once_with_covers(
        transport,
        engine,
        bundle,
        state,
        &ctx,
        cover_source,
        cover_sink,
    )
    .await
}

/// Enroll `new_device` into the account's signed registry: fetch the current registry,
/// adopt it (so we always extend the latest signed version, never a stale one), append
/// the device, bump the signed `registry_seq`, re-sign with the account key, and publish.
/// Persists the new seq and returns the updated registry.
///
/// Only an already-authorized device (it holds the trousseau / account signing key) can
/// do this; the hub stores the blob opaquely and cannot forge or reorder it. Returns
/// [`SyncError::Registry`] if the hub has no registry yet (the first one is created at
/// signup, not here).
pub async fn enroll_device(
    transport: &dyn LaneTransport,
    state: &dyn SyncStateStore,
    bundle: &AccountKeyBundle,
    account_id: &str,
    new_device: DeviceEntry,
) -> std::result::Result<DeviceRegistry, SyncError> {
    let current = fetch_and_adopt(transport, state, account_id, bundle)
        .await?
        .ok_or_else(|| SyncError::Registry("no registry to extend".to_string()))?;

    let updated = current.registry.with_device(new_device);
    publish_updated_registry(
        transport,
        state,
        bundle,
        account_id,
        &updated,
        current.sealed,
    )
    .await?;
    Ok(updated)
}

/// Remove `device_id` from the account's signed registry: fetch the current registry,
/// adopt it (so we always shrink the latest signed version, never a stale one), drop the
/// device, bump the signed `registry_seq`, re-sign with the account key, and publish.
/// Persists the new seq and returns the updated registry.
///
/// After a peer adopts the republished registry, the removed device's `device_id` is no
/// longer authorized, so H3 filters its lanes and it can no longer write into the shared
/// library. This is a **soft** removal — the removed device keeps the trousseau and can
/// still read current content or re-sign itself back in; a hard lockout needs account key
/// rotation (deferred, ADR-042 section 13.5). Who may remove is the caller's call; the
/// one guard kept here is the current device's, below. Returns [`SyncError::Registry`] if
/// the hub has no registry yet (nothing to remove from).
///
/// The device is removed with every other entry of the same device (same key and name,
/// see [`DeviceRegistry::device_group_ids`]), in one registry edit: the UI shows them as
/// one row, so removing that row must not leave its older enrollments behind. The group
/// is resolved on the registry just fetched, and the call is refused if it contains
/// `self_device_id`: removing the current device goes through sign out instead.
pub async fn remove_device(
    transport: &dyn LaneTransport,
    state: &dyn SyncStateStore,
    bundle: &AccountKeyBundle,
    account_id: &str,
    device_id: &str,
    self_device_id: &str,
) -> std::result::Result<DeviceRegistry, SyncError> {
    let current = fetch_and_adopt(transport, state, account_id, bundle)
        .await?
        .ok_or_else(|| SyncError::Registry("no registry to remove from".to_string()))?;

    let group = current.registry.device_group_ids(device_id);
    if group.iter().any(|id| id == self_device_id) {
        return Err(SyncError::Registry(
            "cannot remove the current device; use sign out instead".to_string(),
        ));
    }
    let group: Vec<&str> = group.iter().map(String::as_str).collect();
    let updated = current.registry.without_devices(&group);
    publish_updated_registry(
        transport,
        state,
        bundle,
        account_id,
        &updated,
        current.sealed,
    )
    .await?;
    Ok(updated)
}

/// Push again, under this device's id, what the devices in `leaving` sent to the
/// account and this device received: rows, deletions and covers. Returns how many
/// lanes were pushed.
///
/// A device only ever pushes what it wrote, so an entity written on a device and
/// never edited elsewhere exists on the hub in that device's lanes alone. Once the
/// device is out of the signed registry those lanes are ignored (H3), and a device
/// that has not read them yet never gets the entity. Run before the registry is
/// republished, this puts the same content in the lanes of a device that stays.
///
/// What to take over is read from the anti-rollback floors: this device holds one
/// for every lane it applied, under the device that pushed it. Only what this device
/// actually applied can be taken over; the caller syncs first.
///
/// A row lane carries the entity's current state at this device's clock, exactly
/// as a lane it pushes for its own edit. A cover is pushed one tick below the clock
/// of the lane it came from, with the bytes as received: it reaches a device that
/// holds no cover for the book, and a device that has the original keeps it. A
/// build older than the latest-cover-wins rule writes the copy over the original,
/// which changes nothing since the bytes are the same.
pub async fn take_over_lanes(
    transport: &dyn LaneTransport,
    engine: &dyn MergeEngine,
    bundle: &AccountKeyBundle,
    state: &dyn SyncStateStore,
    ctx: &SyncContext,
    leaving: &[String],
    cover_source: &dyn CoverSource,
) -> std::result::Result<usize, SyncError> {
    let taken = state.lanes_applied_from(&ctx.account_id, leaving).await?;
    if taken.is_empty() {
        return Ok(0);
    }
    let account_aad = ctx.account_id.as_bytes();
    let device_id_bytes = ctx.device_id.as_bytes();

    let keep = |entity: &EntityRef| {
        taken.contains(&bundle.opaque_id_b64(&entity.entity_type, &entity.entity_uuid))
    };
    let changes = engine
        .received_changes(&keep)
        .await
        .map_err(|e| SyncError::Merge(e.0))?;
    let mut lanes = Vec::with_capacity(changes.len());
    for change in changes {
        lanes.push(seal_lane(
            bundle,
            account_aad,
            device_id_bytes,
            change.entity.entity_type,
            change.entity.entity_uuid,
            change.deleted,
            change.changeset,
            change.hlc,
        )?);
    }

    for book_uuid in cover_source.received_cover_books().await? {
        let opaque_id = bundle.opaque_id_b64(COVER_ENTITY_TYPE, &book_uuid);
        if !taken.contains(&opaque_id) {
            continue;
        }
        // The cover held is the freshest lane seen for the book: take it over when
        // no device staying in the account pushes that lane. Its author is leaving,
        // or left earlier and the cover reached this device through the copy a
        // leaving device had taken over.
        let Some((hlc, author)) = state.highest_lane_hlc(&ctx.account_id, &opaque_id).await? else {
            continue;
        };
        let author_stays = !leaving.contains(&author)
            && ctx
                .authorized_devices
                .as_ref()
                .is_none_or(|registry| registry.is_authorized(&author));
        if author_stays {
            continue;
        }
        let Some(bytes) = cover_source.received_cover(&book_uuid).await? else {
            continue;
        };
        lanes.push(seal_lane(
            bundle,
            account_aad,
            device_id_bytes,
            COVER_ENTITY_TYPE.to_string(),
            book_uuid,
            false,
            bytes,
            hlc - 1,
        )?);
    }

    for batch in push_batches(&lanes) {
        transport.push(&ctx.device_id, batch).await?;
    }
    Ok(lanes.len())
}

/// Ciphertext a push carries at most: the lane cap alone does not bound a push of
/// covers. The hub accepts a body of 16 MiB (`AccountSyncController::MAX_PUSH_BODY_BYTES`),
/// but PHP's own default body limit is 8 MB and the request adds its envelope to
/// the blobs, so the budget stays well under both.
const MAX_PUSH_BLOB_BYTES: usize = 4 * 1024 * 1024;

/// `lanes` cut into pushes the hub accepts: at most [`MAX_LANES_PER_PUSH`] lanes
/// and [`MAX_PUSH_BLOB_BYTES`] of ciphertext each. A lane larger than the budget
/// goes alone.
fn push_batches(lanes: &[LanePush]) -> Vec<&[LanePush]> {
    let mut batches = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    for (i, lane) in lanes.iter().enumerate() {
        let size = lane.blob.as_ref().map_or(0, String::len);
        if i > start && (i - start == MAX_LANES_PER_PUSH || bytes + size > MAX_PUSH_BLOB_BYTES) {
            batches.push(&lanes[start..i]);
            (start, bytes) = (i, 0);
        }
        bytes += size;
    }
    if start < lanes.len() {
        batches.push(&lanes[start..]);
    }
    batches
}

/// What [`remove_device_keeping_its_data`] did.
pub struct DeviceRemoval {
    /// The registry published, without the device.
    pub registry: DeviceRegistry,
    /// The sync cycle run before the removal. The caller records its
    /// `pushed_covers` as it does after any cycle.
    pub sync: SyncStats,
}

/// [`remove_device`] that first keeps what the device brought to the account: a
/// full sync cycle, so this device holds everything the leaving one pushed; then
/// [`take_over_lanes`]; and only then the registry without the device. Any failure
/// before the last step leaves the device in the account, and the call can be made
/// again.
///
/// What the leaving device pushes after the cycle read its lanes is not taken over,
/// and is ignored like anything it pushes once removed.
#[allow(clippy::too_many_arguments)]
pub async fn remove_device_keeping_its_data(
    transport: &dyn LaneTransport,
    engine: &dyn MergeEngine,
    bundle: &AccountKeyBundle,
    state: &dyn SyncStateStore,
    account_id: &str,
    device_id: &str,
    self_device_id: &str,
    cover_source: &dyn CoverSource,
    cover_sink: &dyn CoverSink,
) -> std::result::Result<DeviceRemoval, SyncError> {
    let registry = refresh_authorized_devices(transport, state, account_id, bundle)
        .await?
        .ok_or_else(|| SyncError::Registry("no registry to remove from".to_string()))?;
    // Same guard as `remove_device`, before anything is pushed.
    let leaving = registry.device_group_ids(device_id);
    if leaving.iter().any(|id| id == self_device_id) {
        return Err(SyncError::Registry(
            "cannot remove the current device; use sign out instead".to_string(),
        ));
    }
    let ctx = SyncContext {
        account_id: account_id.to_string(),
        device_id: self_device_id.to_string(),
        authorized_devices: Some(registry),
    };
    let sync = sync_once_with_covers(
        transport,
        engine,
        bundle,
        state,
        &ctx,
        cover_source,
        cover_sink,
    )
    .await?;
    let taken_over = take_over_lanes(
        transport,
        engine,
        bundle,
        state,
        &ctx,
        &leaving,
        cover_source,
    )
    .await?;
    // Lanes this device could not merge have no floor: they are not taken over.
    tracing::info!(
        lanes = taken_over,
        not_merged = sync.failed,
        "took over the lanes of the device being removed"
    );
    let registry = remove_device(
        transport,
        state,
        bundle,
        account_id,
        device_id,
        self_device_id,
    )
    .await?;
    Ok(DeviceRemoval { registry, sync })
}

// ---------------------------------------------------------------------------
// SQLite-backed sync state (migration 080)
// ---------------------------------------------------------------------------

/// Production [`SyncStateStore`] over the `account_sync_state` table (migration 080).
pub struct DbSyncStateStore {
    db: DatabaseConnection,
}

impl DbSyncStateStore {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    async fn column(&self, account_id: &str, col: &str) -> std::result::Result<i64, SyncError> {
        let sql = format!("SELECT {col} AS v FROM account_sync_state WHERE account_id = ?",);
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                sql,
                [account_id.into()],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        match row {
            Some(r) => r
                .try_get::<i64>("", "v")
                .map_err(|e| SyncError::State(e.to_string())),
            None => Ok(0),
        }
    }

    async fn upsert(
        &self,
        account_id: &str,
        col: &str,
        value: i64,
    ) -> std::result::Result<(), SyncError> {
        // `col` is one of a few compile-time-fixed literals, never user input.
        //
        // A row created here is born under the ADR-056 engine, so it needs no
        // repair: `full_repush_done` is set on INSERT. Leaving it to the column
        // default (0, which is what backfills the rows that DO need repairing)
        // would make migration 092 reset the watermark on the next boot and
        // republish the whole library a second time after every enrolment. The
        // ON CONFLICT branch deliberately leaves the flag alone, so a row that
        // predates the migration keeps its pending repair.
        let sql = format!(
            "INSERT INTO account_sync_state (account_id, {col}, last_synced_at, full_repush_done) \
             VALUES (?, ?, datetime('now'), 1) \
             ON CONFLICT(account_id) DO UPDATE SET {col} = excluded.{col}, \
             last_synced_at = datetime('now')",
        );
        self.db
            .execute(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                sql,
                [account_id.into(), value.into()],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        Ok(())
    }
}

#[async_trait]
impl SyncStateStore for DbSyncStateStore {
    async fn pull_cursor(&self, account_id: &str) -> std::result::Result<i64, SyncError> {
        self.column(account_id, "pull_cursor").await
    }
    async fn set_pull_cursor(
        &self,
        account_id: &str,
        cursor: i64,
    ) -> std::result::Result<(), SyncError> {
        self.upsert(account_id, "pull_cursor", cursor).await
    }
    async fn push_version(&self, account_id: &str) -> std::result::Result<i64, SyncError> {
        self.column(account_id, "push_version").await
    }
    async fn set_push_version(
        &self,
        account_id: &str,
        version: i64,
    ) -> std::result::Result<(), SyncError> {
        self.upsert(account_id, "push_version", version).await
    }
    async fn registry_seq(&self, account_id: &str) -> std::result::Result<i64, SyncError> {
        self.column(account_id, "registry_seq").await
    }
    async fn set_registry_seq(
        &self,
        account_id: &str,
        seq: i64,
    ) -> std::result::Result<(), SyncError> {
        self.upsert(account_id, "registry_seq", seq).await
    }
    async fn registry_blob(
        &self,
        account_id: &str,
    ) -> std::result::Result<Option<Vec<u8>>, SyncError> {
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "SELECT registry_blob AS v FROM account_sync_state WHERE account_id = ?",
                [account_id.into()],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        match row {
            Some(r) => r
                .try_get::<Option<Vec<u8>>>("", "v")
                .map_err(|e| SyncError::State(e.to_string())),
            None => Ok(None),
        }
    }
    async fn store_registry(
        &self,
        account_id: &str,
        seq: i64,
        blob: &[u8],
    ) -> std::result::Result<(), SyncError> {
        // `full_repush_done` is set on INSERT for the reason given on `upsert`.
        self.db
            .execute(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "INSERT INTO account_sync_state \
                 (account_id, registry_seq, registry_blob, last_synced_at, full_repush_done) \
                 VALUES (?, ?, ?, datetime('now'), 1) \
                 ON CONFLICT(account_id) DO UPDATE SET \
                 registry_seq = excluded.registry_seq, \
                 registry_blob = excluded.registry_blob, \
                 last_synced_at = datetime('now')",
                [account_id.into(), seq.into(), blob.to_vec().into()],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        Ok(())
    }
    async fn replicated_set_fingerprint(
        &self,
        account_id: &str,
    ) -> std::result::Result<i64, SyncError> {
        self.column(account_id, "replicated_set_fingerprint").await
    }
    async fn set_replicated_set_fingerprint(
        &self,
        account_id: &str,
        fingerprint: i64,
    ) -> std::result::Result<(), SyncError> {
        self.upsert(account_id, "replicated_set_fingerprint", fingerprint)
            .await
    }

    async fn peer_cursor(
        &self,
        account_id: &str,
        peer_device_id: &str,
    ) -> std::result::Result<PeerCursor, SyncError> {
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "SELECT row_version, cover_hlc FROM account_peer_cursor \
                 WHERE account_id = ? AND peer_device_id = ?",
                [account_id.into(), peer_device_id.into()],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        let Some(r) = row else {
            return Ok(PeerCursor::default());
        };
        Ok(PeerCursor {
            row_version: r
                .try_get("", "row_version")
                .map_err(|e| SyncError::State(e.to_string()))?,
            cover_hlc: r
                .try_get("", "cover_hlc")
                .map_err(|e| SyncError::State(e.to_string()))?,
        })
    }

    async fn set_peer_cursor(
        &self,
        account_id: &str,
        peer_device_id: &str,
        cursor: PeerCursor,
    ) -> std::result::Result<(), SyncError> {
        // A plain overwrite, not a MAX: the requester stores what the peer
        // answered, and a peer whose clock went back (a restored database)
        // must be able to bring the cursor down with it.
        self.db
            .execute(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "INSERT INTO account_peer_cursor \
                 (account_id, peer_device_id, row_version, cover_hlc, updated_at) \
                 VALUES (?, ?, ?, ?, datetime('now')) \
                 ON CONFLICT(account_id, peer_device_id) DO UPDATE SET \
                 row_version = excluded.row_version, cover_hlc = excluded.cover_hlc, \
                 resume_version = NULL, resume_table = NULL, resume_key = NULL, \
                 updated_at = datetime('now')",
                [
                    account_id.into(),
                    peer_device_id.into(),
                    cursor.row_version.into(),
                    cursor.cover_hlc.into(),
                ],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        Ok(())
    }

    async fn peer_resume(
        &self,
        account_id: &str,
        peer_device_id: &str,
    ) -> std::result::Result<Option<ChangeCursor>, SyncError> {
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "SELECT resume_version, resume_table, resume_key FROM account_peer_cursor \
                 WHERE account_id = ? AND peer_device_id = ?",
                [account_id.into(), peer_device_id.into()],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        let Some(r) = row else {
            return Ok(None);
        };
        let state = |e: sea_orm::DbErr| SyncError::State(e.to_string());
        let Some(version) = r
            .try_get::<Option<i64>>("", "resume_version")
            .map_err(state)?
        else {
            return Ok(None);
        };
        let table = r
            .try_get::<Option<String>>("", "resume_table")
            .map_err(state)?;
        let key = r
            .try_get::<Option<Vec<u8>>>("", "resume_key")
            .map_err(state)?;
        Ok(Some(ChangeCursor {
            version,
            last: table.zip(key),
        }))
    }

    async fn set_peer_resume(
        &self,
        account_id: &str,
        peer_device_id: &str,
        cursor: Option<&ChangeCursor>,
    ) -> std::result::Result<(), SyncError> {
        let (version, table, key) = match cursor {
            Some(c) => (
                Some(c.version),
                c.last.as_ref().map(|(table, _)| table.clone()),
                c.last.as_ref().map(|(_, key)| key.clone()),
            ),
            None => (None, None, None),
        };
        self.db
            .execute(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "INSERT INTO account_peer_cursor \
                 (account_id, peer_device_id, resume_version, resume_table, resume_key, \
                  updated_at) \
                 VALUES (?, ?, ?, ?, ?, datetime('now')) \
                 ON CONFLICT(account_id, peer_device_id) DO UPDATE SET \
                 resume_version = excluded.resume_version, \
                 resume_table = excluded.resume_table, \
                 resume_key = excluded.resume_key, \
                 updated_at = datetime('now')",
                [
                    account_id.into(),
                    peer_device_id.into(),
                    version.into(),
                    table.into(),
                    key.into(),
                ],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        Ok(())
    }

    async fn reset_peer_cursors(&self, account_id: &str) -> std::result::Result<(), SyncError> {
        self.db
            .execute(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "DELETE FROM account_peer_cursor WHERE account_id = ?",
                [account_id.into()],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        Ok(())
    }

    async fn lane_hlc(
        &self,
        account_id: &str,
        opaque_id: &str,
        device_id: &str,
    ) -> std::result::Result<i64, SyncError> {
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "SELECT last_hlc AS v FROM account_lane_hlc \
                 WHERE account_id = ? AND opaque_id = ? AND device_id = ?",
                [account_id.into(), opaque_id.into(), device_id.into()],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        match row {
            Some(r) => r
                .try_get::<i64>("", "v")
                .map_err(|e| SyncError::State(e.to_string())),
            None => Ok(0),
        }
    }

    async fn set_lane_hlc(
        &self,
        account_id: &str,
        opaque_id: &str,
        device_id: &str,
        hlc: i64,
    ) -> std::result::Result<(), SyncError> {
        self.db
            .execute(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                // The floor is monotonic: take MAX so it can never regress, even if two
                // sync cycles for the same account interleave their reads and writes (the
                // single-threaded caller already only raises it; this hardens the invariant
                // at the storage layer for when concurrent triggers are wired).
                "INSERT INTO account_lane_hlc \
                 (account_id, opaque_id, device_id, last_hlc, updated_at) \
                 VALUES (?, ?, ?, ?, datetime('now')) \
                 ON CONFLICT(account_id, opaque_id, device_id) DO UPDATE SET \
                 last_hlc = MAX(account_lane_hlc.last_hlc, excluded.last_hlc), \
                 updated_at = datetime('now')",
                [
                    account_id.into(),
                    opaque_id.into(),
                    device_id.into(),
                    hlc.into(),
                ],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        Ok(())
    }

    async fn lanes_applied_from(
        &self,
        account_id: &str,
        device_ids: &[String],
    ) -> std::result::Result<std::collections::HashSet<String>, SyncError> {
        if device_ids.is_empty() {
            return Ok(Default::default());
        }
        let placeholders = vec!["?"; device_ids.len()].join(", ");
        let mut values: Vec<sea_orm::Value> = vec![account_id.into()];
        values.extend(device_ids.iter().map(|id| id.as_str().into()));
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                format!(
                    "SELECT DISTINCT opaque_id FROM account_lane_hlc \
                     WHERE account_id = ? AND device_id IN ({placeholders})"
                ),
                values,
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        rows.iter()
            .map(|r| {
                r.try_get::<String>("", "opaque_id")
                    .map_err(|e| SyncError::State(e.to_string()))
            })
            .collect()
    }

    async fn highest_lane_hlc(
        &self,
        account_id: &str,
        opaque_id: &str,
    ) -> std::result::Result<Option<(i64, String)>, SyncError> {
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "SELECT last_hlc, device_id FROM account_lane_hlc \
                 WHERE account_id = ? AND opaque_id = ? \
                 ORDER BY last_hlc DESC, device_id DESC LIMIT 1",
                [account_id.into(), opaque_id.into()],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        row.map(|r| {
            Ok((
                r.try_get::<i64>("", "last_hlc")
                    .map_err(|e| SyncError::State(e.to_string()))?,
                r.try_get::<String>("", "device_id")
                    .map_err(|e| SyncError::State(e.to_string()))?,
            ))
        })
        .transpose()
    }

    async fn pending_lanes(
        &self,
        account_id: &str,
    ) -> std::result::Result<Vec<(PendingLane, i64)>, SyncError> {
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                // Oldest first: an upsert keeps the row's rowid, so a lane that has
                // been waiting the longest is retried first, cycle after cycle.
                //
                // The anti-rollback floor is joined in rather than read per entry:
                // a saturated queue would otherwise cost one extra query per lane
                // on every cycle. LEFT JOIN because a lane whose blob has never been
                // applied has no floor row at all, which reads as 0.
                "SELECT p.opaque_id, p.device_id, p.entity_type, p.entity_uuid, \
                 p.deleted, p.changeset, p.hlc, p.attempts, \
                 COALESCE(h.last_hlc, 0) AS floor \
                 FROM account_pending_lane p \
                 LEFT JOIN account_lane_hlc h \
                 ON h.account_id = p.account_id AND h.opaque_id = p.opaque_id \
                 AND h.device_id = p.device_id \
                 WHERE p.account_id = ? ORDER BY p.rowid",
                [account_id.into()],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        rows.into_iter()
            .map(
                |r| -> std::result::Result<(PendingLane, i64), sea_orm::DbErr> {
                    Ok((
                        PendingLane {
                            opaque_id: r.try_get("", "opaque_id")?,
                            device_id: r.try_get("", "device_id")?,
                            entity: EntityRef {
                                entity_type: r.try_get("", "entity_type")?,
                                entity_uuid: r.try_get("", "entity_uuid")?,
                            },
                            deleted: r.try_get::<i64>("", "deleted")? != 0,
                            changeset: r.try_get("", "changeset")?,
                            hlc: r.try_get("", "hlc")?,
                            attempts: r.try_get("", "attempts")?,
                        },
                        r.try_get("", "floor")?,
                    ))
                },
            )
            .collect::<std::result::Result<Vec<_>, sea_orm::DbErr>>()
            .map_err(|e| SyncError::State(e.to_string()))
    }

    async fn put_pending_lane(
        &self,
        account_id: &str,
        lane: &PendingLane,
    ) -> std::result::Result<(), SyncError> {
        self.db
            .execute(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                // One row per lane: a newer blob replaces the older one exactly as it
                // does in the hub's snapshot store, so the queue can never accumulate
                // several generations of the same entity. `first_seen_at` survives the
                // replacement, so how long a lane has been stuck stays readable.
                "INSERT INTO account_pending_lane \
                 (account_id, opaque_id, device_id, entity_type, entity_uuid, deleted, \
                 changeset, hlc, attempts, first_seen_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, datetime('now'), datetime('now')) \
                 ON CONFLICT(account_id, opaque_id, device_id) DO UPDATE SET \
                 entity_type = excluded.entity_type, entity_uuid = excluded.entity_uuid, \
                 deleted = excluded.deleted, changeset = excluded.changeset, \
                 hlc = excluded.hlc, attempts = excluded.attempts, \
                 updated_at = datetime('now')",
                [
                    account_id.into(),
                    lane.opaque_id.clone().into(),
                    lane.device_id.clone().into(),
                    lane.entity.entity_type.clone().into(),
                    lane.entity.entity_uuid.clone().into(),
                    i64::from(lane.deleted).into(),
                    lane.changeset.clone().into(),
                    lane.hlc.into(),
                    lane.attempts.into(),
                ],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        Ok(())
    }

    async fn drop_pending_lane(
        &self,
        account_id: &str,
        opaque_id: &str,
        device_id: &str,
    ) -> std::result::Result<(), SyncError> {
        self.db
            .execute(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "DELETE FROM account_pending_lane \
                 WHERE account_id = ? AND opaque_id = ? AND device_id = ?",
                [account_id.into(), opaque_id.into(), device_id.into()],
            ))
            .await
            .map_err(|e| SyncError::State(e.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::Mutex;

    // --- in-memory sync state ---

    #[derive(Default)]
    struct MemState {
        pull: Mutex<HashMap<String, i64>>,
        push: Mutex<HashMap<String, i64>>,
        registry: Mutex<HashMap<String, i64>>,
        registry_blobs: Mutex<HashMap<String, Vec<u8>>>,
        fingerprint: Mutex<HashMap<String, i64>>,
        // key: (account_id, opaque_id, device_id) -> last applied HLC.
        lane: Mutex<HashMap<(String, String, String), i64>>,
        // Retry queue (ADR-058), insertion-ordered like the SQLite one.
        pending: Mutex<Vec<(String, PendingLane)>>,
        // key: (account_id, peer_device_id) -> local-network cursor.
        peers: Mutex<HashMap<(String, String), PeerCursor>>,
        // key: (account_id, peer_device_id) -> where a copy in flight stands.
        resumes: Mutex<HashMap<(String, String), ChangeCursor>>,
    }

    #[async_trait]
    impl SyncStateStore for MemState {
        async fn pull_cursor(&self, account_id: &str) -> std::result::Result<i64, SyncError> {
            Ok(*self.pull.lock().unwrap().get(account_id).unwrap_or(&0))
        }
        async fn set_pull_cursor(
            &self,
            account_id: &str,
            c: i64,
        ) -> std::result::Result<(), SyncError> {
            self.pull.lock().unwrap().insert(account_id.to_string(), c);
            Ok(())
        }
        async fn push_version(&self, account_id: &str) -> std::result::Result<i64, SyncError> {
            Ok(*self.push.lock().unwrap().get(account_id).unwrap_or(&0))
        }
        async fn set_push_version(
            &self,
            account_id: &str,
            v: i64,
        ) -> std::result::Result<(), SyncError> {
            self.push.lock().unwrap().insert(account_id.to_string(), v);
            Ok(())
        }
        async fn registry_seq(&self, account_id: &str) -> std::result::Result<i64, SyncError> {
            Ok(*self.registry.lock().unwrap().get(account_id).unwrap_or(&0))
        }
        async fn set_registry_seq(
            &self,
            account_id: &str,
            seq: i64,
        ) -> std::result::Result<(), SyncError> {
            self.registry
                .lock()
                .unwrap()
                .insert(account_id.to_string(), seq);
            Ok(())
        }
        async fn registry_blob(
            &self,
            account_id: &str,
        ) -> std::result::Result<Option<Vec<u8>>, SyncError> {
            Ok(self.registry_blobs.lock().unwrap().get(account_id).cloned())
        }
        async fn store_registry(
            &self,
            account_id: &str,
            seq: i64,
            blob: &[u8],
        ) -> std::result::Result<(), SyncError> {
            self.registry
                .lock()
                .unwrap()
                .insert(account_id.to_string(), seq);
            self.registry_blobs
                .lock()
                .unwrap()
                .insert(account_id.to_string(), blob.to_vec());
            Ok(())
        }
        async fn replicated_set_fingerprint(
            &self,
            account_id: &str,
        ) -> std::result::Result<i64, SyncError> {
            Ok(*self
                .fingerprint
                .lock()
                .unwrap()
                .get(account_id)
                .unwrap_or(&0))
        }
        async fn set_replicated_set_fingerprint(
            &self,
            account_id: &str,
            fingerprint: i64,
        ) -> std::result::Result<(), SyncError> {
            self.fingerprint
                .lock()
                .unwrap()
                .insert(account_id.to_string(), fingerprint);
            Ok(())
        }
        async fn peer_cursor(
            &self,
            account_id: &str,
            peer_device_id: &str,
        ) -> std::result::Result<PeerCursor, SyncError> {
            let key = (account_id.to_string(), peer_device_id.to_string());
            Ok(self
                .peers
                .lock()
                .unwrap()
                .get(&key)
                .copied()
                .unwrap_or_default())
        }
        async fn set_peer_cursor(
            &self,
            account_id: &str,
            peer_device_id: &str,
            cursor: PeerCursor,
        ) -> std::result::Result<(), SyncError> {
            let key = (account_id.to_string(), peer_device_id.to_string());
            self.resumes.lock().unwrap().remove(&key);
            self.peers.lock().unwrap().insert(key, cursor);
            Ok(())
        }
        async fn peer_resume(
            &self,
            account_id: &str,
            peer_device_id: &str,
        ) -> std::result::Result<Option<ChangeCursor>, SyncError> {
            let key = (account_id.to_string(), peer_device_id.to_string());
            Ok(self.resumes.lock().unwrap().get(&key).cloned())
        }
        async fn set_peer_resume(
            &self,
            account_id: &str,
            peer_device_id: &str,
            cursor: Option<&ChangeCursor>,
        ) -> std::result::Result<(), SyncError> {
            let key = (account_id.to_string(), peer_device_id.to_string());
            match cursor {
                Some(c) => self.resumes.lock().unwrap().insert(key, c.clone()),
                None => self.resumes.lock().unwrap().remove(&key),
            };
            Ok(())
        }
        async fn reset_peer_cursors(&self, account_id: &str) -> std::result::Result<(), SyncError> {
            self.peers
                .lock()
                .unwrap()
                .retain(|(acct, _), _| acct != account_id);
            self.resumes
                .lock()
                .unwrap()
                .retain(|(acct, _), _| acct != account_id);
            Ok(())
        }
        async fn lane_hlc(
            &self,
            account_id: &str,
            opaque_id: &str,
            device_id: &str,
        ) -> std::result::Result<i64, SyncError> {
            let key = (
                account_id.to_string(),
                opaque_id.to_string(),
                device_id.to_string(),
            );
            Ok(*self.lane.lock().unwrap().get(&key).unwrap_or(&0))
        }
        async fn set_lane_hlc(
            &self,
            account_id: &str,
            opaque_id: &str,
            device_id: &str,
            hlc: i64,
        ) -> std::result::Result<(), SyncError> {
            let key = (
                account_id.to_string(),
                opaque_id.to_string(),
                device_id.to_string(),
            );
            self.lane.lock().unwrap().insert(key, hlc);
            Ok(())
        }
        async fn lanes_applied_from(
            &self,
            account_id: &str,
            device_ids: &[String],
        ) -> std::result::Result<std::collections::HashSet<String>, SyncError> {
            Ok(self
                .lane
                .lock()
                .unwrap()
                .keys()
                .filter(|(acct, _, device)| acct == account_id && device_ids.contains(device))
                .map(|(_, oid, _)| oid.clone())
                .collect())
        }
        async fn highest_lane_hlc(
            &self,
            account_id: &str,
            opaque_id: &str,
        ) -> std::result::Result<Option<(i64, String)>, SyncError> {
            Ok(self
                .lane
                .lock()
                .unwrap()
                .iter()
                .filter(|((acct, oid, _), _)| acct == account_id && oid == opaque_id)
                .map(|((_, _, device), hlc)| (*hlc, device.clone()))
                .max())
        }

        async fn pending_lanes(
            &self,
            account_id: &str,
        ) -> std::result::Result<Vec<(PendingLane, i64)>, SyncError> {
            let floors = self.lane.lock().unwrap();
            Ok(self
                .pending
                .lock()
                .unwrap()
                .iter()
                .filter(|(acct, _)| acct == account_id)
                .map(|(_, lane)| {
                    let key = (
                        account_id.to_string(),
                        lane.opaque_id.clone(),
                        lane.device_id.clone(),
                    );
                    (lane.clone(), *floors.get(&key).unwrap_or(&0))
                })
                .collect())
        }

        async fn put_pending_lane(
            &self,
            account_id: &str,
            lane: &PendingLane,
        ) -> std::result::Result<(), SyncError> {
            let mut queue = self.pending.lock().unwrap();
            match queue.iter_mut().find(|(acct, l)| {
                acct == account_id && l.opaque_id == lane.opaque_id && l.device_id == lane.device_id
            }) {
                Some((_, existing)) => *existing = lane.clone(),
                None => queue.push((account_id.to_string(), lane.clone())),
            }
            Ok(())
        }

        async fn drop_pending_lane(
            &self,
            account_id: &str,
            opaque_id: &str,
            device_id: &str,
        ) -> std::result::Result<(), SyncError> {
            self.pending.lock().unwrap().retain(|(acct, l)| {
                acct != account_id || l.opaque_id != opaque_id || l.device_id != device_id
            });
            Ok(())
        }
    }

    // --- in-memory stateful hub (mirrors the ADR-043 lane semantics) ---

    #[derive(Default, Clone)]
    struct HubLane {
        device_id: String,
        change_seq: i64,
        deleted: bool,
        size_bucket: i64,
        blob: Option<String>,
    }

    #[derive(Default)]
    struct MemHub {
        // key: (opaque_id, device_id)
        lanes: Mutex<HashMap<(String, String), HubLane>>,
        seq: Mutex<i64>,
        // Opaque signed registry blob (standard base64) + the hub's own monotonic counter.
        registry_blob: Mutex<Option<String>>,
        registry_seq: Mutex<i64>,
    }

    #[async_trait]
    impl LaneTransport for MemHub {
        async fn push(
            &self,
            device_id: &str,
            lanes: &[LanePush],
        ) -> std::result::Result<PushResponse, SyncError> {
            let mut store = self.lanes.lock().unwrap();
            let mut seq = self.seq.lock().unwrap();
            for lane in lanes {
                *seq += 1;
                store.insert(
                    (lane.opaque_id.clone(), device_id.to_string()),
                    HubLane {
                        device_id: device_id.to_string(),
                        change_seq: *seq,
                        deleted: lane.deleted,
                        size_bucket: lane.size_bucket,
                        blob: lane.blob.clone(),
                    },
                );
            }
            Ok(PushResponse {
                accepted: lanes.len() as u32,
                high_change_seq: *seq,
            })
        }

        async fn pull(
            &self,
            device_id: &str,
            cursor: i64,
            limit: u32,
        ) -> std::result::Result<PullResponse, SyncError> {
            let store = self.lanes.lock().unwrap();
            let mut rows: Vec<(&(String, String), &HubLane)> = store
                .iter()
                .filter(|(_, l)| l.change_seq > cursor && l.device_id != device_id)
                .collect();
            rows.sort_by_key(|(_, l)| l.change_seq);
            rows.truncate(limit as usize);
            let mut next = cursor;
            let lanes = rows
                .iter()
                .map(|((oid, _), l)| {
                    next = next.max(l.change_seq);
                    crate::services::account_sync_client::LanePull {
                        opaque_id: oid.clone(),
                        device_id: l.device_id.clone(),
                        change_seq: l.change_seq,
                        deleted: l.deleted,
                        size_bucket: l.size_bucket,
                        blob: l.blob.clone(),
                    }
                })
                .collect();
            Ok(PullResponse {
                lanes,
                next_cursor: next,
            })
        }

        async fn fetch_registry(&self) -> std::result::Result<RegistryResponse, SyncError> {
            Ok(RegistryResponse {
                blob: self.registry_blob.lock().unwrap().clone(),
                registry_seq: *self.registry_seq.lock().unwrap(),
            })
        }

        async fn publish_registry(&self, blob_b64: &str) -> std::result::Result<i64, SyncError> {
            // The hub stores the blob opaquely and bumps its own counter (no CAS).
            let mut seq = self.registry_seq.lock().unwrap();
            *seq += 1;
            *self.registry_blob.lock().unwrap() = Some(blob_b64.to_string());
            Ok(*seq)
        }
    }

    // --- in-memory entity-level LWW merge engine ---

    #[derive(Clone)]
    struct Record {
        value: String,
        // Hybrid clock: (counter, device) compared lexicographically.
        hlc: (i64, String),
        deleted: bool,
        // local db_version when this record last changed locally.
        local_version: i64,
    }

    #[derive(Serialize, Deserialize)]
    struct FakeChangeset {
        value: String,
        hlc_counter: i64,
        hlc_device: String,
    }

    struct FakeEngine {
        device: String,
        clock: Mutex<i64>,
        version: Mutex<i64>,
        store: Mutex<HashMap<String, Record>>, // uuid -> record
        // Records every (entity_type, entity_uuid) sync_once passed to
        // repair_after_apply, so a test can assert the hook fires per applied change.
        repaired: Mutex<Vec<(String, String)>>,
        // What `replicated_set_fingerprint` answers; `None` like an engine without
        // a fixed table set, unless a test plays an upgrade.
        fingerprint: Mutex<Option<i64>>,
    }

    impl FakeEngine {
        fn new(device: &str) -> Self {
            Self {
                device: device.to_string(),
                clock: Mutex::new(0),
                version: Mutex::new(0),
                store: Mutex::new(HashMap::new()),
                repaired: Mutex::new(Vec::new()),
                fingerprint: Mutex::new(None),
            }
        }

        /// Local edit (book entity), bumping both the HLC and the local version.
        fn edit(&self, uuid: &str, value: &str, deleted: bool) {
            let mut clock = self.clock.lock().unwrap();
            *clock += 1;
            let mut version = self.version.lock().unwrap();
            *version += 1;
            self.store.lock().unwrap().insert(
                uuid.to_string(),
                Record {
                    value: value.to_string(),
                    hlc: (*clock, self.device.clone()),
                    deleted,
                    local_version: *version,
                },
            );
        }

        fn snapshot(&self) -> Vec<(String, String, bool)> {
            let mut out: Vec<_> = self
                .store
                .lock()
                .unwrap()
                .iter()
                .map(|(k, r)| (k.clone(), r.value.clone(), r.deleted))
                .collect();
            out.sort();
            out
        }
    }

    #[async_trait]
    impl MergeEngine for FakeEngine {
        async fn local_version(&self) -> std::result::Result<i64, MergeEngineError> {
            Ok(*self.version.lock().unwrap())
        }

        async fn changes_since(
            &self,
            since: i64,
        ) -> std::result::Result<Vec<OutboundChange>, MergeEngineError> {
            let store = self.store.lock().unwrap();
            let mut out = Vec::new();
            for (uuid, rec) in store.iter() {
                if rec.local_version > since {
                    let cs = FakeChangeset {
                        value: rec.value.clone(),
                        hlc_counter: rec.hlc.0,
                        hlc_device: rec.hlc.1.clone(),
                    };
                    out.push(OutboundChange {
                        entity: EntityRef {
                            entity_type: "book".to_string(),
                            entity_uuid: uuid.clone(),
                        },
                        deleted: rec.deleted,
                        changeset: rmp_serde::to_vec(&cs).unwrap(),
                        // The HLC counter is monotonic per device, so each re-edit of an
                        // entity pushes a strictly higher lane HLC (anti-rollback).
                        hlc: rec.hlc.0,
                    });
                }
            }
            Ok(out)
        }

        async fn apply(
            &self,
            change: &InboundChange,
        ) -> std::result::Result<ApplyOutcome, MergeEngineError> {
            let cs: FakeChangeset = rmp_serde::from_slice(&change.changeset)
                .map_err(|e| MergeEngineError(e.to_string()))?;
            let incoming = (cs.hlc_counter, cs.hlc_device.clone());
            let mut clock = self.clock.lock().unwrap();
            // Advance our clock past anything we have seen (HLC receive rule).
            *clock = (*clock).max(cs.hlc_counter);
            drop(clock);

            let mut store = self.store.lock().unwrap();
            let take = match store.get(&change.entity.entity_uuid) {
                Some(existing) => incoming > existing.hlc, // last-write-wins
                None => true,
            };
            if take {
                // Applying a remote change must NOT bump local_version, or it would
                // be re-pushed as if it were a local edit (echo loop).
                store.insert(
                    change.entity.entity_uuid.clone(),
                    Record {
                        value: cs.value,
                        hlc: incoming,
                        deleted: change.deleted,
                        local_version: 0,
                    },
                );
            }
            // The fake stores a whole value, so a partial row cannot arise here.
            Ok(ApplyOutcome::complete())
        }

        async fn repair_after_apply(
            &self,
            entity_type: &str,
            entity_uuid: &str,
        ) -> std::result::Result<(), MergeEngineError> {
            self.repaired
                .lock()
                .unwrap()
                .push((entity_type.to_string(), entity_uuid.to_string()));
            Ok(())
        }

        fn replicated_set_fingerprint(&self) -> Option<i64> {
            *self.fingerprint.lock().unwrap()
        }
    }

    fn ctx(device: &str) -> SyncContext {
        SyncContext {
            account_id: "acct-1".to_string(),
            device_id: device.to_string(),
            authorized_devices: None,
        }
    }

    /// Build a registry authorizing exactly `device_ids` (the in-memory H3 check uses
    /// `is_authorized` directly; sign/verify is covered in the device_registry tests).
    fn registry_for(device_ids: &[&str]) -> DeviceRegistry {
        use crate::crypto::device_registry::DeviceEntry;
        let devices = device_ids
            .iter()
            .map(|id| DeviceEntry {
                device_id: id.to_string(),
                ed25519_pk: [0u8; 32],
                x25519_pk: [0u8; 32],
                name: id.to_string(),
            })
            .collect();
        DeviceRegistry {
            account_id: "acct-1".to_string(),
            registry_seq: 1,
            devices,
        }
    }

    /// A cover source/sink that hands out a preset list and records what it is
    /// asked to write. Lets one test push covers from device A and capture what
    /// device B persists (ADR-046).
    #[derive(Default)]
    struct CollectingCovers {
        to_push: Mutex<Vec<OutboundCover>>,
        written: Mutex<Vec<(String, Vec<u8>, i64)>>,
        // The covers this device put there itself, by book uuid, with their clock.
        own: Mutex<HashMap<String, i64>>,
        // The covers this device holds from another device, by book uuid.
        received: Mutex<HashMap<String, Vec<u8>>>,
    }

    #[async_trait]
    impl CoverSource for CollectingCovers {
        async fn pending_covers(&self) -> std::result::Result<Vec<OutboundCover>, SyncError> {
            Ok(self.to_push.lock().unwrap().clone())
        }
        async fn received_cover_books(&self) -> std::result::Result<Vec<String>, SyncError> {
            Ok(self.received.lock().unwrap().keys().cloned().collect())
        }
        async fn received_cover(
            &self,
            book_uuid: &str,
        ) -> std::result::Result<Option<Vec<u8>>, SyncError> {
            Ok(self.received.lock().unwrap().get(book_uuid).cloned())
        }
    }

    #[async_trait]
    impl CoverSink for CollectingCovers {
        async fn write_cover(
            &self,
            book_uuid: &str,
            bytes: &[u8],
            hlc: i64,
        ) -> std::result::Result<(), SyncError> {
            self.written
                .lock()
                .unwrap()
                .push((book_uuid.to_string(), bytes.to_vec(), hlc));
            Ok(())
        }
        async fn local_cover_hlc(
            &self,
            book_uuid: &str,
        ) -> std::result::Result<Option<i64>, SyncError> {
            Ok(self.own.lock().unwrap().get(book_uuid).copied())
        }
    }

    /// A [`FakeEngine`] wrapper that refuses to merge (or to repair after merging)
    /// what it is told to. Stands in for any engine-level refusal; the error text is
    /// the one a real device produced when its cr-sqlite connection had been
    /// released out from under the merge (ADR-056).
    ///
    /// The refusals live behind a `Mutex` so a test can lift them mid-run
    /// ([`RejectingEngine::heal`]): a refusal that clears is what tells a transient
    /// failure apart from a definitive one (ADR-058), and the retry queue exists
    /// precisely for the first.
    struct RejectingEngine {
        inner: FakeEngine,
        /// Refuse to apply this entity uuid.
        reject_apply: Mutex<Option<String>>,
        /// Refuse the post-merge repair of this entity uuid.
        reject_repair: Mutex<Option<String>>,
        /// Refuse to apply any changeset carrying this value, whatever its entity.
        /// Lets a test refuse one GENERATION of an entity and accept the next.
        reject_value: Mutex<Option<String>>,
        /// Refuse everything, for the queue-cap test.
        reject_all: Mutex<bool>,
        /// An entity type this engine does not replicate, standing in for a
        /// build that predates it (see [`MergeEngine::knows`]).
        unknown_type: Mutex<Option<String>>,
    }

    impl RejectingEngine {
        /// A wrapper that refuses nothing yet.
        fn wrapping(device: &str) -> Self {
            Self {
                inner: FakeEngine::new(device),
                reject_apply: Mutex::new(None),
                reject_repair: Mutex::new(None),
                reject_value: Mutex::new(None),
                reject_all: Mutex::new(false),
                unknown_type: Mutex::new(None),
            }
        }

        fn rejecting_apply(device: &str, uuid: &str) -> Self {
            let engine = Self::wrapping(device);
            *engine.reject_apply.lock().unwrap() = Some(uuid.to_string());
            engine
        }

        fn rejecting_repair(device: &str, uuid: &str) -> Self {
            let engine = Self::wrapping(device);
            *engine.reject_repair.lock().unwrap() = Some(uuid.to_string());
            engine
        }

        fn rejecting_value(device: &str, value: &str) -> Self {
            let engine = Self::wrapping(device);
            *engine.reject_value.lock().unwrap() = Some(value.to_string());
            engine
        }

        fn rejecting_everything(device: &str) -> Self {
            let engine = Self::wrapping(device);
            *engine.reject_all.lock().unwrap() = true;
            engine
        }

        /// Lift every refusal: the transient cause cleared.
        fn heal(&self) {
            *self.reject_apply.lock().unwrap() = None;
            *self.reject_repair.lock().unwrap() = None;
            *self.reject_value.lock().unwrap() = None;
            *self.reject_all.lock().unwrap() = false;
        }
    }

    #[async_trait]
    impl MergeEngine for RejectingEngine {
        async fn local_version(&self) -> std::result::Result<i64, MergeEngineError> {
            self.inner.local_version().await
        }

        async fn changes_since(
            &self,
            since: i64,
        ) -> std::result::Result<Vec<OutboundChange>, MergeEngineError> {
            self.inner.changes_since(since).await
        }

        async fn apply(
            &self,
            change: &InboundChange,
        ) -> std::result::Result<ApplyOutcome, MergeEngineError> {
            let value_refused =
                self.reject_value
                    .lock()
                    .unwrap()
                    .as_deref()
                    .is_some_and(|refused| {
                        rmp_serde::from_slice::<FakeChangeset>(&change.changeset)
                            .is_ok_and(|cs| cs.value == refused)
                    });
            if *self.reject_all.lock().unwrap()
                || value_refused
                || self.reject_apply.lock().unwrap().as_deref()
                    == Some(change.entity.entity_uuid.as_str())
            {
                return Err(MergeEngineError(
                    "error returned from database: (code: 1) Failed to update CRR table information"
                        .to_string(),
                ));
            }
            self.inner.apply(change).await
        }

        async fn repair_after_apply(
            &self,
            entity_type: &str,
            entity_uuid: &str,
        ) -> std::result::Result<(), MergeEngineError> {
            if self.reject_repair.lock().unwrap().as_deref() == Some(entity_uuid) {
                return Err(MergeEngineError("cascade failed".to_string()));
            }
            self.inner
                .repair_after_apply(entity_type, entity_uuid)
                .await
        }

        fn knows(&self, entity_type: &str) -> bool {
            self.unknown_type.lock().unwrap().as_deref() != Some(entity_type)
        }
    }

    /// A sink whose every write fails, to exercise cover-write error isolation.
    struct FailingCoverSink;

    #[async_trait]
    impl CoverSink for FailingCoverSink {
        async fn write_cover(
            &self,
            _book_uuid: &str,
            _bytes: &[u8],
            _hlc: i64,
        ) -> std::result::Result<(), SyncError> {
            Err(SyncError::State("disk full".to_string()))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cover_pushed_by_one_device_is_written_by_another() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = FakeEngine::new("devA");
        let eng_b = FakeEngine::new("devB");
        let state_a = MemState::default();
        let state_b = MemState::default();

        let a_covers = CollectingCovers::default();
        a_covers.to_push.lock().unwrap().push(OutboundCover {
            book_uuid: "book-1".to_string(),
            bytes: b"the-jpeg-bytes".to_vec(),
            hlc: 100,
        });
        let b_covers = CollectingCovers::default();

        // A pushes its cover lane (no row edits needed for this test).
        let a_stats = sync_once_with_covers(
            &*hub,
            &eng_a,
            &bundle,
            &state_a,
            &ctx("devA"),
            &a_covers,
            &NoopCovers {},
        )
        .await
        .unwrap();
        // The pushed cover is reported back so the caller can record it in the
        // local dedup state (ADR-046): it carries the book uuid + file mtime.
        assert_eq!(a_stats.pushed_covers, vec![("book-1".to_string(), 100)]);

        // B pulls: the cover lane goes to B's sink, never into B's merge engine.
        sync_once_with_covers(
            &*hub,
            &eng_b,
            &bundle,
            &state_b,
            &ctx("devB"),
            &NoopCovers {},
            &b_covers,
        )
        .await
        .unwrap();

        // Scope the guard so it is released before the next await below
        // (clippy `await_holding_lock` does not credit an explicit `drop`).
        {
            let written = b_covers.written.lock().unwrap();
            assert_eq!(written.len(), 1, "B should have written exactly one cover");
            assert_eq!(written[0].0, "book-1");
            assert_eq!(written[0].1, b"the-jpeg-bytes");
            assert_eq!(written[0].2, 100);
        }
        // The cover did not leak into the row-merge engine.
        assert!(
            eng_b.snapshot().is_empty(),
            "cover bytes must not become a merged entity row"
        );

        // A second sync is idempotent: the pull cursor has advanced, so B does not
        // rewrite the cover.
        sync_once_with_covers(
            &*hub,
            &eng_b,
            &bundle,
            &state_b,
            &ctx("devB"),
            &NoopCovers {},
            &b_covers,
        )
        .await
        .unwrap();
        assert_eq!(b_covers.written.lock().unwrap().len(), 1, "no rewrite");
    }

    /// Device `device` makes `book-1`'s cover at `hlc` and pushes it to the hub.
    async fn push_cover(hub: &MemHub, bundle: &AccountKeyBundle, device: &str, hlc: i64) {
        let covers = CollectingCovers::default();
        covers.to_push.lock().unwrap().push(OutboundCover {
            book_uuid: "book-1".to_string(),
            bytes: format!("from-{device}").into_bytes(),
            hlc,
        });
        sync_once_with_covers(
            hub,
            &FakeEngine::new(device),
            bundle,
            &MemState::default(),
            &ctx(device),
            &covers,
            &NoopCovers {},
        )
        .await
        .unwrap();
    }

    /// One pull by `device` into `covers`, from a hub that already holds the lanes.
    async fn pull_covers(
        hub: &MemHub,
        bundle: &AccountKeyBundle,
        state: &MemState,
        device: &str,
        covers: &CollectingCovers,
    ) {
        sync_once_with_covers(
            hub,
            &FakeEngine::new(device),
            bundle,
            state,
            &ctx(device),
            &NoopCovers {},
            covers,
        )
        .await
        .unwrap();
    }

    /// The bytes of the cover the sink was left with: the last one written.
    fn final_cover(covers: &CollectingCovers) -> Option<Vec<u8>> {
        covers.written.lock().unwrap().last().map(|w| w.1.clone())
    }

    /// Hub holding the covers `makers` made, pushed in that order (the hub serves
    /// them in the order it received them).
    async fn hub_with_covers(bundle: &AccountKeyBundle, makers: &[(&str, i64)]) -> MemHub {
        let hub = MemHub::default();
        for (device, hlc) in makers {
            push_cover(&hub, bundle, device, *hlc).await;
        }
        hub
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_devices_replacing_one_cover_leave_the_latest_whatever_the_arrival_order() {
        let bundle = AccountKeyBundle::generate();
        for order in [
            [("devA", 100), ("devB", 200)],
            [("devB", 200), ("devA", 100)],
        ] {
            let hub = hub_with_covers(&bundle, &order).await;
            let covers = CollectingCovers::default();

            pull_covers(&hub, &bundle, &MemState::default(), "devC", &covers).await;

            assert_eq!(
                final_cover(&covers).as_deref(),
                Some(&b"from-devB"[..]),
                "arrival order {order:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cover_that_lost_is_not_written_even_for_a_moment() {
        let bundle = AccountKeyBundle::generate();
        let hub = hub_with_covers(&bundle, &[("devB", 200), ("devA", 100)]).await;
        let covers = CollectingCovers::default();
        let state = MemState::default();

        pull_covers(&hub, &bundle, &state, "devC", &covers).await;

        assert_eq!(covers.written.lock().unwrap().len(), 1, "only the winner");
        // Its floor is raised all the same: the lane is settled, not retried.
        let oid = bundle.opaque_id_b64(COVER_ENTITY_TYPE, "book-1");
        assert_eq!(state.lane_hlc("acct-1", &oid, "devA").await.unwrap(), 100);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_covers_of_the_same_second_are_settled_by_the_greater_device_id() {
        let bundle = AccountKeyBundle::generate();
        for order in [
            [("devA", 100), ("devB", 100)],
            [("devB", 100), ("devA", 100)],
        ] {
            let hub = hub_with_covers(&bundle, &order).await;
            let covers = CollectingCovers::default();

            pull_covers(&hub, &bundle, &MemState::default(), "devC", &covers).await;

            assert_eq!(
                final_cover(&covers).as_deref(),
                Some(&b"from-devB"[..]),
                "arrival order {order:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_two_authors_of_a_same_second_cover_agree_on_the_winner() {
        let bundle = AccountKeyBundle::generate();
        let hub = hub_with_covers(&bundle, &[("devA", 100), ("devB", 100)]).await;
        // A and B each made their own cover in that second; each pulls the other's.
        let on_a = CollectingCovers::default();
        on_a.own.lock().unwrap().insert("book-1".to_string(), 100);
        let on_b = CollectingCovers::default();
        on_b.own.lock().unwrap().insert("book-1".to_string(), 100);

        pull_covers(&hub, &bundle, &MemState::default(), "devA", &on_a).await;
        pull_covers(&hub, &bundle, &MemState::default(), "devB", &on_b).await;

        assert_eq!(
            final_cover(&on_a).as_deref(),
            Some(&b"from-devB"[..]),
            "A gives way to B"
        );
        assert_eq!(final_cover(&on_b), None, "B keeps its own");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cover_put_on_this_device_is_kept_against_an_older_lane_and_replaced_by_a_newer() {
        let bundle = AccountKeyBundle::generate();
        let hub = hub_with_covers(&bundle, &[("devA", 200)]).await;
        let oid = bundle.opaque_id_b64(COVER_ENTITY_TYPE, "book-1");

        // The photo taken here is more recent than the lane: kept, and the lane is
        // settled so it is not looked at again.
        let newer = CollectingCovers::default();
        newer.own.lock().unwrap().insert("book-1".to_string(), 300);
        let state = MemState::default();
        pull_covers(&hub, &bundle, &state, "devC", &newer).await;
        assert!(newer.written.lock().unwrap().is_empty());
        assert_eq!(state.lane_hlc("acct-1", &oid, "devA").await.unwrap(), 200);

        // An older one gives way.
        let older = CollectingCovers::default();
        older.own.lock().unwrap().insert("book-1".to_string(), 50);
        pull_covers(&hub, &bundle, &MemState::default(), "devC", &older).await;
        assert_eq!(final_cover(&older).as_deref(), Some(&b"from-devA"[..]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_received_cover_is_dated_by_its_lane_not_by_the_time_it_was_written() {
        let bundle = AccountKeyBundle::generate();
        let covers = CollectingCovers::default();
        let state = MemState::default();
        let hub = MemHub::default();

        // A's cover arrives, then B's later one, then A republishes at 120, after B's
        // 150: the write times on this device are all later than any of those clocks,
        // and only the lanes' clocks decide.
        push_cover(&hub, &bundle, "devA", 100).await;
        pull_covers(&hub, &bundle, &state, "devC", &covers).await;
        push_cover(&hub, &bundle, "devB", 150).await;
        pull_covers(&hub, &bundle, &state, "devC", &covers).await;
        assert_eq!(final_cover(&covers).as_deref(), Some(&b"from-devB"[..]));
        push_cover(&hub, &bundle, "devA", 120).await;
        pull_covers(&hub, &bundle, &state, "devC", &covers).await;

        assert_eq!(final_cover(&covers).as_deref(), Some(&b"from-devB"[..]));
        assert_eq!(covers.written.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_cover_beats_the_one_held_by_clock_then_by_device_id() {
        assert!(cover_beats(2, "a", 1, "z"));
        assert!(!cover_beats(1, "z", 2, "a"));
        assert!(cover_beats(1, "b", 1, "a"));
        assert!(!cover_beats(1, "a", 1, "b"));
        assert!(
            !cover_beats(1, "a", 1, "a"),
            "the same cover does not replace itself"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failing_cover_write_is_isolated_and_does_not_block_row_sync() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = FakeEngine::new("devA");
        let eng_b = FakeEngine::new("devB");
        let state_a = MemState::default();
        let state_b = MemState::default();

        // A pushes both a row edit and a custom cover.
        eng_a.edit("book-1", "v1", false);
        let a_covers = CollectingCovers::default();
        a_covers.to_push.lock().unwrap().push(OutboundCover {
            book_uuid: "book-9".to_string(),
            bytes: b"jpeg".to_vec(),
            hlc: 5,
        });
        sync_once_with_covers(
            &*hub,
            &eng_a,
            &bundle,
            &state_a,
            &ctx("devA"),
            &a_covers,
            &NoopCovers {},
        )
        .await
        .unwrap();

        // B pulls with a sink that always fails: the cycle still succeeds and the
        // row still applies.
        sync_once_with_covers(
            &*hub,
            &eng_b,
            &bundle,
            &state_b,
            &ctx("devB"),
            &NoopCovers {},
            &FailingCoverSink,
        )
        .await
        .expect("a failing cover write must not abort the sync cycle");
        assert_eq!(
            eng_b.snapshot(),
            vec![("book-1".to_string(), "v1".to_string(), false)],
            "row sync must complete despite the failing cover write"
        );

        // The cover's HLC floor was NOT raised, so a later working sink retries it.
        // (Reset B's cursor to re-pull the same lanes; the already-applied row lane
        // is skipped by its own floor, only the never-applied cover is retried.)
        state_b.set_pull_cursor("acct-1", 0).await.unwrap();
        let good = CollectingCovers::default();
        sync_once_with_covers(
            &*hub,
            &eng_b,
            &bundle,
            &state_b,
            &ctx("devB"),
            &NoopCovers {},
            &good,
        )
        .await
        .unwrap();
        let written = good.written.lock().unwrap();
        assert_eq!(
            written.len(),
            1,
            "cover retried after the floor stayed unraised"
        );
        assert_eq!(written[0].0, "book-9");
    }

    /// Push three books from A in three separate cycles, so the hub hands them to B
    /// in a deterministic `change_seq` order (`book-1`, `book-2`, `book-3`).
    async fn hub_with_three_books(
        hub: &MemHub,
        bundle: &AccountKeyBundle,
    ) -> std::result::Result<(), SyncError> {
        let eng_a = FakeEngine::new("devA");
        let state_a = MemState::default();
        for uuid in ["book-1", "book-2", "book-3"] {
            eng_a.edit(uuid, "v1", false);
            sync_once(hub, &eng_a, bundle, &state_a, &ctx("devA")).await?;
        }
        Ok(())
    }

    fn lane_id(bundle: &AccountKeyBundle, uuid: &str) -> String {
        encode_b64url(&bundle.opaque_id("book", uuid))
    }

    // A lane this device cannot merge must NOT abort the cycle. Before ADR-056's
    // lane isolation the apply error propagated with `?`, so the pull cursor never
    // advanced and one unappliable entity froze every other lane of the account
    // permanently, which is exactly what a mixed-version fleet produces and what
    // made the ADR-056 rollout unreleasable.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unappliable_lane_is_skipped_and_the_rest_of_the_cycle_converges() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        hub_with_three_books(&hub, &bundle).await.unwrap();

        let eng_b = RejectingEngine::rejecting_apply("devB", "book-2");
        let state_b = MemState::default();
        let stats = sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .expect("one unappliable lane must not abort the cycle");

        assert_eq!(stats.failed, 1, "the skip is counted, not swallowed");
        assert_eq!(stats.applied, 2, "the two healthy lanes still applied");
        assert_eq!(
            eng_b.inner.snapshot(),
            vec![
                ("book-1".to_string(), "v1".to_string(), false),
                ("book-3".to_string(), "v1".to_string(), false),
            ],
            "the lanes after the failing one must still be merged"
        );

        // The cursor advanced past all three, so the cycle is not stuck: without the
        // isolation it would sit at 0 forever.
        assert_eq!(state_b.pull_cursor("acct-1").await.unwrap(), 3);

        // The anti-rollback floor was raised for what applied and left alone for what
        // did not, which is what keeps the skipped entity repairable.
        assert!(
            state_b
                .lane_hlc("acct-1", &lane_id(&bundle, "book-1"), "devA")
                .await
                .unwrap()
                > 0
        );
        assert_eq!(
            state_b
                .lane_hlc("acct-1", &lane_id(&bundle, "book-2"), "devA")
                .await
                .unwrap(),
            0,
            "the floor of a skipped lane must stay unraised"
        );
    }

    // Skipping without raising the floor is only worth anything if the entity can
    // still heal. Re-deliver the very same blobs to a device whose engine now
    // accepts them: the skipped one applies, the two already-applied ones are
    // rejected by their own floors.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skipped_lane_still_applies_once_the_receiver_can_merge_it() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        hub_with_three_books(&hub, &bundle).await.unwrap();

        let state_b = MemState::default();
        let broken = RejectingEngine::rejecting_apply("devB", "book-2");
        sync_once(&*hub, &broken, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();

        // Same lanes, same HLCs, a receiver that can merge them now.
        state_b.set_pull_cursor("acct-1", 0).await.unwrap();
        let healthy = FakeEngine::new("devB");
        let stats = sync_once(&*hub, &healthy, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();

        assert_eq!(stats.failed, 0);
        assert_eq!(
            stats.applied, 1,
            "only the lane whose floor stayed unraised is re-applied"
        );
        assert_eq!(
            healthy.snapshot(),
            vec![("book-2".to_string(), "v1".to_string(), false)],
            "the previously skipped entity heals through the ordinary path"
        );
    }

    // The post-merge referential repair is isolated on the same terms: the merge
    // landed, but the entity is left in a state this cycle could not finish, so the
    // lane is counted, logged, and left repairable rather than aborting everything.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failing_post_merge_repair_is_isolated_too() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        hub_with_three_books(&hub, &bundle).await.unwrap();

        let eng_b = RejectingEngine::rejecting_repair("devB", "book-2");
        let state_b = MemState::default();
        let stats = sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .expect("a failing integrity repair must not abort the cycle");

        assert_eq!(stats.failed, 1);
        assert_eq!(stats.applied, 2);
        assert_eq!(state_b.pull_cursor("acct-1").await.unwrap(), 3);
        assert_eq!(
            state_b
                .lane_hlc("acct-1", &lane_id(&bundle, "book-2"), "devA")
                .await
                .unwrap(),
            0,
            "an unrepaired lane must stay repairable too"
        );
    }

    // The point of ADR-058. A lane skipped for a TRANSIENT reason must heal on its
    // own: nothing else re-delivers it (the pull cursor advanced over it and the
    // sender's push watermark advanced too), so before the retry queue this entity
    // stayed behind until someone happened to edit it again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lane_that_failed_transiently_is_retried_and_heals_with_no_new_push() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        hub_with_three_books(&hub, &bundle).await.unwrap();

        let eng_b = RejectingEngine::rejecting_apply("devB", "book-2");
        let state_b = MemState::default();
        let first = sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        assert_eq!(first.failed, 1);
        assert_eq!(state_b.pending_lanes("acct-1").await.unwrap().len(), 1);

        // The transient cause clears. The hub has nothing new: no push from devA,
        // and the cursor already sits past all three lanes.
        eng_b.heal();
        let second = sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();

        assert_eq!(second.failed, 0);
        assert_eq!(second.applied, 1, "the queued lane merged on retry");
        assert_eq!(
            eng_b.inner.snapshot(),
            vec![
                ("book-1".to_string(), "v1".to_string(), false),
                ("book-2".to_string(), "v1".to_string(), false),
                ("book-3".to_string(), "v1".to_string(), false),
            ],
            "the skipped entity healed without its sender pushing it again"
        );
        assert!(
            state_b
                .lane_hlc("acct-1", &lane_id(&bundle, "book-2"), "devA")
                .await
                .unwrap()
                > 0,
            "a successful retry raises the anti-rollback floor it had left alone"
        );
        assert!(
            state_b.pending_lanes("acct-1").await.unwrap().is_empty(),
            "a merged lane leaves the queue"
        );
    }

    // H5 (ADR-042 §14) applied to the queue. A queued blob is replayed only while
    // it is still ahead of its lane's floor: once a fresher blob for the same lane
    // has merged, replaying the old one is exactly the rollback the floor exists to
    // prevent, so the entry is dropped unread.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_queued_lane_overtaken_by_a_fresher_blob_is_dropped_not_replayed() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = FakeEngine::new("devA");
        let state_a = MemState::default();
        eng_a.edit("book-1", "v1", false);
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();

        // B refuses this generation of the entity, so "v1" lands in the queue.
        let eng_b = RejectingEngine::rejecting_value("devB", "v1");
        let state_b = MemState::default();
        sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        let queued = state_b.pending_lanes("acct-1").await.unwrap();
        assert_eq!(queued.len(), 1);
        let stale_hlc = queued[0].0.hlc;

        // A edits the same book. The lane's blob is replaced on the hub, and B can
        // merge this generation: the retry of "v1" fails again first, then "v2"
        // applies and raises the floor above the queued blob.
        eng_a.edit("book-1", "v2", false);
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();
        sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        let floor = state_b
            .lane_hlc("acct-1", &lane_id(&bundle, "book-1"), "devA")
            .await
            .unwrap();
        assert!(
            floor > stale_hlc,
            "the fresher blob must have raised the floor above the queued one"
        );

        // The next cycle drains the queue. The stale entry must be discarded, not
        // merged: merging it would roll book-1 back from "v2" to "v1".
        let third = sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        assert_eq!(third.failed, 0, "a superseded entry is not a failure");
        assert_eq!(third.applied, 0, "and it is not applied either");
        assert_eq!(
            eng_b.inner.snapshot(),
            vec![("book-1".to_string(), "v2".to_string(), false)],
            "the entity must not be rolled back by its own retry queue"
        );
        assert!(
            state_b.pending_lanes("acct-1").await.unwrap().is_empty(),
            "the superseded entry is dropped rather than retried forever"
        );
    }

    // Retrying is bounded. A refusal that survives every attempt is definitive in
    // practice, and the queue gives up on it rather than replaying it for the life
    // of the install. Giving up restores the ADR-056 state exactly: floor unraised,
    // entity waiting for its sender.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lane_that_never_merges_is_given_up_after_bounded_retries() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        hub_with_three_books(&hub, &bundle).await.unwrap();

        let eng_b = RejectingEngine::rejecting_apply("devB", "book-2");
        let state_b = MemState::default();
        // Cycle 1 pulls and queues it; each later cycle spends one attempt, so the
        // budget runs out on the cycle after the last one.
        for _ in 0..=MAX_PENDING_LANE_ATTEMPTS {
            let stats = sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
                .await
                .unwrap();
            assert_eq!(stats.failed, 1, "still counted while it is still failing");
        }

        assert!(
            state_b.pending_lanes("acct-1").await.unwrap().is_empty(),
            "the queue must not keep a lane past its attempt budget"
        );
        let after = sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        assert_eq!(after.failed, 0, "nothing is retried once it is given up");
        assert_eq!(
            state_b
                .lane_hlc("acct-1", &lane_id(&bundle, "book-2"), "devA")
                .await
                .unwrap(),
            0,
            "giving up still leaves the floor unraised, so the sender can repair it"
        );
    }

    // An older build counted a lane of a type it did not replicate as a failure
    // and queued it. A build that still lacks the type frees the slot instead of
    // spending ten cycles reporting a failure: the replay that follows the
    // upgrade bringing the type re-delivers the lane, its floor still unraised.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_queued_lane_of_an_unknown_type_is_dropped_not_counted_as_failed() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        hub_with_three_books(&hub, &bundle).await.unwrap();

        // The older build: refuses the lane and queues it.
        let eng_b = RejectingEngine::rejecting_apply("devB", "book-2");
        let state_b = MemState::default();
        let first = sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        assert_eq!(first.failed, 1);
        assert_eq!(state_b.pending_lanes("acct-1").await.unwrap().len(), 1);

        // Upgraded to a build that knows it skips that type.
        eng_b.heal();
        *eng_b.unknown_type.lock().unwrap() = Some("book".to_string());
        let after = sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        assert_eq!(after.failed, 0, "a type this build lacks is not a failure");
        assert!(
            state_b.pending_lanes("acct-1").await.unwrap().is_empty(),
            "the queue slot is freed"
        );
        assert_eq!(
            state_b
                .lane_hlc("acct-1", &lane_id(&bundle, "book-2"), "devA")
                .await
                .unwrap(),
            0,
            "the floor stays unraised, so the replay after the upgrade applies it"
        );
    }

    // The queue is storage on a device the performance policy targets, so it is
    // capped. A receiver that refuses everything (a wedged cr-sqlite connection
    // during a bootstrap pull) must not turn every inbound lane into a stored row.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_retry_queue_does_not_grow_past_its_cap() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = FakeEngine::new("devA");
        let state_a = MemState::default();
        let overflow = MAX_PENDING_LANES + 10;
        for i in 0..overflow {
            eng_a.edit(&format!("book-{i}"), "v1", false);
        }
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();

        let eng_b = RejectingEngine::rejecting_everything("devB");
        let state_b = MemState::default();
        let stats = sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();

        assert_eq!(stats.failed, overflow, "every lane is still reported");
        assert_eq!(
            state_b.pending_lanes("acct-1").await.unwrap().len(),
            MAX_PENDING_LANES,
            "the queue stops at its cap; the rest wait for their sender as before"
        );
    }

    #[test]
    fn a_capped_cover_seals_within_the_hub_blob_limit() {
        // The hub rejects a lane blob whose base64 length exceeds 64 KiB
        // (AccountSyncController::MAX_BLOB_SIZE). A cover re-encoded to
        // COVER_SYNC_CAP_BYTES, framed and sealed, must stay under it — this is the
        // end-to-end budget that COVER_SYNC_CAP_BYTES is derived from (ADR-046).
        const MAX_BLOB_SIZE: usize = 64 * 1024;
        let bundle = AccountKeyBundle::generate();
        let bytes = vec![0xABu8; crate::utils::cover_image::COVER_SYNC_CAP_BYTES];
        let lane = seal_lane(
            &bundle,
            b"acct-1",
            b"a-full-length-device-id-base64url-padding-padding",
            COVER_ENTITY_TYPE.to_string(),
            "0190f5a2-1234-7abc-8def-0123456789ab".to_string(),
            false,
            bytes,
            1_900_000_000,
        )
        .unwrap();
        let b64_len = lane.blob.as_ref().unwrap().len();
        assert!(
            b64_len <= MAX_BLOB_SIZE,
            "sealed cover base64 is {b64_len} bytes, over the hub cap {MAX_BLOB_SIZE}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_devices_converge_after_offline_edits() {
        // Shared account bundle (both devices unwrapped the same trousseau) + shared hub.
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());

        let eng_a = FakeEngine::new("devA");
        let eng_b = FakeEngine::new("devB");
        let state_a = MemState::default();
        let state_b = MemState::default();
        let ctx_a = ctx("devA");
        let ctx_b = ctx("devB");

        // Offline divergence: both edit the same book differently; B also adds another.
        eng_a.edit("book-1", "title from A", false);
        eng_b.edit("book-1", "title from B", false);
        eng_b.edit("book-2", "only on B", false);

        // Exchange: two rounds so each side both pushes and ingests the other.
        for _ in 0..2 {
            sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx_a)
                .await
                .unwrap();
            sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx_b)
                .await
                .unwrap();
            sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx_a)
                .await
                .unwrap();
        }

        let snap_a = eng_a.snapshot();
        let snap_b = eng_b.snapshot();
        assert_eq!(snap_a, snap_b, "devices must converge (A+B == B+A)");
        // book-1 resolves to B's edit (higher HLC counter: B edited after A here is a
        // tie on counter=1, broken by device id "devB" > "devA").
        let book1 = snap_a.iter().find(|(u, _, _)| u == "book-1").unwrap();
        assert_eq!(book1.1, "title from B");
        // book-2 propagated to A.
        assert!(snap_a.iter().any(|(u, _, _)| u == "book-2"));
    }

    #[tokio::test]
    async fn pushed_blob_is_ciphertext_not_plaintext() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng = FakeEngine::new("devA");
        let state = MemState::default();

        let secret = "SUPER SECRET BOOK TITLE";
        eng.edit("book-1", secret, false);
        sync_once(&*hub, &eng, &bundle, &state, &ctx("devA"))
            .await
            .unwrap();

        let store = hub.lanes.lock().unwrap();
        let lane = store.values().next().expect("a lane was pushed");
        let blob = decode_blob_standard(lane.blob.as_deref().unwrap()).unwrap();
        assert!(
            blob.windows(secret.len()).all(|w| w != secret.as_bytes()),
            "plaintext leaked into the pushed lane blob"
        );
    }

    #[tokio::test]
    async fn cursors_make_resync_idempotent() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = FakeEngine::new("devA");
        let eng_b = FakeEngine::new("devB");
        let state_a = MemState::default();
        let state_b = MemState::default();

        eng_a.edit("book-1", "from A", false);
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();

        // B pulls A's lane once.
        let first = sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        assert_eq!(first.applied, 1);
        // A second sync with no new remote lanes applies nothing (cursor advanced).
        let second = sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        assert_eq!(second.applied, 0);
    }

    #[tokio::test]
    async fn sync_once_repairs_referential_integrity_for_each_applied_change() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = FakeEngine::new("devA");
        let eng_b = FakeEngine::new("devB");
        let state_a = MemState::default();
        let state_b = MemState::default();

        eng_a.edit("book-1", "from A", false);
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();

        let stats = sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();

        // Every applied change runs the integrity-repair hook, with the entity it
        // applied. (A never repaired anything: it only pushed.)
        assert_eq!(stats.applied, 1);
        assert_eq!(
            *eng_b.repaired.lock().unwrap(),
            vec![("book".to_string(), "book-1".to_string())]
        );
        assert!(eng_a.repaired.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn own_lanes_are_not_pulled_back() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng = FakeEngine::new("devA");
        let state = MemState::default();

        eng.edit("book-1", "from A", false);
        // First cycle pushes book-1.
        let s1 = sync_once(&*hub, &eng, &bundle, &state, &ctx("devA"))
            .await
            .unwrap();
        assert_eq!(s1.pushed, 1);
        // Second cycle: nothing new to push, and our own lane must not come back.
        let s2 = sync_once(&*hub, &eng, &bundle, &state, &ctx("devA"))
            .await
            .unwrap();
        assert_eq!(s2.applied, 0);
        assert_eq!(s2.pushed, 0);
    }

    #[tokio::test]
    async fn h5_rejects_a_replayed_older_blob() {
        // A hostile hub re-serves an old-but-valid blob of a lane after a newer one
        // was already applied. The blob still decrypts (the AEAD binds it to its lane,
        // not to a sequence), so only the per-lane HLC floor can reject it.
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = FakeEngine::new("devA");
        let eng_b = FakeEngine::new("devB");
        let state_a = MemState::default();
        let state_b = MemState::default();

        // devB publishes v1 of book-1, then devA applies it.
        eng_b.edit("book-1", "v1", false);
        sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        // Capture the v1 lane exactly as the hub stored it (the stale blob to replay).
        let (lane_key, stale_v1) = {
            let store = hub.lanes.lock().unwrap();
            let (k, l) = store.iter().next().expect("v1 lane pushed");
            (k.clone(), l.clone())
        };
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();
        assert_eq!(
            eng_a
                .snapshot()
                .iter()
                .find(|(u, ..)| u == "book-1")
                .unwrap()
                .1,
            "v1"
        );

        // devB publishes v2 (higher HLC, overwrites the lane); devA applies it.
        eng_b.edit("book-1", "v2", false);
        sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();
        assert_eq!(
            eng_a
                .snapshot()
                .iter()
                .find(|(u, ..)| u == "book-1")
                .unwrap()
                .1,
            "v2"
        );

        // Hostile hub: replay the captured v1 blob under a fresh change_seq so devA's
        // monotonic pull cursor does not filter it (this is exactly the gap H5 closes).
        {
            let mut store = hub.lanes.lock().unwrap();
            let mut seq = hub.seq.lock().unwrap();
            *seq += 1;
            store.insert(
                lane_key,
                HubLane {
                    change_seq: *seq,
                    ..stale_v1
                },
            );
        }

        // devA syncs again: the replayed blob decrypts but its HLC has regressed, so
        // it is rejected. book-1 must NOT roll back to v1.
        let stats = sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();
        assert_eq!(stats.applied, 0, "stale replay must be rejected (H5)");
        assert_eq!(
            eng_a
                .snapshot()
                .iter()
                .find(|(u, ..)| u == "book-1")
                .unwrap()
                .1,
            "v2",
            "entity must not roll back to the replayed older blob"
        );
    }

    #[tokio::test]
    async fn h3_drops_lanes_from_unauthorized_devices() {
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());

        // devA is authorized; devX is not in the signed registry.
        let eng_a = FakeEngine::new("devA");
        let eng_x = FakeEngine::new("devX");
        let state_a = MemState::default();
        let state_x = MemState::default();
        eng_a.edit("book-a", "from A", false);
        eng_x.edit("book-x", "from X (rogue)", false);
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();
        sync_once(&*hub, &eng_x, &bundle, &state_x, &ctx("devX"))
            .await
            .unwrap();

        // devB pulls with a registry authorizing only devB + devA (devX excluded, H3).
        let eng_b = FakeEngine::new("devB");
        let state_b = MemState::default();
        let mut ctx_b = ctx("devB");
        ctx_b.authorized_devices = Some(registry_for(&["devA", "devB"]));

        sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx_b)
            .await
            .unwrap();

        let snap = eng_b.snapshot();
        assert!(
            snap.iter().any(|(u, _, _)| u == "book-a"),
            "authorized lane applied"
        );
        assert!(
            !snap.iter().any(|(u, _, _)| u == "book-x"),
            "lane from an unauthorized device must be dropped (H3)"
        );
    }

    /// A build that replicates a new table replays the pull once from every
    /// source: the hub and each device reached over the local network. The
    /// fingerprint is stored once per account, so whichever source runs first
    /// must reset every cursor before recording it, or the other never replays.
    #[tokio::test]
    async fn a_replicated_set_change_resets_every_cursor_of_the_account_once() {
        let hub = MemHub::default();
        let engine = FakeEngine::new("devA");
        let state = MemState::default();
        let bundle = AccountKeyBundle::generate();
        let near = PeerCursor {
            row_version: 3,
            cover_hlc: 1_700_000_000,
        };
        state.set_pull_cursor("acct-1", 5).await.unwrap();
        state.set_peer_cursor("acct-1", "devB", near).await.unwrap();
        state.set_peer_cursor("acct-1", "devC", near).await.unwrap();
        state.set_peer_cursor("acct-2", "devB", near).await.unwrap();

        // An upgrade: the engine now replicates a set the account never recorded.
        *engine.fingerprint.lock().unwrap() = Some(42);
        sync_once(&hub, &engine, &bundle, &state, &ctx("devA"))
            .await
            .unwrap();

        assert_eq!(state.pull_cursor("acct-1").await.unwrap(), 0);
        for peer in ["devB", "devC"] {
            assert_eq!(
                state.peer_cursor("acct-1", peer).await.unwrap(),
                PeerCursor::default(),
                "peer {peer} is pulled again from the start"
            );
        }
        assert_eq!(
            state.peer_cursor("acct-2", "devB").await.unwrap(),
            near,
            "another account's cursors are left alone"
        );
        assert_eq!(
            state.replicated_set_fingerprint("acct-1").await.unwrap(),
            42
        );

        // Once recorded, the next cycle does not replay again.
        state.set_peer_cursor("acct-1", "devB", near).await.unwrap();
        sync_once(&hub, &engine, &bundle, &state, &ctx("devA"))
            .await
            .unwrap();
        assert_eq!(state.peer_cursor("acct-1", "devB").await.unwrap(), near);
    }

    #[tokio::test]
    async fn db_sync_state_store_roundtrips() {
        use sea_orm::{ConnectOptions, Database};

        // Single pooled connection so the in-memory DB persists across queries.
        let mut opts = ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1);
        let db = Database::connect(opts).await.unwrap();
        db.execute(Statement::from_string(
            db.get_database_backend(),
            // Mirrors `db::run_migrations`; keep both in step, `full_repush_done`
            // (migration 092) and `replicated_set_fingerprint` (migration 101)
            // included.
            "CREATE TABLE account_sync_state (account_id TEXT PRIMARY KEY, \
             pull_cursor INTEGER NOT NULL DEFAULT 0, \
             push_version INTEGER NOT NULL DEFAULT 0, \
             registry_seq INTEGER NOT NULL DEFAULT 0, last_synced_at TEXT, \
             full_repush_done INTEGER NOT NULL DEFAULT 0, \
             replicated_set_fingerprint INTEGER NOT NULL DEFAULT 0, \
             registry_blob BLOB)"
                .to_owned(),
        ))
        .await
        .unwrap();
        db.execute(Statement::from_string(
            db.get_database_backend(),
            "CREATE TABLE account_lane_hlc (account_id TEXT NOT NULL, \
             opaque_id TEXT NOT NULL, device_id TEXT NOT NULL, \
             last_hlc INTEGER NOT NULL DEFAULT 0, updated_at TEXT, \
             PRIMARY KEY (account_id, opaque_id, device_id))"
                .to_owned(),
        ))
        .await
        .unwrap();
        db.execute(Statement::from_string(
            db.get_database_backend(),
            // Migration 093 (ADR-058).
            "CREATE TABLE account_pending_lane (account_id TEXT NOT NULL, \
             opaque_id TEXT NOT NULL, device_id TEXT NOT NULL, \
             entity_type TEXT NOT NULL, entity_uuid TEXT NOT NULL, \
             deleted INTEGER NOT NULL DEFAULT 0, changeset BLOB NOT NULL, \
             hlc INTEGER NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, \
             first_seen_at TEXT, updated_at TEXT, \
             PRIMARY KEY (account_id, opaque_id, device_id))"
                .to_owned(),
        ))
        .await
        .unwrap();

        db.execute(Statement::from_string(
            db.get_database_backend(),
            // Migration 109.
            "CREATE TABLE account_peer_cursor (account_id TEXT NOT NULL, \
             peer_device_id TEXT NOT NULL, \
             row_version INTEGER NOT NULL DEFAULT 0, \
             cover_hlc INTEGER NOT NULL DEFAULT 0, updated_at TEXT, \
             resume_version INTEGER, resume_table TEXT, resume_key BLOB, \
             PRIMARY KEY (account_id, peer_device_id))"
                .to_owned(),
        ))
        .await
        .unwrap();

        let store = DbSyncStateStore::new(db);

        // Unknown account defaults to 0.
        assert_eq!(store.pull_cursor("acct-1").await.unwrap(), 0);
        assert_eq!(store.push_version("acct-1").await.unwrap(), 0);
        assert_eq!(store.registry_seq("acct-1").await.unwrap(), 0);

        // Insert path, then read back.
        store.set_pull_cursor("acct-1", 7).await.unwrap();
        store.set_push_version("acct-1", 12).await.unwrap();
        store.set_registry_seq("acct-1", 3).await.unwrap();
        assert_eq!(store.pull_cursor("acct-1").await.unwrap(), 7);
        assert_eq!(store.push_version("acct-1").await.unwrap(), 12);
        assert_eq!(store.registry_seq("acct-1").await.unwrap(), 3);

        // The registry blob: none until stored, written with its sequence in one
        // statement, replaced as a whole, and untouched by a write to another column.
        assert_eq!(store.registry_blob("acct-1").await.unwrap(), None);
        assert_eq!(store.registry_blob("acct-2").await.unwrap(), None);
        store
            .store_registry("acct-1", 4, &[0, 1, 255])
            .await
            .unwrap();
        assert_eq!(store.registry_seq("acct-1").await.unwrap(), 4);
        assert_eq!(
            store.registry_blob("acct-1").await.unwrap(),
            Some(vec![0, 1, 255])
        );
        store.store_registry("acct-1", 5, &[9]).await.unwrap();
        assert_eq!(store.registry_seq("acct-1").await.unwrap(), 5);
        assert_eq!(store.registry_blob("acct-1").await.unwrap(), Some(vec![9]));
        store.set_pull_cursor("acct-1", 1).await.unwrap();
        assert_eq!(store.registry_blob("acct-1").await.unwrap(), Some(vec![9]));
        assert_eq!(store.registry_blob("acct-2").await.unwrap(), None);
        // Put the state the rest of the test expects back.
        store.set_registry_seq("acct-1", 3).await.unwrap();

        // Upsert path: updating one column leaves the others intact (ON CONFLICT).
        store.set_pull_cursor("acct-1", 9).await.unwrap();
        assert_eq!(store.pull_cursor("acct-1").await.unwrap(), 9);
        assert_eq!(store.push_version("acct-1").await.unwrap(), 12);
        assert_eq!(store.registry_seq("acct-1").await.unwrap(), 3);

        // The replicated-set fingerprint: 0 until recorded, then roundtrips
        // without touching the cursors.
        assert_eq!(store.replicated_set_fingerprint("acct-1").await.unwrap(), 0);
        store
            .set_replicated_set_fingerprint("acct-1", -4_242)
            .await
            .unwrap();
        assert_eq!(
            store.replicated_set_fingerprint("acct-1").await.unwrap(),
            -4_242
        );
        assert_eq!(store.pull_cursor("acct-1").await.unwrap(), 9);

        // Distinct accounts are isolated.
        assert_eq!(store.pull_cursor("acct-2").await.unwrap(), 0);
        assert_eq!(store.replicated_set_fingerprint("acct-2").await.unwrap(), 0);

        // Peer cursors (local network): zero until recorded, one per peer, and
        // a reset forgets every peer of that account only.
        assert_eq!(
            store.peer_cursor("acct-1", "devB").await.unwrap(),
            PeerCursor::default()
        );
        let at_b = PeerCursor {
            row_version: 12,
            cover_hlc: 1_700_000_000,
        };
        store.set_peer_cursor("acct-1", "devB", at_b).await.unwrap();
        assert_eq!(store.peer_cursor("acct-1", "devB").await.unwrap(), at_b);
        // Upsert on the same peer replaces both halves.
        let further = PeerCursor {
            row_version: 15,
            cover_hlc: 1_700_000_100,
        };
        store
            .set_peer_cursor("acct-1", "devB", further)
            .await
            .unwrap();
        assert_eq!(store.peer_cursor("acct-1", "devB").await.unwrap(), further);
        // A copy in flight: the position is kept apart from the version the last complete
        // walk reached, which it leaves alone.
        let mid = ChangeCursor {
            version: 9,
            last: Some(("books".to_string(), vec![1, 2, 3])),
        };
        assert_eq!(store.peer_resume("acct-1", "devB").await.unwrap(), None);
        store
            .set_peer_resume("acct-1", "devB", Some(&mid))
            .await
            .unwrap();
        assert_eq!(
            store.peer_resume("acct-1", "devB").await.unwrap(),
            Some(mid.clone())
        );
        assert_eq!(store.peer_cursor("acct-1", "devB").await.unwrap(), further);
        // A version served in full has no last entity.
        let whole = ChangeCursor::after_version(11);
        store
            .set_peer_resume("acct-1", "devB", Some(&whole))
            .await
            .unwrap();
        assert_eq!(
            store.peer_resume("acct-1", "devB").await.unwrap(),
            Some(whole)
        );
        // A walk that ended clears it, so does an explicit `None`.
        store
            .set_peer_cursor("acct-1", "devB", further)
            .await
            .unwrap();
        assert_eq!(store.peer_resume("acct-1", "devB").await.unwrap(), None);
        store
            .set_peer_resume("acct-1", "devB", Some(&mid))
            .await
            .unwrap();
        store.set_peer_resume("acct-1", "devB", None).await.unwrap();
        assert_eq!(store.peer_resume("acct-1", "devB").await.unwrap(), None);
        assert_eq!(store.peer_cursor("acct-1", "devB").await.unwrap(), further);
        store
            .set_peer_resume("acct-1", "devB", Some(&mid))
            .await
            .unwrap();
        store.set_peer_cursor("acct-1", "devC", at_b).await.unwrap();
        store.set_peer_cursor("acct-2", "devB", at_b).await.unwrap();
        assert_eq!(store.peer_cursor("acct-1", "devC").await.unwrap(), at_b);
        store.reset_peer_cursors("acct-1").await.unwrap();
        assert_eq!(
            store.peer_resume("acct-1", "devB").await.unwrap(),
            None,
            "a reset forgets the position too"
        );
        assert_eq!(
            store.peer_cursor("acct-1", "devB").await.unwrap(),
            PeerCursor::default()
        );
        assert_eq!(
            store.peer_cursor("acct-1", "devC").await.unwrap(),
            PeerCursor::default()
        );
        assert_eq!(store.peer_cursor("acct-2", "devB").await.unwrap(), at_b);
        // The hub cursor is a different source and survives a peer reset.
        assert_eq!(store.pull_cursor("acct-1").await.unwrap(), 9);

        // Per-lane HLC store (H5): unknown lane defaults to 0, then roundtrips,
        // and distinct lanes / accounts stay isolated.
        assert_eq!(store.lane_hlc("acct-1", "oid-1", "devB").await.unwrap(), 0);
        store
            .set_lane_hlc("acct-1", "oid-1", "devB", 42)
            .await
            .unwrap();
        assert_eq!(store.lane_hlc("acct-1", "oid-1", "devB").await.unwrap(), 42);
        // Upsert raises the same lane.
        store
            .set_lane_hlc("acct-1", "oid-1", "devB", 99)
            .await
            .unwrap();
        assert_eq!(store.lane_hlc("acct-1", "oid-1", "devB").await.unwrap(), 99);
        // The floor is monotonic: writing a lower value must NOT lower it (MAX).
        store
            .set_lane_hlc("acct-1", "oid-1", "devB", 50)
            .await
            .unwrap();
        assert_eq!(store.lane_hlc("acct-1", "oid-1", "devB").await.unwrap(), 99);
        // A different device on the same opaque_id is a distinct lane.
        assert_eq!(store.lane_hlc("acct-1", "oid-1", "devC").await.unwrap(), 0);
        // A different account is isolated.
        assert_eq!(store.lane_hlc("acct-2", "oid-1", "devB").await.unwrap(), 0);

        // Retry queue (ADR-058): the changeset must survive the BLOB round trip
        // intact, since replaying a truncated one would merge a partial row.
        assert!(store.pending_lanes("acct-1").await.unwrap().is_empty());
        let lane = PendingLane {
            opaque_id: "oid-1".to_string(),
            device_id: "devB".to_string(),
            entity: EntityRef {
                entity_type: "book".to_string(),
                entity_uuid: "book-1".to_string(),
            },
            deleted: false,
            changeset: vec![0x00, 0xFF, 0x10, 0x00, 0x7F],
            hlc: 42,
            attempts: 0,
        };
        store.put_pending_lane("acct-1", &lane).await.unwrap();
        // The floor rides along, joined from `account_lane_hlc`: this lane's is the
        // 99 set above, and a lane with no floor row at all reads as 0 (below).
        assert_eq!(
            store.pending_lanes("acct-1").await.unwrap(),
            vec![(lane.clone(), 99)]
        );
        // Distinct accounts are isolated here too.
        assert!(store.pending_lanes("acct-2").await.unwrap().is_empty());

        // Upsert on the same lane replaces the blob rather than queueing a second
        // generation of the same entity (one row per lane, like the hub's store).
        let refreshed = PendingLane {
            changeset: vec![0x01, 0x02],
            hlc: 43,
            attempts: 3,
            ..lane.clone()
        };
        store.put_pending_lane("acct-1", &refreshed).await.unwrap();
        assert_eq!(
            store.pending_lanes("acct-1").await.unwrap(),
            vec![(refreshed, 99)],
            "the newest blob supersedes the queued one"
        );

        // A different device on the same opaque_id is a different lane.
        let other_device = PendingLane {
            device_id: "devC".to_string(),
            ..lane.clone()
        };
        store
            .put_pending_lane("acct-1", &other_device)
            .await
            .unwrap();
        assert_eq!(store.pending_lanes("acct-1").await.unwrap().len(), 2);

        store
            .drop_pending_lane("acct-1", "oid-1", "devB")
            .await
            .unwrap();
        assert_eq!(
            store.pending_lanes("acct-1").await.unwrap(),
            vec![(other_device, 0)],
            "dropping one lane leaves the others queued, and a lane that has never \
             been applied joins no floor row"
        );
    }

    // --- device registry: fetch/adopt + enroll ---

    /// Sign `reg` with the account key and publish it to the in-memory hub.
    async fn seed_registry(hub: &MemHub, reg: &DeviceRegistry, bundle: &AccountKeyBundle) {
        let signed = reg.sign(&bundle.signing_key()).unwrap();
        hub.publish_registry(&encode_blob_standard(&signed))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn refresh_adopts_registry_and_persists_signed_seq() {
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        let mut reg = registry_for(&["devA"]);
        reg.registry_seq = 4;
        seed_registry(&hub, &reg, &bundle).await;

        let adopted = refresh_authorized_devices(&hub, &state, "acct-1", &bundle)
            .await
            .unwrap()
            .expect("registry present");

        assert!(adopted.is_authorized("devA"));
        // The SIGNED seq (4) is persisted, not the hub's own counter (1 after one publish).
        assert_eq!(state.registry_seq("acct-1").await.unwrap(), 4);

        // A second refresh of the same registry is idempotent (seq == last_seen is allowed).
        assert!(
            refresh_authorized_devices(&hub, &state, "acct-1", &bundle)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn refresh_adopts_a_sealed_registry() {
        // A device on a later version publishes the sealed format; this one reads it.
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        let mut reg = registry_for(&["devA"]);
        reg.registry_seq = 4;
        seed_sealed_registry(&hub, &reg, &bundle).await;

        let adopted = refresh_authorized_devices(&hub, &state, "acct-1", &bundle)
            .await
            .unwrap()
            .expect("registry present");
        assert!(adopted.is_authorized("devA"));
        assert_eq!(state.registry_seq("acct-1").await.unwrap(), 4);
    }

    #[tokio::test]
    async fn refresh_returns_none_when_hub_has_no_registry() {
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        let got = refresh_authorized_devices(&hub, &state, "acct-1", &bundle)
            .await
            .unwrap();
        assert!(got.is_none());
        assert_eq!(state.registry_seq("acct-1").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn refresh_keeps_the_adopted_blob_byte_for_byte_in_either_format() {
        for sealed in [false, true] {
            let bundle = AccountKeyBundle::generate();
            let hub = MemHub::default();
            let state = MemState::default();
            let mut reg = registry_for(&["devA"]);
            reg.registry_seq = 4;
            if sealed {
                seed_sealed_registry(&hub, &reg, &bundle).await;
            } else {
                seed_registry(&hub, &reg, &bundle).await;
            }

            refresh_authorized_devices(&hub, &state, "acct-1", &bundle)
                .await
                .unwrap();

            let kept = state.registry_blob("acct-1").await.unwrap().expect("kept");
            assert_eq!(kept, published_blob(&hub).await, "sealed = {sealed}");
            assert_eq!(kept.starts_with(SEALED_PREFIX), sealed);
        }
    }

    #[tokio::test]
    async fn enroll_keeps_the_blob_it_published() {
        // After a publish the local copy is the new registry, not the one read before.
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        seed_registry(&hub, &registry_for(&["devA"]), &bundle).await;
        let newcomer = registry_for(&["devB"]).devices.remove(0);

        enroll_device(&hub, &state, &bundle, "acct-1", newcomer)
            .await
            .unwrap();

        let kept = state.registry_blob("acct-1").await.unwrap().expect("kept");
        assert_eq!(kept, published_blob(&hub).await);
        let local = local_authorized_devices(&state, "acct-1", &bundle)
            .await
            .unwrap()
            .expect("local copy");
        assert!(local.is_authorized("devA") && local.is_authorized("devB"));
    }

    #[tokio::test]
    async fn the_local_copy_is_read_back_through_adopt() {
        let bundle = AccountKeyBundle::generate();
        let state = MemState::default();

        // Never adopted: nothing to read, and the caller may accept every lane as on
        // the hub road.
        assert!(
            local_authorized_devices(&state, "acct-1", &bundle)
                .await
                .unwrap()
                .is_none()
        );

        let mut reg = registry_for(&["devA"]);
        reg.registry_seq = 4;
        let blob = reg.sign(&bundle.signing_key()).unwrap();
        state.store_registry("acct-1", 4, &blob).await.unwrap();
        let local = local_authorized_devices(&state, "acct-1", &bundle)
            .await
            .unwrap()
            .expect("local copy");
        assert!(local.is_authorized("devA"));
        assert_eq!(local.registry_seq, 4);

        // The same copy sealed reads the same.
        let sealed = reg.seal(&bundle).unwrap();
        state.store_registry("acct-1", 4, &sealed).await.unwrap();
        assert!(
            local_authorized_devices(&state, "acct-1", &bundle)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn the_local_copy_is_refused_when_it_cannot_be_trusted() {
        let bundle = AccountKeyBundle::generate();
        let state = MemState::default();
        let mut reg = registry_for(&["devA"]);
        reg.registry_seq = 4;
        let blob = reg.sign(&bundle.signing_key()).unwrap();

        // A sequence with no blob (updated from an older build): refused, not "accept
        // every lane".
        state.set_registry_seq("acct-1", 4).await.unwrap();
        let err = local_authorized_devices(&state, "acct-1", &bundle)
            .await
            .unwrap_err();
        assert!(matches!(err, SyncError::Registry(_)));

        // A copy older than the sequence held: a rollback.
        state.store_registry("acct-1", 4, &blob).await.unwrap();
        state.set_registry_seq("acct-1", 9).await.unwrap();
        assert!(matches!(
            local_authorized_devices(&state, "acct-1", &bundle)
                .await
                .unwrap_err(),
            SyncError::Registry(_)
        ));

        // Signed by another key, and read for another account.
        let attacker = AccountKeyBundle::generate();
        state.store_registry("acct-1", 4, &blob).await.unwrap();
        assert!(matches!(
            local_authorized_devices(&state, "acct-1", &attacker)
                .await
                .unwrap_err(),
            SyncError::Registry(_)
        ));
        state.store_registry("acct-2", 4, &blob).await.unwrap();
        assert!(matches!(
            local_authorized_devices(&state, "acct-2", &bundle)
                .await
                .unwrap_err(),
            SyncError::Registry(_)
        ));
    }

    #[tokio::test]
    async fn refresh_rejects_a_rolled_back_registry() {
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        // We have already adopted seq 5; the hub serves an older validly-signed seq-2.
        state.set_registry_seq("acct-1", 5).await.unwrap();
        let mut stale = registry_for(&["devA"]);
        stale.registry_seq = 2;
        seed_registry(&hub, &stale, &bundle).await;

        let err = refresh_authorized_devices(&hub, &state, "acct-1", &bundle)
            .await
            .unwrap_err();
        assert!(matches!(err, SyncError::Registry(_)));
        // The rollback attempt must not lower our persisted floor.
        assert_eq!(state.registry_seq("acct-1").await.unwrap(), 5);
    }

    #[tokio::test]
    async fn refresh_rejects_a_foreign_account_signature() {
        let bundle = AccountKeyBundle::generate();
        let attacker = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        seed_registry(&hub, &registry_for(&["devA"]), &bundle).await;

        // Verifying against a different account key must fail (a malicious hub forgery).
        let err = refresh_authorized_devices(&hub, &state, "acct-1", &attacker)
            .await
            .unwrap_err();
        assert!(matches!(err, SyncError::Registry(_)));
    }

    #[tokio::test]
    async fn enroll_appends_device_and_republishes_signed_registry() {
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        seed_registry(&hub, &registry_for(&["devA"]), &bundle).await; // seq 1

        let new_device = DeviceEntry {
            device_id: "devB".to_string(),
            ed25519_pk: [9u8; 32],
            x25519_pk: [8u8; 32],
            name: "new phone".to_string(),
        };
        let updated = enroll_device(&hub, &state, &bundle, "acct-1", new_device)
            .await
            .unwrap();
        assert_eq!(updated.registry_seq, 2);
        assert!(updated.is_authorized("devA") && updated.is_authorized("devB"));
        assert_eq!(state.registry_seq("acct-1").await.unwrap(), 2);

        // The republished blob on the hub verifies and carries both devices.
        let resp = hub.fetch_registry().await.unwrap();
        let blob = decode_blob_standard(&resp.blob.unwrap()).unwrap();
        let published = DeviceRegistry::verify(&blob, &bundle.verifying_key()).unwrap();
        assert!(published.is_authorized("devB"));
        assert_eq!(published.registry_seq, 2);
    }

    async fn seed_sealed_registry(hub: &MemHub, reg: &DeviceRegistry, bundle: &AccountKeyBundle) {
        let sealed = reg.seal(bundle).unwrap();
        hub.publish_registry(&encode_blob_standard(&sealed))
            .await
            .unwrap();
    }

    async fn published_blob(hub: &MemHub) -> Vec<u8> {
        let resp = hub.fetch_registry().await.unwrap();
        decode_blob_standard(&resp.blob.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn enroll_keeps_a_sealed_registry_sealed() {
        // Once a newer device has sealed the registry, enrolling from this version must
        // not hand the hub a readable copy again.
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        seed_sealed_registry(&hub, &registry_for(&["devA"]), &bundle).await;

        let new_device = DeviceEntry {
            device_id: "devB".to_string(),
            ed25519_pk: [9u8; 32],
            x25519_pk: [8u8; 32],
            name: "new phone".to_string(),
        };
        enroll_device(&hub, &state, &bundle, "acct-1", new_device)
            .await
            .unwrap();

        let blob = published_blob(&hub).await;
        assert!(blob.starts_with(SEALED_PREFIX));
        let published = DeviceRegistry::open(&blob, &bundle, "acct-1").unwrap();
        assert!(published.is_authorized("devA") && published.is_authorized("devB"));
        assert_eq!(published.registry_seq, 2);
    }

    #[tokio::test]
    async fn remove_keeps_a_sealed_registry_sealed() {
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        seed_sealed_registry(&hub, &registry_for(&["devA", "devB"]), &bundle).await;

        remove_device(&hub, &state, &bundle, "acct-1", "devB", "devA")
            .await
            .unwrap();

        let blob = published_blob(&hub).await;
        assert!(blob.starts_with(SEALED_PREFIX));
        let published = DeviceRegistry::open(&blob, &bundle, "acct-1").unwrap();
        assert!(!published.is_authorized("devB"));
        assert_eq!(published.registry_seq, 2);
    }

    #[tokio::test]
    async fn enroll_without_existing_registry_errors() {
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        let new_device = DeviceEntry {
            device_id: "devB".to_string(),
            ed25519_pk: [0u8; 32],
            x25519_pk: [0u8; 32],
            name: "new".to_string(),
        };
        let err = enroll_device(&hub, &state, &bundle, "acct-1", new_device)
            .await
            .unwrap_err();
        assert!(matches!(err, SyncError::Registry(_)));
    }

    #[tokio::test]
    async fn remove_republishes_signed_registry_without_the_device() {
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        seed_registry(&hub, &registry_for(&["devA", "devB"]), &bundle).await; // seq 1

        let updated = remove_device(&hub, &state, &bundle, "acct-1", "devB", "devA")
            .await
            .unwrap();
        assert_eq!(updated.registry_seq, 2);
        assert!(updated.is_authorized("devA"));
        assert!(!updated.is_authorized("devB"));
        assert_eq!(state.registry_seq("acct-1").await.unwrap(), 2);

        // The republished blob on the hub verifies and no longer carries devB.
        let resp = hub.fetch_registry().await.unwrap();
        let blob = decode_blob_standard(&resp.blob.unwrap()).unwrap();
        let published = DeviceRegistry::verify(&blob, &bundle.verifying_key()).unwrap();
        assert!(!published.is_authorized("devB"));
        assert_eq!(published.registry_seq, 2);
    }

    fn enrollment(id: &str, pk: u8, name: &str) -> crate::crypto::device_registry::DeviceEntry {
        crate::crypto::device_registry::DeviceEntry {
            device_id: id.to_string(),
            ed25519_pk: [pk; 32],
            x25519_pk: [0u8; 32],
            name: name.to_string(),
        }
    }

    #[tokio::test]
    async fn remove_drops_every_enrollment_of_the_same_device_in_one_edit() {
        // The phone signed out and joined again twice: three entries, same key and name.
        // A tablet shares the key but not the name: it is another device and stays.
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        let mut reg = registry_for(&["devA"]);
        reg.devices.extend([
            enrollment("phone-1", 7, "android"),
            enrollment("phone-2", 7, "android"),
            enrollment("tablet", 7, "tablet"),
            enrollment("phone-3", 7, "android"),
        ]);
        seed_registry(&hub, &reg, &bundle).await; // seq 1

        let updated = remove_device(&hub, &state, &bundle, "acct-1", "phone-3", "devA")
            .await
            .unwrap();
        assert_eq!(
            updated.registry_seq, 2,
            "one registry edit for the whole group"
        );
        let ids: Vec<&str> = updated
            .devices
            .iter()
            .map(|d| d.device_id.as_str())
            .collect();
        assert_eq!(ids, vec!["devA", "tablet"]);
    }

    #[tokio::test]
    async fn remove_refuses_a_group_that_holds_the_current_device() {
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        let mut reg = registry_for(&[]);
        reg.devices.extend([
            enrollment("phone-old", 7, "android"),
            enrollment("phone-now", 7, "android"),
        ]);
        seed_registry(&hub, &reg, &bundle).await;

        let err = remove_device(&hub, &state, &bundle, "acct-1", "phone-old", "phone-now")
            .await
            .unwrap_err();
        assert!(matches!(err, SyncError::Registry(_)));
        let resp = hub.fetch_registry().await.unwrap();
        let blob = decode_blob_standard(&resp.blob.unwrap()).unwrap();
        let published = DeviceRegistry::verify(&blob, &bundle.verifying_key()).unwrap();
        assert_eq!(published.registry_seq, 1, "nothing was republished");
    }

    #[tokio::test]
    async fn remove_without_existing_registry_errors() {
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default(); // no registry published
        let state = MemState::default();
        let err = remove_device(&hub, &state, &bundle, "acct-1", "devB", "devA")
            .await
            .unwrap_err();
        assert!(matches!(err, SyncError::Registry(_)));
    }

    #[tokio::test]
    async fn removed_device_lanes_are_filtered_after_republish() {
        // devA + devX are both authorized; devX pushes a lane. devA then removes devX
        // and republishes the registry. A peer (devB) that refreshes must adopt the
        // shrunk registry and drop devX's lane via H3 — the end-to-end effect of removal.
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state_a = MemState::default();
        seed_registry(&hub, &registry_for(&["devA", "devX"]), &bundle).await; // seq 1

        let eng_x = FakeEngine::new("devX");
        let state_x = MemState::default();
        eng_x.edit("book-x", "from the removed device", false);
        sync_once(&hub, &eng_x, &bundle, &state_x, &ctx("devX"))
            .await
            .unwrap();

        // devA removes devX (republishes seq 2 without devX).
        remove_device(&hub, &state_a, &bundle, "acct-1", "devX", "devA")
            .await
            .unwrap();

        // devB refreshes the registry inside the cycle → devX is no longer authorized.
        let eng_b = FakeEngine::new("devB");
        let state_b = MemState::default();
        let stats = refresh_then_sync(&hub, &eng_b, &bundle, &state_b, "acct-1", "devB")
            .await
            .unwrap();
        assert_eq!(
            stats.applied, 0,
            "the removed device's lane must be filtered after republish (H3)"
        );
        assert!(
            !eng_b.snapshot().iter().any(|(u, _, _)| u == "book-x"),
            "book-x from the removed device must not be applied"
        );
        assert_eq!(state_b.registry_seq("acct-1").await.unwrap(), 2);
    }

    #[tokio::test]
    async fn refresh_then_sync_refreshes_registry_before_syncing() {
        // The registry authorizes devA + devB only. An UNREGISTERED devX pushes a
        // lane straight to the hub. refresh_then_sync must adopt the registry
        // first, so the H3 filter drops devX's lane within the same cycle.
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        seed_registry(&hub, &registry_for(&["devA", "devB"]), &bundle).await;

        let eng_x = FakeEngine::new("devX");
        let state_x = MemState::default();
        eng_x.edit("book-x", "from an unauthorized device", false);
        sync_once(&hub, &eng_x, &bundle, &state_x, &ctx("devX"))
            .await
            .unwrap();

        // devA syncs without any pre-set context: the registry is fetched inside
        // the cycle, so devX is filtered and nothing is applied.
        let eng_a = FakeEngine::new("devA");
        let stats = refresh_then_sync(&hub, &eng_a, &bundle, &state, "acct-1", "devA")
            .await
            .unwrap();
        assert_eq!(
            stats.applied, 0,
            "unauthorized devX lane must be filtered by the refreshed registry"
        );
        // The signed seq is persisted, proving the refresh ran in this cycle.
        assert_eq!(state.registry_seq("acct-1").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn refresh_then_sync_applies_an_authorized_lane() {
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        seed_registry(&hub, &registry_for(&["devA", "devB"]), &bundle).await;

        // devB is authorized; its lane must flow through to devA via the cycle.
        let eng_b = FakeEngine::new("devB");
        let state_b = MemState::default();
        eng_b.edit("book-1", "from B", false);
        sync_once(&hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();

        let eng_a = FakeEngine::new("devA");
        let state_a = MemState::default();
        let stats = refresh_then_sync(&hub, &eng_a, &bundle, &state_a, "acct-1", "devA")
            .await
            .unwrap();
        assert_eq!(stats.applied, 1);
        assert!(eng_a.snapshot().iter().any(|(u, _, _)| u == "book-1"));
    }

    #[tokio::test]
    async fn refresh_then_sync_denies_an_enrolled_device_when_hub_has_no_registry() {
        // A device that has already adopted a signed registry (registry_seq > 0) must
        // refuse to sync if the hub now serves no registry, rather than silently
        // falling back to "accept all lanes" (which would let a hostile hub disable
        // the H3 device-authorization filter).
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default(); // no registry published
        let state = MemState::default();
        state.set_registry_seq("acct-1", 1).await.unwrap();

        let eng = FakeEngine::new("devA");
        let err = refresh_then_sync(&hub, &eng, &bundle, &state, "acct-1", "devA")
            .await
            .unwrap_err();
        assert!(matches!(err, SyncError::Registry(_)));
    }

    // Production-stack variant: the SAME sync_once pipeline, driven by the REAL cr-sqlite engine over
    // the production sqlx + SeaORM stack (two in-memory cr-sqlite DBs) instead of the
    // in-memory fake. Validates that the real CRDT engine converges through our
    // encrypt/transport/cursor loop on the stack the app actually uses.
    // Runs only with `--features crsqlite` (needs the vendored extension).
    #[cfg(feature = "crsqlite")]
    #[tokio::test(flavor = "multi_thread")]
    async fn real_crsqlite_two_devices_converge() {
        use crate::services::crsqlite_engine::CrSqliteMergeEngine;
        use sea_orm::{ActiveModelTrait, ConnectionTrait, EntityTrait, Set, Statement};

        // Seed a book + author into a real-schema engine (both are CRRs), exercising
        // the multi-table path. `before_save` is bypassed by setting the uuid PK.
        async fn seed(eng: &CrSqliteMergeEngine, book_uuid: &str, title: &str, author_uuid: &str) {
            crate::models::book::ActiveModel {
                id: Set(book_uuid.to_owned()),
                title: Set(title.to_owned()),
                created_at: Set("2026-06-29T00:00:00Z".to_owned()),
                updated_at: Set("2026-06-29T00:00:00Z".to_owned()),
                ..Default::default()
            }
            .insert(eng.db())
            .await
            .unwrap();
            crate::models::author::ActiveModel {
                id: Set(author_uuid.to_owned()),
                name: Set(format!("author {author_uuid}")),
                created_at: Set("2026-06-29T00:00:00Z".to_owned()),
                updated_at: Set("2026-06-29T00:00:00Z".to_owned()),
            }
            .insert(eng.db())
            .await
            .unwrap();
        }
        async fn book_uuids(eng: &CrSqliteMergeEngine) -> Vec<String> {
            let rows = eng
                .db()
                .query_all(Statement::from_string(
                    eng.db().get_database_backend(),
                    "SELECT uuid FROM books ORDER BY uuid".to_owned(),
                ))
                .await
                .unwrap();
            rows.iter()
                .map(|r| r.try_get("", "uuid").unwrap())
                .collect()
        }

        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let eng_b = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let state_a = MemState::default();
        let state_b = MemState::default();

        // Offline divergence across two CRR tables on two real cr-sqlite databases.
        seed(&eng_a, "book-1", "title from A", "author-1").await;
        seed(&eng_b, "book-1", "title from B", "author-2").await;
        crate::models::book::ActiveModel {
            id: Set("book-2".to_owned()),
            title: Set("only on B".to_owned()),
            created_at: Set("2026-06-29T00:00:00Z".to_owned()),
            updated_at: Set("2026-06-29T00:00:00Z".to_owned()),
            ..Default::default()
        }
        .insert(eng_b.db())
        .await
        .unwrap();

        for _ in 0..2 {
            sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
                .await
                .unwrap();
            sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
                .await
                .unwrap();
            sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
                .await
                .unwrap();
        }

        // Both books propagated to both devices (cr-sqlite picks the book-1 LWW
        // winner by its own HLC; we assert the row set converges).
        let books_a = book_uuids(&eng_a).await;
        let books_b = book_uuids(&eng_b).await;
        assert_eq!(books_a, books_b, "real cr-sqlite engines must converge");
        assert_eq!(books_a, vec!["book-1".to_string(), "book-2".to_string()]);
        // The author rows (a second CRR table) converged too.
        let authors_a = crate::models::author::Entity::find()
            .all(eng_a.db())
            .await
            .unwrap()
            .len();
        let authors_b = crate::models::author::Entity::find()
            .all(eng_b.db())
            .await
            .unwrap()
            .len();
        assert_eq!(authors_a, 2, "both authors must propagate");
        assert_eq!(authors_b, 2);

        // Honour the cr-sqlite teardown contract.
        eng_a.finalize().await.unwrap();
        eng_b.finalize().await.unwrap();
    }

    // What a device brought to the account must outlive its removal: a device that
    // had not read its lanes yet gets its books and its deletions from the device
    // that removed it, and nothing of what it writes once removed.
    // `joins_after` enrolls the third device after the removal; otherwise it was a
    // member all along and had not synced since.
    #[cfg(feature = "crsqlite")]
    async fn data_of_a_removed_device_reaches_a_late_device(joins_after: bool) {
        use crate::services::crsqlite_engine::CrSqliteMergeEngine;
        use sea_orm::{ActiveModelTrait, ConnectionTrait, EntityTrait, Set, Statement};

        async fn title(eng: &CrSqliteMergeEngine, uuid: &str) -> Option<String> {
            eng.db()
                .query_one(Statement::from_sql_and_values(
                    eng.db().get_database_backend(),
                    "SELECT title FROM books WHERE uuid = ?",
                    [uuid.into()],
                ))
                .await
                .unwrap()
                .map(|r| r.try_get("", "title").unwrap())
        }
        async fn add_book(eng: &CrSqliteMergeEngine, uuid: &str, title: &str) {
            crate::models::book::ActiveModel {
                id: Set(uuid.to_owned()),
                title: Set(title.to_owned()),
                created_at: Set("2026-06-29T00:00:00Z".to_owned()),
                updated_at: Set("2026-06-29T00:00:00Z".to_owned()),
                ..Default::default()
            }
            .insert(eng.db())
            .await
            .unwrap();
        }

        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let members: &[&str] = if joins_after {
            &["devA", "devB"]
        } else {
            &["devA", "devB", "devC"]
        };
        seed_registry(&hub, &registry_for(members), &bundle).await;
        let eng_a = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let eng_b = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let eng_c = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let state_a = MemState::default();
        let state_b = MemState::default();
        let state_c = MemState::default();

        // A creates a book every device present receives.
        add_book(&eng_a, "book-gone", "deleted later on the removed device").await;
        refresh_then_sync(&hub, &eng_a, &bundle, &state_a, "acct-1", "devA")
            .await
            .unwrap();
        refresh_then_sync(&hub, &eng_b, &bundle, &state_b, "acct-1", "devB")
            .await
            .unwrap();
        if !joins_after {
            refresh_then_sync(&hub, &eng_c, &bundle, &state_c, "acct-1", "devC")
                .await
                .unwrap();
            assert!(title(&eng_c, "book-gone").await.is_some());
        }

        // A deletes it and creates another; neither B nor C has synced since.
        crate::models::book::Entity::delete_by_id("book-gone".to_owned())
            .exec(eng_a.db())
            .await
            .unwrap();
        add_book(&eng_a, "book-a", "created on the removed device").await;
        refresh_then_sync(&hub, &eng_a, &bundle, &state_a, "acct-1", "devA")
            .await
            .unwrap();

        // B removes A.
        remove_device_keeping_its_data(
            &hub,
            &eng_b,
            &bundle,
            &state_b,
            "acct-1",
            "devA",
            "devB",
            &NoopCovers {},
            &NoopCovers {},
        )
        .await
        .unwrap();

        // A, removed, keeps writing and pushing.
        add_book(&eng_a, "book-late", "created after the removal").await;
        let mut edited: crate::models::book::ActiveModel =
            crate::models::book::Entity::find_by_id("book-a".to_owned())
                .one(eng_a.db())
                .await
                .unwrap()
                .unwrap()
                .into();
        edited.title = Set("edited after the removal".to_owned());
        edited.update(eng_a.db()).await.unwrap();
        sync_once(&hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();

        if joins_after {
            enroll_device(
                &hub,
                &state_b,
                &bundle,
                "acct-1",
                crate::crypto::device_registry::DeviceEntry {
                    device_id: "devC".to_owned(),
                    ed25519_pk: [0u8; 32],
                    x25519_pk: [0u8; 32],
                    name: "devC".to_owned(),
                },
            )
            .await
            .unwrap();
        }
        for _ in 0..2 {
            refresh_then_sync(&hub, &eng_b, &bundle, &state_b, "acct-1", "devB")
                .await
                .unwrap();
            refresh_then_sync(&hub, &eng_c, &bundle, &state_c, "acct-1", "devC")
                .await
                .unwrap();
        }

        for (device, eng) in [("B", &eng_b), ("C", &eng_c)] {
            assert_eq!(
                title(eng, "book-a").await.as_deref(),
                Some("created on the removed device"),
                "{device}: the removed device's book, as it was when the device was removed"
            );
            assert_eq!(
                title(eng, "book-gone").await,
                None,
                "{device}: the removed device's deletion"
            );
            assert_eq!(
                title(eng, "book-late").await,
                None,
                "{device}: nothing written after the removal"
            );
        }

        eng_a.finalize().await.unwrap();
        eng_b.finalize().await.unwrap();
        eng_c.finalize().await.unwrap();
    }

    #[cfg(feature = "crsqlite")]
    #[tokio::test(flavor = "multi_thread")]
    async fn real_crsqlite_data_of_a_removed_device_reaches_a_device_joining_later() {
        data_of_a_removed_device_reaches_a_late_device(true).await;
    }

    #[cfg(feature = "crsqlite")]
    #[tokio::test(flavor = "multi_thread")]
    async fn real_crsqlite_data_of_a_removed_device_reaches_a_member_that_had_not_synced() {
        data_of_a_removed_device_reaches_a_late_device(false).await;
    }

    // The cover a removed device had sent reaches a device that never read its
    // lanes, and does not replace the original on a device that holds it.
    #[tokio::test]
    async fn removal_takes_over_the_covers_of_the_removed_device() {
        async fn cycle(
            hub: &MemHub,
            bundle: &AccountKeyBundle,
            state: &MemState,
            device: &str,
            covers: &CollectingCovers,
        ) {
            refresh_then_sync_with_covers(
                hub,
                &FakeEngine::new(device),
                bundle,
                state,
                "acct-1",
                device,
                covers,
                covers,
            )
            .await
            .unwrap();
        }

        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        seed_registry(
            &hub,
            &registry_for(&["devA", "devB", "devC", "devD"]),
            &bundle,
        )
        .await;
        let (state_a, state_b, state_c, state_d) = (
            MemState::default(),
            MemState::default(),
            MemState::default(),
            MemState::default(),
        );
        let covers_a = CollectingCovers::default();
        let covers_b = CollectingCovers::default();
        let covers_c = CollectingCovers::default();
        let covers_d = CollectingCovers::default();

        // A pushes a cover; D receives it. B has not synced yet, C never does
        // before the removal.
        covers_a.to_push.lock().unwrap().push(OutboundCover {
            book_uuid: "book-1".to_string(),
            bytes: b"photo".to_vec(),
            hlc: 100,
        });
        cycle(&hub, &bundle, &state_a, "devA", &covers_a).await;
        cycle(&hub, &bundle, &state_d, "devD", &covers_d).await;
        assert_eq!(covers_d.written.lock().unwrap().len(), 1);

        // B removes A: the cycle inside brings the cover to B, which then holds it
        // as received (what the production sink records when it writes the file).
        let eng_b = FakeEngine::new("devB");
        let registry = refresh_authorized_devices(&hub, &state_b, "acct-1", &bundle)
            .await
            .unwrap();
        let ctx_b = SyncContext {
            account_id: "acct-1".to_string(),
            device_id: "devB".to_string(),
            authorized_devices: registry,
        };
        sync_once_with_covers(
            &hub, &eng_b, &bundle, &state_b, &ctx_b, &covers_b, &covers_b,
        )
        .await
        .unwrap();
        let (book, bytes, _) = covers_b.written.lock().unwrap()[0].clone();
        covers_b.received.lock().unwrap().insert(book, bytes);
        remove_device_keeping_its_data(
            &hub, &eng_b, &bundle, &state_b, "acct-1", "devA", "devB", &covers_b, &covers_b,
        )
        .await
        .unwrap();

        // C gets the cover from B's lane; D keeps the original.
        cycle(&hub, &bundle, &state_c, "devC", &covers_c).await;
        cycle(&hub, &bundle, &state_d, "devD", &covers_d).await;
        assert_eq!(
            *covers_c.written.lock().unwrap(),
            vec![("book-1".to_string(), b"photo".to_vec(), 99)],
            "the device that never read the removed device's lane gets its cover"
        );
        assert_eq!(
            covers_d.written.lock().unwrap().len(),
            1,
            "the original is not replaced by the copy taken over"
        );
    }

    // The device that took a cover over is removed in its turn: the cover it had
    // taken over is still held under the first device's lane, which is long gone.
    #[tokio::test]
    async fn removal_takes_over_a_cover_already_taken_over_once() {
        async fn cycle(
            hub: &MemHub,
            bundle: &AccountKeyBundle,
            state: &MemState,
            device: &str,
            covers: &CollectingCovers,
        ) {
            refresh_then_sync_with_covers(
                hub,
                &FakeEngine::new(device),
                bundle,
                state,
                "acct-1",
                device,
                covers,
                covers,
            )
            .await
            .unwrap();
        }
        // What the production sink records when it writes a received cover.
        fn hold_as_received(covers: &CollectingCovers) {
            let (book, bytes, _) = covers.written.lock().unwrap()[0].clone();
            covers.received.lock().unwrap().insert(book, bytes);
        }

        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        seed_registry(
            &hub,
            &registry_for(&["devA", "devB", "devD", "devF"]),
            &bundle,
        )
        .await;
        let (state_a, state_b, state_d, state_f) = (
            MemState::default(),
            MemState::default(),
            MemState::default(),
            MemState::default(),
        );
        let covers_a = CollectingCovers::default();
        let covers_b = CollectingCovers::default();
        let covers_d = CollectingCovers::default();
        let covers_f = CollectingCovers::default();

        covers_a.to_push.lock().unwrap().push(OutboundCover {
            book_uuid: "book-1".to_string(),
            bytes: b"photo".to_vec(),
            hlc: 100,
        });
        cycle(&hub, &bundle, &state_a, "devA", &covers_a).await;
        cycle(&hub, &bundle, &state_b, "devB", &covers_b).await;
        cycle(&hub, &bundle, &state_d, "devD", &covers_d).await;
        hold_as_received(&covers_b);
        hold_as_received(&covers_d);

        // B removes A, D reads B's copy, then D removes B.
        remove_device_keeping_its_data(
            &hub,
            &FakeEngine::new("devB"),
            &bundle,
            &state_b,
            "acct-1",
            "devA",
            "devB",
            &covers_b,
            &covers_b,
        )
        .await
        .unwrap();
        remove_device_keeping_its_data(
            &hub,
            &FakeEngine::new("devD"),
            &bundle,
            &state_d,
            "acct-1",
            "devB",
            "devD",
            &covers_d,
            &covers_d,
        )
        .await
        .unwrap();

        cycle(&hub, &bundle, &state_f, "devF", &covers_f).await;
        assert_eq!(
            *covers_f.written.lock().unwrap(),
            vec![("book-1".to_string(), b"photo".to_vec(), 99)],
            "the cover outlives the removal of the device that had taken it over"
        );
    }

    // A lane that does not open fails every cycle while its device is in the
    // registry. Removing that device must stay possible: the removal that keeps its
    // data fails and changes nothing, the bare one goes through.
    #[tokio::test]
    async fn a_device_whose_lane_does_not_open_can_still_be_removed() {
        let bundle = AccountKeyBundle::generate();
        let hub = MemHub::default();
        let state = MemState::default();
        seed_registry(&hub, &registry_for(&["devA", "devB"]), &bundle).await;
        hub.push(
            "devA",
            &[LanePush {
                opaque_id: bundle.opaque_id_b64("book", "book-x"),
                deleted: false,
                size_bucket: 8,
                blob: Some(encode_blob_standard(b"not a sealed lane")),
            }],
        )
        .await
        .unwrap();

        let eng_b = FakeEngine::new("devB");
        let kept = remove_device_keeping_its_data(
            &hub,
            &eng_b,
            &bundle,
            &state,
            "acct-1",
            "devA",
            "devB",
            &NoopCovers {},
            &NoopCovers {},
        )
        .await;
        assert!(matches!(kept, Err(SyncError::Crypto(_))));
        let published = refresh_authorized_devices(&hub, &state, "acct-1", &bundle)
            .await
            .unwrap()
            .unwrap();
        assert!(published.is_authorized("devA"), "the device stays");

        let updated = remove_device(&hub, &state, &bundle, "acct-1", "devA", "devB")
            .await
            .unwrap();
        assert!(!updated.is_authorized("devA"));
        // And the account syncs again.
        refresh_then_sync(&hub, &eng_b, &bundle, &state, "acct-1", "devB")
            .await
            .unwrap();
    }

    #[test]
    fn push_batches_bound_lanes_and_bytes() {
        // Lanes of the given blob sizes, each with an id of its own.
        let lanes = |sizes: &[usize]| -> Vec<LanePush> {
            sizes
                .iter()
                .enumerate()
                .map(|(i, &bytes)| LanePush {
                    opaque_id: format!("lane-{i}"),
                    deleted: false,
                    size_bucket: bytes as i64,
                    blob: Some("x".repeat(bytes)),
                })
                .collect()
        };
        // The size of each push, once checked that the pushes put end to end are
        // the lanes given, in their order: none dropped, none sent twice.
        let sizes = |lanes: &[LanePush]| -> Vec<usize> {
            let batches = push_batches(lanes);
            let sent: Vec<&str> = batches
                .iter()
                .flat_map(|batch| batch.iter().map(|lane| lane.opaque_id.as_str()))
                .collect();
            let given: Vec<&str> = lanes.iter().map(|lane| lane.opaque_id.as_str()).collect();
            assert_eq!(sent, given);
            batches.iter().map(|batch| batch.len()).collect()
        };
        assert_eq!(sizes(&[]), Vec::<usize>::new());
        // The lane cap alone.
        assert_eq!(
            sizes(&lanes(&vec![1; MAX_LANES_PER_PUSH + 1])),
            vec![MAX_LANES_PER_PUSH, 1]
        );
        // The byte budget: two lanes fill it, the third opens another push.
        let half = MAX_PUSH_BLOB_BYTES / 2;
        assert_eq!(sizes(&lanes(&[half, half, half])), vec![2, 1]);
        // A lane over the budget goes alone.
        assert_eq!(
            sizes(&lanes(&[1, MAX_PUSH_BLOB_BYTES + 1, 1])),
            vec![1, 1, 1]
        );
        // First in line, it opens no empty push.
        assert_eq!(sizes(&lanes(&[MAX_PUSH_BLOB_BYTES + 1, 1])), vec![1, 1]);
    }

    // Two people, one library: the book replicates, each keeps their own reading
    // state (`domain::household`), on the real cr-sqlite engine.
    #[cfg(feature = "crsqlite")]
    #[tokio::test(flavor = "multi_thread")]
    async fn real_crsqlite_household_readers_keep_their_own_reading() {
        use crate::services::book_service;
        use crate::services::crsqlite_engine::CrSqliteMergeEngine;
        use crate::services::household_service as household;

        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let eng_b = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let state_a = MemState::default();
        let state_b = MemState::default();
        let sync_both = || async {
            for _ in 0..2 {
                sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
                    .await
                    .unwrap();
                sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
                    .await
                    .unwrap();
            }
        };

        // Device A: a book already read, then its owner becomes the first reader.
        let book_id = book_service::create_book(
            eng_a.db(),
            crate::models::Book {
                title: "Dune".to_owned(),
                reading_status: Some("read".to_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .id
        .unwrap();
        household::create_reader(eng_a.db(), "Bruno").await.unwrap();
        sync_both().await;

        // Device B got the book and the first reader, and joins as a new reader.
        household::create_reader(eng_b.db(), "Alice").await.unwrap();
        let mut book = book_service::get_book(eng_b.db(), &book_id).await.unwrap();
        assert_eq!(book.reading_status.as_deref(), Some(""));
        book.reading_status = Some("reading".to_owned());
        book_service::update_book(eng_b.db(), &book_id, book)
            .await
            .unwrap();
        sync_both().await;

        let status = |eng: &CrSqliteMergeEngine| {
            let db = eng.db().clone();
            let id = book_id.clone();
            async move {
                book_service::get_book(&db, &id)
                    .await
                    .unwrap()
                    .reading_status
                    .unwrap()
            }
        };
        assert_eq!(status(&eng_a).await, "read", "Bruno keeps his reading");
        assert_eq!(status(&eng_b).await, "reading", "Alice keeps hers");
        assert_eq!(household::list_readers(eng_a.db()).await.unwrap().len(), 2);
        assert_eq!(household::list_readers(eng_b.db()).await.unwrap().len(), 2);

        eng_a.finalize().await.unwrap();
        eng_b.finalize().await.unwrap();
    }

    // A newer build replicates a table this build does not have yet (a mixed
    // fleet: one device updated, the other not). That is not a failure: the
    // older device must report nothing wrong, however many cycles it runs, and
    // must get the lane once it is upgraded, although the sender has no reason
    // to push that entity again.
    #[cfg(feature = "crsqlite")]
    #[tokio::test(flavor = "multi_thread")]
    async fn real_crsqlite_a_lane_for_a_table_this_build_lacks_waits_for_the_upgrade() {
        use crate::services::crsqlite_engine::CrSqliteMergeEngine;
        use sea_orm::{ActiveModelTrait, ConnectionTrait, Set, Statement};

        async fn exec(eng: &CrSqliteMergeEngine, sql: &str) {
            eng.db()
                .execute(Statement::from_string(
                    eng.db().get_database_backend(),
                    sql.to_owned(),
                ))
                .await
                .unwrap();
        }
        async fn add_future_table(eng: &CrSqliteMergeEngine) {
            exec(
                eng,
                "CREATE TABLE future_entities (\
                 id TEXT PRIMARY KEY NOT NULL, label TEXT NOT NULL DEFAULT '')",
            )
            .await;
            exec(eng, "SELECT crsql_as_crr('future_entities')").await;
        }
        async fn count(eng: &CrSqliteMergeEngine, table: &str) -> i64 {
            eng.db()
                .query_one(Statement::from_string(
                    eng.db().get_database_backend(),
                    format!("SELECT count(*) AS n FROM {table}"),
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get("", "n")
                .unwrap()
        }

        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let newer = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap()
            .replicating("future_entities");
        let older = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let state_newer = MemState::default();
        let state_older = MemState::default();

        add_future_table(&newer).await;
        exec(
            &newer,
            "INSERT INTO future_entities (id, label) VALUES ('future-1', 'from a newer build')",
        )
        .await;
        crate::models::book::ActiveModel {
            id: Set("book-1".to_owned()),
            title: Set("shared by both builds".to_owned()),
            created_at: Set("2026-10-01T00:00:00Z".to_owned()),
            updated_at: Set("2026-10-01T00:00:00Z".to_owned()),
            ..Default::default()
        }
        .insert(newer.db())
        .await
        .unwrap();

        // More cycles than a refused lane is retried, so a lane given up on
        // would show here.
        for cycle in 0..(MAX_PENDING_LANE_ATTEMPTS + 2) {
            sync_once(&*hub, &newer, &bundle, &state_newer, &ctx("devNewer"))
                .await
                .unwrap();
            let stats = sync_once(&*hub, &older, &bundle, &state_older, &ctx("devOlder"))
                .await
                .unwrap();
            assert_eq!(
                stats.failed, 0,
                "cycle {cycle}: a table this build lacks is not a sync failure"
            );
        }
        assert_eq!(
            count(&older, "books").await,
            1,
            "the known tables still converge"
        );

        // The upgrade brings the table, on the same database; the skipped lane
        // lands without the sender pushing anything again.
        add_future_table(&older).await;
        let upgraded = CrSqliteMergeEngine::new(older.db().clone()).replicating("future_entities");
        let stats = sync_once(&*hub, &upgraded, &bundle, &state_older, &ctx("devOlder"))
            .await
            .unwrap();
        assert_eq!(stats.failed, 0);
        assert_eq!(
            count(&upgraded, "future_entities").await,
            1,
            "the lane skipped before the upgrade is applied after it"
        );
        assert_eq!(
            count(&upgraded, "books").await,
            1,
            "the replay duplicates nothing"
        );

        newer.finalize().await.unwrap();
        upgraded.finalize().await.unwrap();
    }

    // A device whose database is a file, as on a real install, so that a backup
    // can be taken from it and restored over it.
    #[cfg(feature = "crsqlite")]
    mod file_device {
        pub(super) use crate::services::crsqlite_engine::CrSqliteMergeEngine;
        use sea_orm::{ActiveModelTrait, ConnectionTrait, Set, SqlxSqliteConnector, Statement};
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

        // What a boot does on an enrolled device: open the file with the
        // extension, migrate, promote the replicated tables.
        pub(super) async fn open_file(path: &std::path::Path) -> CrSqliteMergeEngine {
            let opts = SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
                .extension_with_entrypoint(
                    crate::infrastructure::crsqlite_dynamic::vendored_extension_path(),
                    "sqlite3_crsqlite_init",
                );
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .min_connections(1)
                .idle_timeout(None)
                .max_lifetime(None)
                .connect_with(opts)
                .await
                .unwrap();
            let db = SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
            crate::db::run_migrations(&db).await.unwrap();
            crate::infrastructure::crsqlite_crr::setup_crrs(&db)
                .await
                .unwrap();
            CrSqliteMergeEngine::new(db)
        }
        // What signing out does to the database: the replicated tables go back
        // to plain tables and the session goes. The sync watermarks stay.
        pub(super) async fn sign_out(eng: &CrSqliteMergeEngine) {
            crate::infrastructure::crsqlite_crr::teardown_crrs(eng.db())
                .await
                .unwrap();
            crate::services::account_session_service::clear(eng.db())
                .await
                .unwrap();
        }
        // What joining the account again does, restart included: the session is
        // written under a new device id, then the tables are promoted again. The
        // caller then syncs under that device id.
        pub(super) async fn join_again(
            eng: &CrSqliteMergeEngine,
            bundle: &crate::crypto::account_keys::AccountKeyBundle,
        ) {
            crate::services::account_session_service::persist(
                eng.db(),
                "lib-b",
                "acct-1",
                "r@e.org",
                "devB2",
                bundle,
            )
            .await
            .unwrap();
            crate::infrastructure::crsqlite_crr::setup_crrs(eng.db())
                .await
                .unwrap();
        }
        pub(super) async fn add_book(eng: &CrSqliteMergeEngine, uuid: &str, title: &str) {
            crate::models::book::ActiveModel {
                id: Set(uuid.to_owned()),
                title: Set(title.to_owned()),
                created_at: Set("2026-06-29T00:00:00Z".to_owned()),
                updated_at: Set("2026-06-29T00:00:00Z".to_owned()),
                ..Default::default()
            }
            .insert(eng.db())
            .await
            .unwrap();
        }
        pub(super) async fn set_title(eng: &CrSqliteMergeEngine, uuid: &str, title: &str) {
            eng.db()
                .execute(Statement::from_sql_and_values(
                    eng.db().get_database_backend(),
                    "UPDATE books SET title = ? WHERE uuid = ?",
                    [title.into(), uuid.into()],
                ))
                .await
                .unwrap();
        }
        // Every book as `(uuid, title)`, ordered: what two devices must agree on.
        pub(super) async fn books(eng: &CrSqliteMergeEngine) -> Vec<(String, String)> {
            let rows = eng
                .db()
                .query_all(Statement::from_string(
                    eng.db().get_database_backend(),
                    "SELECT uuid, title FROM books ORDER BY uuid".to_owned(),
                ))
                .await
                .unwrap();
            rows.iter()
                .map(|r| {
                    (
                        r.try_get("", "uuid").unwrap(),
                        r.try_get("", "title").unwrap(),
                    )
                })
                .collect()
        }
    }

    // A backup restored in Replace mode swaps the whole database file. The
    // account session, the cr-sqlite clocks and the sync watermarks all go back
    // to the day of the backup, while the device keeps its device id. Its next
    // lanes then carry an HLC (the local `db_version`) below the anti-rollback
    // floor the other devices recorded for it, and they drop them as replays.
    //
    // The restore is played for real: device B lives in a file, `VACUUM INTO`
    // takes the backup exactly as the backup writer does, and B reopens on it.
    // Its sync state is the SQLite store in the same file, so it goes back too.
    #[cfg(feature = "crsqlite")]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "known defect: a restored device's clock is below the floors its peers hold"]
    async fn real_crsqlite_a_restored_device_still_converges_with_its_peers() {
        use file_device::*;
        use sea_orm::ConnectionTrait;

        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("device-b.db");
        let backup = dir.path().join("device-b-backup.db");

        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let state_a = MemState::default();
        let eng_b = open_file(&live).await;
        let state_b = DbSyncStateStore::new(eng_b.db().clone());

        // B adds a book, both devices sync, and B takes its backup.
        add_book(&eng_b, "book-1", "first title").await;
        sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();
        eng_b
            .db()
            .execute_unprepared(&format!("VACUUM INTO '{}'", backup.display()))
            .await
            .unwrap();

        // After the backup B keeps working: it edits the book several times and
        // adds another one. A receives all of it, and its floor for B's lanes
        // rises to B's clock at that push.
        for n in 1..=5 {
            set_title(&eng_b, "book-1", &format!("edit {n} after the backup")).await;
        }
        add_book(&eng_b, "book-2", "added after the backup").await;
        sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();
        assert_eq!(books(&eng_a).await, books(&eng_b).await);
        let clock_before_restore = eng_b.local_version().await.unwrap();

        // The restore: B reopens on the backup, under the same device id.
        eng_b.finalize().await.unwrap();
        drop(state_b);
        drop(eng_b);
        let eng_b = open_file(&backup).await;
        let state_b = DbSyncStateStore::new(eng_b.db().clone());
        let clock_after_restore = eng_b.local_version().await.unwrap();
        assert!(
            clock_after_restore < clock_before_restore,
            "the restore brings B's clock back ({clock_after_restore} < {clock_before_restore})"
        );

        // B edits the book once more, and both devices sync twice over.
        set_title(&eng_b, "book-1", "edited after the restore").await;
        for _ in 0..2 {
            sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
                .await
                .unwrap();
            sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
                .await
                .unwrap();
        }

        let on_a = books(&eng_a).await;
        let on_b = books(&eng_b).await;
        // Both checks in one assertion, so a failure shows the two devices whole.
        let a_got_the_edit =
            on_a.contains(&("book-1".to_owned(), "edited after the restore".to_owned()));
        assert!(
            a_got_the_edit && on_a == on_b,
            "A must receive the edit B made after its restore, and the two devices \
             must hold the same books; A holds {on_a:?}, B holds {on_b:?}"
        );

        eng_a.finalize().await.unwrap();
        eng_b.finalize().await.unwrap();
    }

    // The way out offered to a user whose restore is refused while signed in:
    // sign out, restore, join the account again. A backup taken while signed in
    // brings the session back with it, so the user signs out once more on the
    // restored database, then joins again and gets a new device id. The other
    // devices hold no floor for that id. The promotion restarts the clock, and
    // joining resets the push watermark the backup brought back.
    //
    // Returns what A and B hold at the end, and the clocks seen on the way.
    #[cfg(feature = "crsqlite")]
    async fn restore_then_join_again(
        edit_before_first_sync: bool,
    ) -> (Vec<(String, String)>, Vec<(String, String)>, String) {
        use file_device::*;
        use sea_orm::ConnectionTrait;

        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("device-b.db");
        let backup = dir.path().join("device-b-backup.db");

        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let state_a = MemState::default();
        let eng_b = open_file(&live).await;
        let state_b = DbSyncStateStore::new(eng_b.db().clone());

        // B works for a while, both devices sync, and B takes its backup.
        add_book(&eng_b, "book-1", "first title").await;
        for n in 1..=3 {
            set_title(&eng_b, "book-1", &format!("edit {n} before the backup")).await;
        }
        sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();
        eng_b
            .db()
            .execute_unprepared(&format!("VACUUM INTO '{}'", backup.display()))
            .await
            .unwrap();

        // More work after the backup, synced as well.
        for n in 1..=5 {
            set_title(&eng_b, "book-1", &format!("edit {n} after the backup")).await;
        }
        add_book(&eng_b, "book-2", "added after the backup").await;
        sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();

        // The restore, then sign-out and a new enrollment on the restored file.
        eng_b.finalize().await.unwrap();
        drop(state_b);
        drop(eng_b);
        let eng_b = open_file(&backup).await;
        let state_b = DbSyncStateStore::new(eng_b.db().clone());
        let clock_restored = eng_b.local_version().await.unwrap();
        sign_out(&eng_b).await;
        join_again(&eng_b, &bundle).await;
        let clock_joined = eng_b.local_version().await.unwrap();
        let watermark = state_b.push_version("acct-1").await.unwrap();

        if !edit_before_first_sync {
            sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB2"))
                .await
                .unwrap();
            sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
                .await
                .unwrap();
        }
        set_title(&eng_b, "book-1", "edited after the restore").await;
        let clock_edited = eng_b.local_version().await.unwrap();
        for _ in 0..2 {
            sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB2"))
                .await
                .unwrap();
            sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
                .await
                .unwrap();
        }

        let on_a = books(&eng_a).await;
        let on_b = books(&eng_b).await;
        let clocks = format!(
            "clock of the restored file {clock_restored}, after joining again {clock_joined}, \
             after the edit {clock_edited}; push watermark after joining again {watermark}"
        );
        eng_a.finalize().await.unwrap();
        eng_b.finalize().await.unwrap();
        (on_a, on_b, clocks)
    }

    #[cfg(feature = "crsqlite")]
    #[tokio::test(flavor = "multi_thread")]
    async fn real_crsqlite_a_device_restored_then_joined_again_keeps_the_account_version() {
        let (on_a, on_b, clocks) = restore_then_join_again(true).await;
        // The edit made before the first sync loses to what the account holds.
        let account = [
            ("book-1".to_owned(), "edit 5 after the backup".to_owned()),
            ("book-2".to_owned(), "added after the backup".to_owned()),
        ];
        assert_eq!(on_a, account, "device A ({clocks})");
        assert_eq!(on_b, account, "device B ({clocks})");
    }

    #[cfg(feature = "crsqlite")]
    #[tokio::test(flavor = "multi_thread")]
    async fn real_crsqlite_a_device_restored_then_joined_again_converges_sync_first() {
        let (on_a, on_b, clocks) = restore_then_join_again(false).await;
        let expected = [
            ("book-1".to_owned(), "edited after the restore".to_owned()),
            ("book-2".to_owned(), "added after the backup".to_owned()),
        ];
        assert_eq!(on_a, expected, "device A ({clocks})");
        assert_eq!(on_b, expected, "device B ({clocks})");
    }

    // No restore here. Once a device joins its account again, both devices hold the
    // same books: what it added while signed out reaches the other, a book it
    // removed comes back, and a title the account had changed keeps the account's
    // value. On a title the account never changed, both sides are at the same column
    // version and the greater value wins.
    #[cfg(feature = "crsqlite")]
    #[tokio::test(flavor = "multi_thread")]
    async fn real_crsqlite_devices_agree_after_one_changed_books_while_signed_out() {
        use file_device::*;
        use sea_orm::ConnectionTrait;

        let dir = tempfile::tempdir().unwrap();
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let state_a = MemState::default();
        let eng_b = open_file(&dir.path().join("device-b.db")).await;
        let state_b = DbSyncStateStore::new(eng_b.db().clone());

        add_book(&eng_b, "book-1", "first title").await;
        for n in 1..=3 {
            set_title(&eng_b, "book-1", &format!("edit {n} while signed in")).await;
        }
        add_book(&eng_b, "book-3", "removed while signed out").await;
        add_book(&eng_b, "book-4", "m never changed").await;
        add_book(&eng_b, "book-5", "m never changed").await;
        sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();
        // B receives a book from A, which moves its hub cursor past its own lanes.
        add_book(&eng_a, "book-a", "added on A").await;
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();
        sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();

        sign_out(&eng_b).await;
        set_title(&eng_b, "book-1", "edited while signed out").await;
        add_book(&eng_b, "book-2", "added while signed out").await;
        set_title(&eng_b, "book-4", "z sorts after").await;
        set_title(&eng_b, "book-5", "a sorts before").await;
        eng_b
            .db()
            .execute_unprepared("DELETE FROM books WHERE uuid = 'book-3'")
            .await
            .unwrap();
        join_again(&eng_b, &bundle).await;
        let clock_joined = eng_b.local_version().await.unwrap();
        let watermark = state_b.push_version("acct-1").await.unwrap();

        for _ in 0..2 {
            sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB2"))
                .await
                .unwrap();
            sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
                .await
                .unwrap();
        }

        let on_a = books(&eng_a).await;
        let on_b = books(&eng_b).await;
        let expected = [
            ("book-1".to_owned(), "edit 3 while signed in".to_owned()),
            ("book-2".to_owned(), "added while signed out".to_owned()),
            ("book-3".to_owned(), "removed while signed out".to_owned()),
            ("book-4".to_owned(), "z sorts after".to_owned()),
            ("book-5".to_owned(), "m never changed".to_owned()),
            ("book-a".to_owned(), "added on A".to_owned()),
        ];
        let clocks = format!("clock {clock_joined}, push watermark {watermark}");
        assert_eq!(on_a, expected, "device A (after joining again: {clocks})");
        assert_eq!(on_b, expected, "device B (after joining again: {clocks})");

        eng_a.finalize().await.unwrap();
        eng_b.finalize().await.unwrap();
    }

    // The other side of the previous case: what the account removed while this
    // device was away must stay removed, although this device still holds it.
    #[cfg(feature = "crsqlite")]
    #[tokio::test(flavor = "multi_thread")]
    async fn real_crsqlite_a_book_removed_on_the_account_does_not_come_back_on_joining_again() {
        use file_device::*;
        use sea_orm::ConnectionTrait;

        let dir = tempfile::tempdir().unwrap();
        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let state_a = MemState::default();
        let eng_b = open_file(&dir.path().join("device-b.db")).await;
        let state_b = DbSyncStateStore::new(eng_b.db().clone());

        add_book(&eng_b, "book-1", "kept").await;
        add_book(&eng_b, "book-2", "removed on A").await;
        sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB"))
            .await
            .unwrap();
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();

        sign_out(&eng_b).await;
        eng_a
            .db()
            .execute_unprepared("DELETE FROM books WHERE uuid = 'book-2'")
            .await
            .unwrap();
        sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
            .await
            .unwrap();
        join_again(&eng_b, &bundle).await;

        for _ in 0..2 {
            sync_once(&*hub, &eng_b, &bundle, &state_b, &ctx("devB2"))
                .await
                .unwrap();
            sync_once(&*hub, &eng_a, &bundle, &state_a, &ctx("devA"))
                .await
                .unwrap();
        }

        let expected = [("book-1".to_owned(), "kept".to_owned())];
        assert_eq!(books(&eng_a).await, expected, "device A");
        assert_eq!(books(&eng_b).await, expected, "device B");

        eng_a.finalize().await.unwrap();
        eng_b.finalize().await.unwrap();
    }

    // Covers travel as files on their own lanes, and the latest wins: a photo chosen
    // while signed out, more recent than the account's cover, survives the join and
    // goes out to the other devices.
    #[cfg(feature = "crsqlite")]
    #[tokio::test(flavor = "multi_thread")]
    async fn real_crsqlite_a_cover_replaced_while_signed_out_survives_the_join() {
        use crate::services::cover_sync::{DbCoverSource, FsCoverSink};
        use file_device::*;
        use sea_orm::ConnectionTrait;
        use std::path::Path;

        fn write_photo(path: &Path, rgb: [u8; 3]) {
            image::RgbImage::from_pixel(8, 8, image::Rgb(rgb))
                .save(path)
                .unwrap();
        }
        fn is_red(path: &Path) -> bool {
            // The middle of the image: the thumbnail may pad its edges.
            let image = image::open(path).unwrap().to_rgb8();
            let pixel = image.get_pixel(image.width() / 2, image.height() / 2).0;
            pixel[0] > 200 && pixel[2] < 60
        }
        fn is_blue(path: &Path) -> bool {
            let image = image::open(path).unwrap().to_rgb8();
            let pixel = image.get_pixel(image.width() / 2, image.height() / 2).0;
            pixel[2] > 200 && pixel[0] < 60
        }
        async fn sync_with_covers(
            hub: &MemHub,
            eng: &CrSqliteMergeEngine,
            bundle: &AccountKeyBundle,
            state: &dyn SyncStateStore,
            device: &str,
            covers: &Path,
        ) {
            let source = DbCoverSource::new(eng.db().clone(), covers.to_path_buf());
            let sink = FsCoverSink::new(eng.db().clone(), covers.to_path_buf());
            let stats =
                sync_once_with_covers(hub, eng, bundle, state, &ctx(device), &source, &sink)
                    .await
                    .unwrap();
            source.mark_pushed(&stats.pushed_covers).await.unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let covers_a = dir.path().join("covers-a");
        let covers_b = dir.path().join("covers-b");
        std::fs::create_dir_all(&covers_a).unwrap();
        std::fs::create_dir_all(&covers_b).unwrap();
        let photo_a = covers_a.join("book-1.jpg");
        let photo_b = covers_b.join("book-1.jpg");

        let bundle = Arc::new(AccountKeyBundle::generate());
        let hub = Arc::new(MemHub::default());
        let eng_a = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let state_a = MemState::default();
        let eng_b = open_file(&dir.path().join("device-b.db")).await;
        let state_b = DbSyncStateStore::new(eng_b.db().clone());

        add_book(&eng_a, "book-1", "a book with a photo").await;
        eng_a
            .db()
            .execute_unprepared("UPDATE books SET cover_url = 'book-1.jpg' WHERE uuid = 'book-1'")
            .await
            .unwrap();
        write_photo(&photo_a, [255, 0, 0]);
        sync_with_covers(&hub, &eng_a, &bundle, &state_a, "devA", &covers_a).await;
        sync_with_covers(&hub, &eng_b, &bundle, &state_b, "devB", &covers_b).await;
        assert!(is_red(&photo_b), "B first receives the account's cover");

        sign_out(&eng_b).await;
        write_photo(&photo_b, [0, 0, 255]);
        // A later date than the recorded one, so the new photo counts as changed.
        std::fs::File::options()
            .write(true)
            .open(&photo_b)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();
        join_again(&eng_b, &bundle).await;

        for _ in 0..2 {
            sync_with_covers(&hub, &eng_b, &bundle, &state_b, "devB2", &covers_b).await;
            sync_with_covers(&hub, &eng_a, &bundle, &state_a, "devA", &covers_a).await;
        }

        assert!(is_blue(&photo_b), "device B keeps the more recent photo");
        assert!(is_blue(&photo_a), "device A receives it");

        eng_a.finalize().await.unwrap();
        eng_b.finalize().await.unwrap();
    }
}
