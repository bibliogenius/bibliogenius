//! The serving side of the account exchange over the local network (ADR-075, D3 to D5).
//!
//! A device of an account asks another device of the same account for the lanes it
//! authored, without the hub. The request is an E2EE envelope (ADR-003) of type
//! [`LANES_REQUEST`]; the answer is a sealed [`LANES_RESPONSE`] carrying the very lanes
//! the hub would hand out (same opaque id, same blob, same AAD), so the requester feeds
//! them to the pipeline it already has: H3 against the registry, the H5 floor, the retry
//! queue.
//!
//! What sets this type apart from every other message of the endpoint is who may send
//! it. The sender is not a row of `peers`: it is an entry of the account's signed device
//! registry, read from the local copy (`registry_blob`), never from the hub. A device
//! the registry does not list, or no longer lists, gets the answer of any unknown
//! sender. The serving side only reads, with one exception: a [`PULL_REQUEST`] makes it
//! run, once, the pull its person could start by hand, from the sender the registry names
//! (ADR-075, D5). The request carries nothing, it is rate limited per sender, and the pull
//! it sets off asks nobody to pull in turn. Nothing else a peer sends makes it write
//! anything (D4).
//!
//! This module holds what can be tested without a network: the wire types, who may ask,
//! the ceilings on what a peer may ask for, the rate limit and the page itself. Taking
//! the session lock and the HTTP status codes belong to the callers.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::crypto::account_keys::AccountKeyBundle;
use crate::crypto::device_registry::DeviceRegistry;
use crate::crypto::envelope::{ClearMessage, EncryptedEnvelope};
use crate::crypto::errors::CryptoError;
use crate::services::account_sync_client::encode_blob_standard;
use crate::services::account_sync_engine::{
    CHANGE_PAGE_LANES, COVER_ENTITY_TYPE, ChangeCursor, MergeEngine, OutboundCover, SyncError,
    SyncStateStore, local_registry_copy, seal_lane,
};
use crate::services::crypto_service::{CryptoService, NonceStore, PeerInfo};

/// `message_type` of a request for the lanes a device authored.
pub const LANES_REQUEST: &str = "account_lanes_request";
/// `message_type` of the sealed answer to [`LANES_REQUEST`].
pub const LANES_RESPONSE: &str = "account_lanes_response";

/// `message_type` of the request to pull from the sender. It carries nothing: the
/// answer to it is the pull the receiver makes on its own account, from the sender it
/// found in its own registry and its own view of the network.
pub const PULL_REQUEST: &str = "account_pull_request";
/// `message_type` of the sealed answer to [`PULL_REQUEST`], sent once the pull is over.
pub const PULL_RESPONSE: &str = "account_pull_response";

/// Requests to pull one authorized device may send in [`PULL_RATE_WINDOW`]. A pull is the
/// costly part of the exchange, and a person taps a button: a handful a minute is plenty.
pub const PULL_RATE_MAX_REQUESTS: usize = 5;
pub const PULL_RATE_WINDOW: Duration = Duration::from_secs(60);

/// Whether a message type is one the devices of an account send each other over the local
/// network: the registry decides who may send it, not the `peers` table.
pub fn is_account_lan_message(message_type: &str) -> bool {
    message_type == LANES_REQUEST || message_type == PULL_REQUEST
}

/// Most lanes one answer carries, whatever the requester asks for.
pub const MAX_REQUEST_LANES: usize = CHANGE_PAGE_LANES;
/// Most changeset bytes one answer carries before sealing, whatever the requester asks
/// for. The lane that crosses the line is still included.
///
/// The figure is small on purpose: a sealed lane does not compress, and the envelope
/// carries its ciphertext as a JSON array of numbers, so a page weighs about seven times
/// its changesets on the wire (measured: 3 MiB of changesets, 21 MB of JSON). 512 KiB
/// keeps a full page near 4 MB.
pub const MAX_REQUEST_BYTES: usize = 512 * 1024;
/// Covers one request may ask the bytes of. A synced cover is at most 31 KiB, so this many
/// fit a page of [`MAX_REQUEST_BYTES`]; asking for more is a request that is not one.
pub const MAX_COVERS_PER_REQUEST: usize = 16;
/// Entries of the cover list one answer carries. Far above the custom covers of a real
/// library; a list cut here says so ([`LanesResponse::cover_list_truncated`]) instead of
/// passing for complete.
pub const MAX_COVER_LIST: usize = 20_000;
/// Longest table name a cursor may carry. The names of the replicated tables are short.
const MAX_CURSOR_TABLE_BYTES: usize = 128;
/// Longest packed primary key a cursor may carry. A uuid packs to about forty bytes.
const MAX_CURSOR_KEY_BYTES: usize = 1024;

/// Requests one authorized device may send in [`RATE_WINDOW`]. A first copy of a library
/// of 5,000 books takes a few dozen pages of rows and one request per sixteen covers,
/// so this does not slow an honest requester.
pub const RATE_MAX_REQUESTS: usize = 240;
pub const RATE_WINDOW: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

/// What a device asks of another one. Every field has a default: a newer build may add
/// some and an older one must still read the rest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LanesRequest {
    /// The `registry_seq` the requester adopted last. When the serving device holds a
    /// higher one, its registry rides the answer (D3).
    #[serde(default)]
    pub registry_seq: u64,
    /// What the requester wants: rows (the default), the list of covers, or the bytes of
    /// some of them.
    #[serde(default)]
    pub part: LanesPart,
    /// Where to continue the rows: the complete version stored for this peer, or the
    /// position inside a version the requester keeps in memory for one exchange.
    #[serde(default)]
    pub cursor: ChangeCursor,
    /// Lanes wanted in this page. Capped at [`MAX_REQUEST_LANES`]; 0 asks for the cap.
    #[serde(default)]
    pub max_lanes: u32,
    /// Changeset bytes wanted in this page. Capped at [`MAX_REQUEST_BYTES`]; 0 asks for
    /// the cap.
    #[serde(default)]
    pub max_bytes: u32,
}

/// Which part of what a device authored a request is about.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LanesPart {
    /// A page of the rows, from `cursor`.
    #[default]
    Rows,
    /// The covers this device authored, as [`CoverEntry`] values. No cursor: the list is
    /// short and a cursor on a file's time would skip a cover that was renamed after
    /// the fact (ADR-075, "Before PR 2", point 3).
    CoverList,
    /// The bytes of these covers, at most [`MAX_COVERS_PER_REQUEST`] of them. The
    /// requester asks for those whose time is above its floor.
    Covers { book_uuids: Vec<String> },
}

/// A cover this device authored: the book and the file's time, which is the cover lane's
/// HLC. The requester compares it with its floor and asks only for what is above it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverEntry {
    pub book_uuid: String,
    pub h: i64,
}

/// What a device can serve of its covers. SQLite and the covers directory in production.
#[async_trait]
pub trait LanCovers: Send + Sync {
    /// The covers this device authored as `(book_uuid, file mtime)`, by book.
    async fn authored(&self) -> Result<Vec<(String, i64)>, SyncError>;
    /// The bytes of the wanted covers among those it authored, in the order asked, until
    /// `max_bytes` are reached: the rest comes back in [`CoverBatch::deferred`]. A cover
    /// it does not serve is dropped, not deferred.
    async fn read(&self, book_uuids: &[String], max_bytes: usize) -> Result<CoverBatch, SyncError>;
}

/// The answer of [`LanCovers::read`].
pub struct CoverBatch {
    pub covers: Vec<OutboundCover>,
    /// Wanted covers not looked at because the page was full: asked again, they are served.
    pub deferred: Vec<String>,
}

/// A device with no covers directory (the server binary) serves none.
pub struct NoCovers;

#[async_trait]
impl LanCovers for NoCovers {
    async fn authored(&self) -> Result<Vec<(String, i64)>, SyncError> {
        Ok(Vec::new())
    }
    async fn read(&self, _: &[String], _: usize) -> Result<CoverBatch, SyncError> {
        Ok(CoverBatch {
            covers: Vec::new(),
            deferred: Vec::new(),
        })
    }
}

/// One sealed lane, as the hub would serve it minus its `change_seq`, which a device
/// reached directly does not have.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireLane {
    pub opaque_id: String,
    /// The device that sealed it: the AAD it was sealed under.
    pub device_id: String,
    pub deleted: bool,
    /// Standard base64 ciphertext.
    pub blob: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LanesStatus {
    Ok,
    /// The request could not be read: a cursor that is not one.
    BadRequest,
    /// The requester sent too many requests; it asks again later.
    RateLimited,
    /// The serving device cannot serve now (its merge engine is not ready, or a lane
    /// could not be sealed). Nothing is wrong with the request.
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanesResponse {
    pub status: LanesStatus,
    /// The serving device's `db_version`, read before the page was built. Once the last
    /// page is applied it is the complete version the requester keeps for this peer.
    /// Only an answer to [`LanesPart::Rows`] carries it; the others leave it at 0.
    #[serde(default)]
    pub db_version: i64,
    /// The requester's cursor was above `db_version` (a restored device, D2): the page
    /// starts from the beginning and any position the requester kept is void.
    #[serde(default)]
    pub restarted: bool,
    #[serde(default)]
    pub lanes: Vec<WireLane>,
    /// Where the next page starts, `None` when this was the last one.
    #[serde(default)]
    pub next: Option<ChangeCursor>,
    /// The serving device's signed registry (standard base64), only when it is more
    /// recent than the requester's.
    #[serde(default)]
    pub registry: Option<String>,
    /// For [`LanesPart::CoverList`]: the covers this device authored.
    #[serde(default)]
    pub cover_list: Vec<CoverEntry>,
    /// The list was cut at [`MAX_COVER_LIST`]: it is not the whole list.
    #[serde(default)]
    pub cover_list_truncated: bool,
    /// For [`LanesPart::Covers`]: wanted covers the page had no room for. Ask again.
    #[serde(default)]
    pub deferred_covers: Vec<String>,
}

impl LanesResponse {
    fn empty(status: LanesStatus) -> Self {
        Self {
            status,
            db_version: 0,
            restarted: false,
            lanes: Vec::new(),
            next: None,
            registry: None,
            cover_list: Vec::new(),
            cover_list_truncated: false,
            deferred_covers: Vec::new(),
        }
    }
}

/// How a [`PULL_REQUEST`] ended on the device that received it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullStatus {
    /// The device pulled from the sender and the exchange completed.
    Done,
    /// The sender asked too often: it asks again later.
    RateLimited,
    /// The device could not pull now. [`PullResponse::reason`] says why.
    Unavailable,
}

/// What a [`PULL_REQUEST`] carries.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct PullRequest {
    /// The sender's exchange is an automatic one: the pull it sets off waits as little as
    /// the sender does and shows nothing. Absent (a tap, an older build): a pull as a tap
    /// makes it.
    #[serde(default)]
    pub automatic: bool,
}

/// The answer to a [`PULL_REQUEST`]. The sender trusts `Done` as the confirmation that the
/// other device is up to date with what it holds: nothing else vouches for it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PullResponse {
    pub status: PullStatus,
    /// Why the device could not pull (`peer_not_seen`, `restart_required`, `failed`...).
    #[serde(default)]
    pub reason: Option<String>,
}

/// What a device does when an account device asks it to pull. The pull is one direction
/// of the exchange the person would start by hand, and it never asks anyone to pull in
/// turn: two devices cannot set each other off for ever.
pub trait PullBack: Send + Sync {
    /// Take what a pull needs, without waiting for it. `None`: this device is running an
    /// exchange of its own, the requester asks again.
    fn begin(&self) -> Option<Box<dyn PendingPull + '_>>;
}

/// A pull this device is ready to run.
#[async_trait]
pub trait PendingPull: Send + Sync {
    /// `automatic` is [`PullRequest::automatic`].
    async fn pull_from(&self, peer_device_id: &str, automatic: bool) -> Result<(), String>;
}

/// A device with no road to its peers.
pub struct NoPullBack {}

impl PullBack for NoPullBack {
    fn begin(&self) -> Option<Box<dyn PendingPull + '_>> {
        Some(Box::new(NoPullBack {}))
    }
}

#[async_trait]
impl PendingPull for NoPullBack {
    async fn pull_from(&self, _: &str, _: bool) -> Result<(), String> {
        Err("cannot_pull".to_string())
    }
}

/// The other devices of the account as the keys an envelope is matched against. This
/// device is left out, and so is every older enrollment of it (the same keys and name
/// under another `device_id`): nobody asks itself.
pub fn senders_of(registry: &DeviceRegistry, own_device_id: &str) -> Vec<PeerInfo> {
    let own = registry.device_group_ids(own_device_id);
    registry
        .devices
        .iter()
        .filter(|d| !own.contains(&d.device_id))
        .filter_map(peer_info_of)
        .collect()
}

/// The keys an envelope to or from the device of `entry` is matched against, or `None`
/// when its Ed25519 key is not a valid point.
pub fn peer_info_of(entry: &crate::crypto::device_registry::DeviceEntry) -> Option<PeerInfo> {
    let verifying_key = ed25519_dalek::VerifyingKey::from_bytes(&entry.ed25519_pk).ok()?;
    Some(PeerInfo {
        verifying_key,
        x25519_public: x25519_dalek::PublicKey::from(entry.x25519_pk),
    })
}

/// Whether `sender` is one of the other devices of the account: both its keys are the
/// two keys of one registry entry.
pub fn is_account_device(
    registry: &DeviceRegistry,
    own_device_id: &str,
    sender: &PeerInfo,
) -> bool {
    let own = registry.device_group_ids(own_device_id);
    registry.devices.iter().any(|d| {
        !own.contains(&d.device_id)
            && d.ed25519_pk == sender.verifying_key.to_bytes()
            && d.x25519_pk == *sender.x25519_public.as_bytes()
    })
}

/// The `device_id` of the registry entry whose two keys are the sender's. A device that
/// joined again has several, all authorized: the last is its current id, the one it serves
/// its lanes under.
pub fn device_id_of(registry: &DeviceRegistry, sender: &PeerInfo) -> Option<String> {
    registry
        .current_entry_for_keys(
            &sender.verifying_key.to_bytes(),
            sender.x25519_public.as_bytes(),
        )
        .map(|d| d.device_id.clone())
}

/// A sliding-window limit on the requests of each device. Only a sender already
/// authenticated against the registry is counted, so the table cannot grow beyond the
/// number of devices an account ever listed.
pub struct RateLimiter {
    max: usize,
    window: Duration,
    hits: Mutex<HashMap<[u8; 32], VecDeque<Instant>>>,
}

impl RateLimiter {
    pub fn new(max: usize, window: Duration) -> Self {
        Self {
            max,
            window,
            hits: Mutex::new(HashMap::new()),
        }
    }

    /// Whether the device `who` (its Ed25519 key) may send one more request at `now`.
    /// A refused request is not counted: a requester told to wait is not pushed back
    /// further for asking again.
    pub fn allow(&self, who: [u8; 32], now: Instant) -> bool {
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        let seen = hits.entry(who).or_default();
        while seen
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= self.window)
        {
            seen.pop_front();
        }
        if seen.len() >= self.max {
            return false;
        }
        seen.push_back(now);
        true
    }
}

/// A sliding-window limit on the requests of each network address, counted before anything
/// is known of the sender. The gate below is shared by the whole network: without this, one
/// host sending a few requests a second, with no key at all, would use it up and make every
/// device of the account answer "busy".
///
/// The table is filled by senders nobody has authenticated, so it is bounded: at its cap,
/// expired entries are dropped, and if it is still full a new address goes through without
/// being counted (the shared gate still counts it). IPv6 addresses count by their /64.
pub struct SourceLimiter {
    max: usize,
    window: Duration,
    tracked_max: usize,
    table: Mutex<SourceTable>,
}

#[derive(Default)]
struct SourceTable {
    hits: HashMap<u128, VecDeque<Instant>>,
    /// When the table was last cleaned of expired entries.
    cleaned_at: Option<Instant>,
    /// How many times it was, for the tests.
    cleanups: usize,
}

impl SourceLimiter {
    pub fn new(max: usize, window: Duration, tracked_max: usize) -> Self {
        Self {
            max,
            window,
            tracked_max,
            table: Mutex::new(SourceTable::default()),
        }
    }

    fn key(ip: IpAddr) -> u128 {
        match ip.to_canonical() {
            IpAddr::V4(v4) => u128::from(v4.to_ipv6_mapped()),
            IpAddr::V6(v6) => u128::from(v6) & (u128::MAX << 64),
        }
    }

    fn table(&self) -> std::sync::MutexGuard<'_, SourceTable> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether `ip` may send one more request at `now`. A refused request is not counted.
    pub fn allow(&self, ip: IpAddr, now: Instant) -> bool {
        let key = Self::key(ip);
        let mut table = self.table();
        if !table.hits.contains_key(&key) && table.hits.len() >= self.tracked_max {
            // Cleaned once per window: an entry only expires with the window, and a flood of
            // new addresses would otherwise have every request scan the whole table.
            let due = table
                .cleaned_at
                .is_none_or(|at| now.saturating_duration_since(at) >= self.window);
            if due {
                let window = self.window;
                table.hits.retain(|_, seen| {
                    seen.back()
                        .is_some_and(|t| now.saturating_duration_since(*t) < window)
                });
                table.cleaned_at = Some(now);
                table.cleanups += 1;
            }
            if table.hits.len() >= self.tracked_max {
                return true;
            }
        }
        let seen = table.hits.entry(key).or_default();
        while seen
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= self.window)
        {
            seen.pop_front();
        }
        if seen.len() >= self.max {
            return false;
        }
        seen.push_back(now);
        true
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.table().hits.len()
    }

    #[cfg(test)]
    fn cleanups(&self) -> usize {
        self.table().cleanups
    }
}

/// Requests one address may send in [`GATE_WINDOW`]: above what an honest device needs
/// (60 in the worst minute measured, 240 allowed it), well below the shared gate.
pub const SOURCE_MAX_REQUESTS: usize = 300;
/// How many addresses [`SourceLimiter`] follows at once.
pub const SOURCE_TRACKED_MAX: usize = 1024;

/// Requests the process takes from anyone, in [`GATE_WINDOW`], before it looks at who
/// asks. Naming the sender reads and verifies the registry and tries the envelope against
/// its devices, so without a cap on this step a flood of envelopes from nobody would keep
/// the processor and the database connection busy at the expense of the app. Well
/// above what an honest first copy needs (one request per page), well below a flood.
pub const GATE_MAX_REQUESTS: usize = 600;
pub const GATE_WINDOW: Duration = Duration::from_secs(60);
/// The key under which [`RateLimiter::allow`] counts every request of the gate.
pub const GATE_KEY: [u8; 32] = [0; 32];

/// The per-device limit of the running process.
/// The limit on requests to pull, per sending device: each one makes this device run a pull.
pub static LAN_PULL_RATE: std::sync::LazyLock<RateLimiter> =
    std::sync::LazyLock::new(|| RateLimiter::new(PULL_RATE_MAX_REQUESTS, PULL_RATE_WINDOW));
pub static LAN_RATE: std::sync::LazyLock<RateLimiter> =
    std::sync::LazyLock::new(|| RateLimiter::new(RATE_MAX_REQUESTS, RATE_WINDOW));

/// The per-address limit of the running process, applied before the shared gate.
pub static LAN_SOURCE_GATE: std::sync::LazyLock<SourceLimiter> = std::sync::LazyLock::new(|| {
    SourceLimiter::new(SOURCE_MAX_REQUESTS, GATE_WINDOW, SOURCE_TRACKED_MAX)
});

/// The gate of the running process, applied before the sender is known.
pub static LAN_GATE: std::sync::LazyLock<RateLimiter> =
    std::sync::LazyLock::new(|| RateLimiter::new(GATE_MAX_REQUESTS, GATE_WINDOW));

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

/// This device, ready to answer: its engine, its state, and the open trousseau.
pub struct LanServer<'a> {
    pub engine: &'a dyn MergeEngine,
    pub state: &'a dyn SyncStateStore,
    pub bundle: &'a AccountKeyBundle,
    pub account_id: &'a str,
    pub device_id: &'a str,
    pub covers: &'a dyn LanCovers,
    /// What the device does when a peer asks it to pull.
    pub pull_back: &'a dyn PullBack,
}

/// A cursor is what the requester kept from an earlier answer, or nothing. Anything else
/// is refused before it reaches a query: a negative version, a table name or a key
/// longer than any real one.
pub(crate) fn cursor_is_sane(cursor: &ChangeCursor) -> bool {
    cursor.version >= 0
        && cursor.last.as_ref().is_none_or(|(table, key)| {
            table.len() <= MAX_CURSOR_TABLE_BYTES && key.len() <= MAX_CURSOR_KEY_BYTES
        })
}

impl LanServer<'_> {
    /// The registry this device authorizes the exchange by, with the blob it was read
    /// from. `None` when this device is not an authorized device of the account (never
    /// enrolled, or removed): it serves nobody. Unlike the hub road, an absent registry
    /// never means "accept every lane" here.
    pub async fn registry(&self) -> Result<Option<(DeviceRegistry, Vec<u8>)>, SyncError> {
        let Some((registry, blob)) =
            local_registry_copy(self.state, self.account_id, self.bundle).await?
        else {
            return Ok(None);
        };
        Ok(registry
            .is_authorized(self.device_id)
            .then_some((registry, blob)))
    }

    /// Answer one request from a device already recognised in `registry`.
    pub async fn serve(
        &self,
        registry: &DeviceRegistry,
        registry_blob: &[u8],
        request: &LanesRequest,
    ) -> LanesResponse {
        let mut response = match &request.part {
            LanesPart::Rows => self.serve_rows(request).await,
            LanesPart::CoverList => self.serve_cover_list().await,
            LanesPart::Covers { book_uuids } => self.serve_covers(book_uuids).await,
        };
        if response.status == LanesStatus::Ok && registry.registry_seq > request.registry_seq {
            response.registry = Some(encode_blob_standard(registry_blob));
        }
        response
    }

    /// The list of the covers this device authored.
    async fn serve_cover_list(&self) -> LanesResponse {
        let authored = match self.covers.authored().await {
            Ok(list) => list,
            Err(e) => {
                tracing::warn!(error = %e, "account lanes: could not list the covers");
                return LanesResponse::empty(LanesStatus::Unavailable);
            }
        };
        let truncated = authored.len() > MAX_COVER_LIST;
        let mut response = LanesResponse::empty(LanesStatus::Ok);
        response.cover_list = authored
            .into_iter()
            .take(MAX_COVER_LIST)
            .map(|(book_uuid, h)| CoverEntry { book_uuid, h })
            .collect();
        response.cover_list_truncated = truncated;
        response
    }

    /// The sealed lanes of the wanted covers, the way the hub carries them: the cover
    /// entity type, the book's uuid, the file's time as the HLC.
    async fn serve_covers(&self, book_uuids: &[String]) -> LanesResponse {
        if book_uuids.len() > MAX_COVERS_PER_REQUEST {
            return LanesResponse::empty(LanesStatus::BadRequest);
        }
        let batch = match self.covers.read(book_uuids, MAX_REQUEST_BYTES).await {
            Ok(batch) => batch,
            Err(e) => {
                tracing::warn!(error = %e, "account lanes: could not read the covers");
                return LanesResponse::empty(LanesStatus::Unavailable);
            }
        };
        let mut response = LanesResponse::empty(LanesStatus::Ok);
        for cover in batch.covers {
            let sealed = seal_lane(
                self.bundle,
                self.account_id.as_bytes(),
                self.device_id.as_bytes(),
                COVER_ENTITY_TYPE.to_string(),
                cover.book_uuid,
                false,
                cover.bytes,
                cover.hlc,
            );
            match sealed {
                Ok(lane) => response.lanes.push(WireLane {
                    opaque_id: lane.opaque_id,
                    device_id: self.device_id.to_string(),
                    deleted: lane.deleted,
                    blob: lane.blob,
                }),
                Err(e) => {
                    tracing::warn!(error = %e, "account lanes: could not seal a cover");
                    return LanesResponse::empty(LanesStatus::Unavailable);
                }
            }
        }
        response.deferred_covers = batch.deferred;
        response
    }

    /// One page of the rows this device authored.
    async fn serve_rows(&self, request: &LanesRequest) -> LanesResponse {
        if !cursor_is_sane(&request.cursor) {
            return LanesResponse::empty(LanesStatus::BadRequest);
        }
        let version = match self.engine.local_version().await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e.0, "account lanes: no local version, not serving");
                return LanesResponse::empty(LanesStatus::Unavailable);
            }
        };
        // D2: a cursor above this device's clock means it went back (a restore). The
        // requester would get nothing above its cursor and never know, so the page
        // starts from the beginning and the answer says so.
        let restarted = request.cursor.version > version;
        let cursor = if restarted {
            ChangeCursor::default()
        } else {
            request.cursor.clone()
        };
        let max_lanes = match request.max_lanes as usize {
            0 => MAX_REQUEST_LANES,
            n => n.min(MAX_REQUEST_LANES),
        };
        let max_bytes = match request.max_bytes as usize {
            0 => MAX_REQUEST_BYTES,
            n => n.min(MAX_REQUEST_BYTES),
        };
        let page = match self
            .engine
            .changes_page(&cursor, max_lanes, max_bytes)
            .await
        {
            Ok(page) => page,
            Err(e) => {
                tracing::warn!(error = %e.0, "account lanes: could not read a page");
                return LanesResponse::empty(LanesStatus::Unavailable);
            }
        };
        let mut lanes = Vec::with_capacity(page.changes.len());
        for change in page.changes {
            let sealed = seal_lane(
                self.bundle,
                self.account_id.as_bytes(),
                self.device_id.as_bytes(),
                change.entity.entity_type,
                change.entity.entity_uuid,
                change.deleted,
                change.changeset,
                change.hlc,
            );
            match sealed {
                Ok(lane) => lanes.push(WireLane {
                    opaque_id: lane.opaque_id,
                    device_id: self.device_id.to_string(),
                    deleted: lane.deleted,
                    blob: lane.blob,
                }),
                Err(e) => {
                    tracing::warn!(error = %e, "account lanes: could not seal a lane");
                    return LanesResponse::empty(LanesStatus::Unavailable);
                }
            }
        }
        LanesResponse {
            status: LanesStatus::Ok,
            db_version: page.version,
            restarted,
            lanes,
            next: page.next,
            ..LanesResponse::empty(LanesStatus::Ok)
        }
    }
}

// ---------------------------------------------------------------------------
// The envelope
// ---------------------------------------------------------------------------

/// What reached the serving side.
pub enum LanInput<'a> {
    /// An envelope no paired library recognised: opened against the account's devices.
    Envelope(&'a EncryptedEnvelope),
    /// A message the endpoint already opened for a paired library. That library may be
    /// a device of the account as well; the registry decides, not the `peers` row.
    Opened {
        sender: &'a PeerInfo,
        message: &'a ClearMessage,
    },
}

/// What the endpoint does next.
pub enum LanOutcome {
    /// The sealed answer, sent with a 200.
    Answer(Box<EncryptedEnvelope>),
    /// The sender is not a device of this account, or this device cannot serve it: the
    /// reply of any unknown sender, with the error the envelope earned.
    Refused(CryptoError),
    /// A device of the account asks this one to pull while it cannot: it asks again.
    Busy,
}

/// Open, authorize, rate-limit and answer one request. `now` is the clock of the rate
/// limit.
pub async fn handle<N: NonceStore>(
    server: &LanServer<'_>,
    crypto: &CryptoService<N>,
    limiter: &RateLimiter,
    now: Instant,
    input: LanInput<'_>,
) -> LanOutcome {
    let (registry, blob) = match server.registry().await {
        Ok(Some(copy)) => copy,
        Ok(None) => return LanOutcome::Refused(CryptoError::UnknownSender),
        Err(e) => {
            tracing::warn!(error = %e, "account lanes: the local registry is not usable");
            return LanOutcome::Refused(CryptoError::UnknownSender);
        }
    };

    let (sender, message) = match input {
        LanInput::Envelope(envelope) => {
            let candidates = senders_of(&registry, server.device_id);
            match crypto.open(envelope, &candidates) {
                Ok((message, index)) => (candidates[index].clone(), message),
                Err(e) => return LanOutcome::Refused(e),
            }
        }
        LanInput::Opened { sender, message } => {
            if !is_account_device(&registry, server.device_id, sender) {
                return LanOutcome::Refused(CryptoError::UnknownSender);
            }
            (sender.clone(), message.clone())
        }
    };
    // The answer carries the id of the request it answers, so that nobody between the two
    // devices can keep one back and give it for a later request.
    let request_id = message.message_id.clone();
    // Registry devices get these two message types and nothing else of the endpoint.
    let (reply_type, payload) = match message.message_type.as_str() {
        LANES_REQUEST => {
            let response = if !limiter.allow(sender.verifying_key.to_bytes(), now) {
                LanesResponse::empty(LanesStatus::RateLimited)
            } else {
                match serde_json::from_value::<LanesRequest>(message.payload) {
                    Ok(request) => server.serve(&registry, &blob, &request).await,
                    Err(_) => LanesResponse::empty(LanesStatus::BadRequest),
                }
            };
            (LANES_RESPONSE, serde_json::to_value(&response))
        }
        PULL_REQUEST => {
            // Before the rate limits: a requester turned away as busy retries, and those
            // tries must not use up its requests.
            let Some(pending) = server.pull_back.begin() else {
                return LanOutcome::Busy;
            };
            // Who to pull from is the sender found in the registry, and where it is comes
            // from this device's own view of the network. The message only says how long
            // to wait and whether to tell the person.
            let automatic = serde_json::from_value::<PullRequest>(message.payload)
                .unwrap_or_default()
                .automatic;
            let response = if !limiter.allow(sender.verifying_key.to_bytes(), now)
                || !LAN_PULL_RATE.allow(sender.verifying_key.to_bytes(), now)
            {
                PullResponse {
                    status: PullStatus::RateLimited,
                    reason: None,
                }
            } else {
                match device_id_of(&registry, &sender) {
                    Some(peer) => match pending.pull_from(&peer, automatic).await {
                        Ok(()) => PullResponse {
                            status: PullStatus::Done,
                            reason: None,
                        },
                        Err(reason) => PullResponse {
                            status: PullStatus::Unavailable,
                            reason: Some(reason),
                        },
                    },
                    None => PullResponse {
                        status: PullStatus::Unavailable,
                        reason: Some("unknown_device".to_string()),
                    },
                }
            };
            (PULL_RESPONSE, serde_json::to_value(&response))
        }
        _ => return LanOutcome::Refused(CryptoError::UnknownSender),
    };
    let payload = match payload {
        Ok(payload) => payload,
        Err(e) => {
            tracing::warn!(error = %e, "account lanes: could not encode the answer");
            return LanOutcome::Refused(CryptoError::Serialization(e.to_string()));
        }
    };
    let answer = ClearMessage {
        message_type: reply_type.to_string(),
        payload,
        timestamp: chrono::Utc::now().timestamp(),
        message_id: uuid::Uuid::new_v4().to_string(),
        correlation_id: Some(request_id),
        reply_to_mailbox: None,
        reply_to_write_token: None,
    };
    match crypto.seal(&sender.x25519_public, &answer) {
        Ok(envelope) => LanOutcome::Answer(Box::new(envelope)),
        Err(e) => LanOutcome::Refused(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::device_registry::DeviceEntry;
    use crate::crypto::identity::NodeIdentity;
    use crate::services::account_sync_engine::{
        ChangePage, DbSyncStateStore, EntityRef, InboundChange, LaneBlob, MergeEngineError,
        OutboundChange,
    };
    use crate::services::crypto_service::InMemoryNonceStore;
    use async_trait::async_trait;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use sea_orm::{ConnectOptions, ConnectionTrait, Database, Statement};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const ACCOUNT: &str = "acct-1";

    /// What the fake engine was asked for, and what it holds.
    struct FakeEngine {
        version: i64,
        changes: Vec<OutboundChange>,
        next: Option<ChangeCursor>,
        asked: Mutex<Vec<(ChangeCursor, usize, usize)>>,
    }

    impl FakeEngine {
        fn new(version: i64, changes: Vec<OutboundChange>) -> Self {
            Self {
                version,
                changes,
                next: None,
                asked: Mutex::new(Vec::new()),
            }
        }
        fn asked(&self) -> Vec<(ChangeCursor, usize, usize)> {
            self.asked.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl MergeEngine for FakeEngine {
        async fn local_version(&self) -> Result<i64, MergeEngineError> {
            Ok(self.version)
        }
        async fn changes_since(&self, _: i64) -> Result<Vec<OutboundChange>, MergeEngineError> {
            Ok(self.changes.clone())
        }
        async fn changes_page(
            &self,
            after: &ChangeCursor,
            max_lanes: usize,
            max_bytes: usize,
        ) -> Result<ChangePage, MergeEngineError> {
            self.asked
                .lock()
                .unwrap()
                .push((after.clone(), max_lanes, max_bytes));
            Ok(ChangePage {
                changes: self.changes.clone(),
                next: self.next.clone(),
                version: self.version,
            })
        }
        async fn apply(
            &self,
            _: &InboundChange,
        ) -> Result<crate::services::account_sync_engine::ApplyOutcome, MergeEngineError> {
            unreachable!("the serving side never writes")
        }
    }

    fn change(uuid: &str, hlc: i64) -> OutboundChange {
        OutboundChange {
            entity: EntityRef {
                entity_type: "book".to_string(),
                entity_uuid: uuid.to_string(),
            },
            deleted: false,
            changeset: format!("changeset of {uuid}").into_bytes(),
            hlc,
        }
    }

    fn entry(device_id: &str, identity: &NodeIdentity, name: &str) -> DeviceEntry {
        DeviceEntry {
            device_id: device_id.to_string(),
            ed25519_pk: identity.verifying_key().to_bytes(),
            x25519_pk: identity.x25519_public_key().to_bytes(),
            name: name.to_string(),
        }
    }

    fn peer_info(identity: &NodeIdentity) -> PeerInfo {
        PeerInfo {
            verifying_key: identity.verifying_key(),
            x25519_public: identity.x25519_public_key(),
        }
    }

    async fn state_with(
        bundle: &AccountKeyBundle,
        devices: Vec<DeviceEntry>,
        seq: u64,
    ) -> DbSyncStateStore {
        let mut opts = ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1);
        let db = Database::connect(opts).await.unwrap();
        db.execute(Statement::from_string(
            db.get_database_backend(),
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
        let state = DbSyncStateStore::new(db);
        if seq > 0 {
            let registry = DeviceRegistry {
                account_id: ACCOUNT.to_string(),
                registry_seq: seq,
                devices,
            };
            let blob = registry.sign(&bundle.signing_key()).unwrap();
            state
                .store_registry(ACCOUNT, seq as i64, &blob)
                .await
                .unwrap();
        }
        state
    }

    /// Two devices of one account and a stranger, each with its own identity.
    struct World {
        bundle: AccountKeyBundle,
        server: NodeIdentity,
        requester: NodeIdentity,
        stranger: NodeIdentity,
        state: DbSyncStateStore,
    }

    impl World {
        async fn new() -> Self {
            let bundle = AccountKeyBundle::generate();
            let server = NodeIdentity::generate();
            let requester = NodeIdentity::generate();
            let state = state_with(
                &bundle,
                vec![
                    entry("dev-server", &server, "Server"),
                    entry("dev-requester", &requester, "Requester"),
                ],
                3,
            )
            .await;
            Self {
                bundle,
                server,
                requester,
                stranger: NodeIdentity::generate(),
                state,
            }
        }

        fn lan<'a>(&'a self, engine: &'a FakeEngine) -> LanServer<'a> {
            self.lan_with(engine, &NoCovers)
        }

        fn lan_with<'a>(
            &'a self,
            engine: &'a FakeEngine,
            covers: &'a dyn LanCovers,
        ) -> LanServer<'a> {
            LanServer {
                engine,
                state: &self.state,
                bundle: &self.bundle,
                account_id: ACCOUNT,
                device_id: "dev-server",
                covers,
                pull_back: &NoPullBack {},
            }
        }

        /// A sealed request from `from`, addressed to the serving device.
        fn request(
            &self,
            from: &NodeIdentity,
            message_type: &str,
            payload: serde_json::Value,
        ) -> EncryptedEnvelope {
            let crypto = CryptoService::new(clone_identity(from), InMemoryNonceStore::new());
            crypto
                .seal(
                    &self.server.x25519_public_key(),
                    &ClearMessage {
                        message_type: message_type.to_string(),
                        payload,
                        timestamp: chrono::Utc::now().timestamp(),
                        message_id: uuid::Uuid::new_v4().to_string(),
                        correlation_id: None,
                        reply_to_mailbox: None,
                        reply_to_write_token: None,
                    },
                )
                .unwrap()
        }

        fn server_crypto(&self) -> CryptoService<InMemoryNonceStore> {
            CryptoService::new(clone_identity(&self.server), InMemoryNonceStore::new())
        }

        /// Open the sealed answer the way the requester would.
        fn open_answer(&self, envelope: &EncryptedEnvelope) -> LanesResponse {
            let crypto =
                CryptoService::new(clone_identity(&self.requester), InMemoryNonceStore::new());
            let (message, _) = crypto.open(envelope, &[peer_info(&self.server)]).unwrap();
            assert_eq!(message.message_type, LANES_RESPONSE);
            serde_json::from_value(message.payload).unwrap()
        }
    }

    fn clone_identity(identity: &NodeIdentity) -> NodeIdentity {
        let (signing, x25519) = identity.export_secret_bytes();
        NodeIdentity::from_bytes(&signing, &x25519)
    }

    fn lanes_payload(request: &LanesRequest) -> serde_json::Value {
        serde_json::to_value(request).unwrap()
    }

    fn open_lane(world: &World, lane: &WireLane) -> LaneBlob {
        let oid: [u8; 32] = URL_SAFE_NO_PAD
            .decode(&lane.opaque_id)
            .unwrap()
            .try_into()
            .unwrap();
        let blob = crate::services::account_sync_client::decode_blob_standard(
            lane.blob.as_deref().unwrap(),
        )
        .unwrap();
        let plain = world
            .bundle
            .open_entity(ACCOUNT.as_bytes(), &oid, lane.device_id.as_bytes(), &blob)
            .unwrap();
        rmp_serde::from_slice(&plain).unwrap()
    }

    // -- who may ask --------------------------------------------------------

    #[tokio::test]
    async fn only_the_other_devices_of_the_account_may_ask() {
        let w = World::new().await;
        let (registry, _) = w
            .lan(&FakeEngine::new(1, vec![]))
            .registry()
            .await
            .unwrap()
            .unwrap();

        let senders = senders_of(&registry, "dev-server");
        assert_eq!(senders.len(), 1);
        assert_eq!(
            senders[0].verifying_key.to_bytes(),
            w.requester.verifying_key().to_bytes()
        );
        assert!(is_account_device(
            &registry,
            "dev-server",
            &peer_info(&w.requester)
        ));
        assert!(!is_account_device(
            &registry,
            "dev-server",
            &peer_info(&w.server)
        ));
        assert!(!is_account_device(
            &registry,
            "dev-server",
            &peer_info(&w.stranger)
        ));
        // Both keys of the SAME entry: one device's signing key with another's
        // encryption key is nobody.
        let mixed = PeerInfo {
            verifying_key: w.requester.verifying_key(),
            x25519_public: w.stranger.x25519_public_key(),
        };
        assert!(!is_account_device(&registry, "dev-server", &mixed));
    }

    #[tokio::test]
    async fn an_older_enrollment_of_this_device_is_not_a_sender() {
        let w = World::new().await;
        let registry = DeviceRegistry {
            account_id: ACCOUNT.to_string(),
            registry_seq: 4,
            devices: vec![
                entry("dev-server", &w.server, "Server"),
                entry("dev-server-old", &w.server, "Server"),
                entry("dev-requester", &w.requester, "Requester"),
            ],
        };
        assert_eq!(senders_of(&registry, "dev-server").len(), 1);
        assert!(!is_account_device(
            &registry,
            "dev-server",
            &peer_info(&w.server)
        ));
    }

    #[tokio::test]
    async fn a_device_the_registry_dropped_serves_nobody() {
        let w = World::new().await;
        let mut other = World::new().await;
        // Its own copy of the registry no longer lists it.
        other.state = state_with(
            &other.bundle,
            vec![entry("dev-requester", &other.requester, "Requester")],
            5,
        )
        .await;
        let engine = FakeEngine::new(1, vec![]);
        assert!(other.lan(&engine).registry().await.unwrap().is_none());
        assert!(w.lan(&engine).registry().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn without_a_registry_nobody_is_authorized() {
        let mut w = World::new().await;
        w.state = state_with(&w.bundle, vec![], 0).await;
        let engine = FakeEngine::new(1, vec![change("b1", 1)]);
        let envelope = w.request(
            &w.requester,
            LANES_REQUEST,
            lanes_payload(&LanesRequest::default()),
        );
        let out = handle(
            &w.lan(&engine),
            &w.server_crypto(),
            &RateLimiter::new(10, RATE_WINDOW),
            Instant::now(),
            LanInput::Envelope(&envelope),
        )
        .await;
        assert!(matches!(
            out,
            LanOutcome::Refused(CryptoError::UnknownSender)
        ));
        assert!(engine.asked().is_empty());
    }

    #[test]
    fn one_address_cannot_use_up_the_requests_of_the_others() {
        let limiter = SourceLimiter::new(2, Duration::from_secs(10), 8);
        let t0 = Instant::now();
        let (a, b): (IpAddr, IpAddr) = (
            "192.168.1.10".parse().unwrap(),
            "192.168.1.11".parse().unwrap(),
        );

        assert!(limiter.allow(a, t0));
        assert!(limiter.allow(a, t0));
        assert!(!limiter.allow(a, t0), "a third request inside the window");
        assert!(limiter.allow(b, t0), "another address has its own count");
        assert!(limiter.allow(a, t0 + Duration::from_secs(11)));
        // An IPv4 address seen through an IPv6 socket is the same address.
        let mapped: IpAddr = "::ffff:192.168.1.11".parse().unwrap();
        assert!(limiter.allow(mapped, t0));
        assert!(!limiter.allow(b, t0));
    }

    #[test]
    fn the_addresses_of_one_ipv6_network_count_together() {
        let limiter = SourceLimiter::new(1, Duration::from_secs(10), 8);
        let t0 = Instant::now();
        let first: IpAddr = "fd12:3456:789a:1::1".parse().unwrap();
        let same_network: IpAddr = "fd12:3456:789a:1:dead:beef::2".parse().unwrap();
        let other_network: IpAddr = "fd12:3456:789a:2::1".parse().unwrap();

        assert!(limiter.allow(first, t0));
        assert!(!limiter.allow(same_network, t0));
        assert!(limiter.allow(other_network, t0));
    }

    /// The table is filled by senders nobody has authenticated: it stops at its cap, and a
    /// full table lets a new address through (the gate behind it still counts it) rather
    /// than refusing the honest device that comes next.
    #[test]
    fn the_table_of_addresses_stops_growing_and_locks_nobody_out() {
        let limiter = SourceLimiter::new(1, Duration::from_secs(10), 3);
        let t0 = Instant::now();
        for n in 0..3u8 {
            assert!(limiter.allow(IpAddr::from([10, 0, 0, n]), t0));
        }
        let newcomer = IpAddr::from([10, 0, 1, 1]);

        assert!(limiter.allow(newcomer, t0));
        assert!(
            limiter.allow(newcomer, t0),
            "not tracked while the table is full"
        );
        assert_eq!(limiter.tracked(), 3);
        // Once the window has passed the old entries are dropped and the newcomer counts.
        let later = t0 + Duration::from_secs(11);
        assert!(limiter.allow(newcomer, later));
        assert!(!limiter.allow(newcomer, later));
        assert_eq!(limiter.tracked(), 1);
    }

    /// A full table is cleaned once per window, not on every request of an address it does
    /// not hold: a flood from many addresses would otherwise make each request scan it all.
    #[test]
    fn a_full_table_is_cleaned_once_per_window() {
        let limiter = SourceLimiter::new(1, Duration::from_secs(10), 3);
        let t0 = Instant::now();
        for n in 0..3u8 {
            limiter.allow(IpAddr::from([10, 0, 0, n]), t0);
        }

        for n in 0..50u8 {
            limiter.allow(IpAddr::from([10, 0, 1, n]), t0 + Duration::from_secs(1));
        }

        assert_eq!(limiter.cleanups(), 1);
        // The next window cleans again.
        limiter.allow(IpAddr::from([10, 0, 2, 0]), t0 + Duration::from_secs(11));
        assert_eq!(limiter.cleanups(), 2);
    }

    #[test]
    fn the_rate_limit_slides_and_spares_the_others() {
        let limiter = RateLimiter::new(2, Duration::from_secs(10));
        let t0 = Instant::now();
        let (a, b) = ([1u8; 32], [2u8; 32]);
        assert!(limiter.allow(a, t0));
        assert!(limiter.allow(a, t0 + Duration::from_secs(1)));
        assert!(!limiter.allow(a, t0 + Duration::from_secs(2)));
        // Another device has its own count.
        assert!(limiter.allow(b, t0 + Duration::from_secs(2)));
        // A refused request was not counted: the window opens when the first one leaves.
        assert!(limiter.allow(a, t0 + Duration::from_secs(10)));
        assert!(!limiter.allow(a, t0 + Duration::from_secs(10)));
        assert!(limiter.allow(a, t0 + Duration::from_secs(11)));
    }

    /// The device that joined again answers under its latest id, so that is the one to pull
    /// from; pulling from an older id of the same device drops every lane as foreign and the
    /// device would still answer that it had pulled.
    #[tokio::test]
    async fn a_device_that_joined_again_is_pulled_from_under_its_latest_id() {
        let mut w = World::new().await;
        w.state = state_with(
            &w.bundle,
            vec![
                entry("dev-requester-old", &w.requester, "Requester"),
                entry("dev-server", &w.server, "Server"),
                entry("dev-requester", &w.requester, "Requester"),
            ],
            3,
        )
        .await;
        let pull = RecordingPull::new(Ok(()));

        ask_pull(&w, &w.requester, &pull, serde_json::json!({}))
            .await
            .unwrap();

        assert_eq!(pull.pulled(), ["dev-requester"]);
    }

    #[test]
    fn only_the_two_account_messages_are_left_to_the_registry() {
        assert!(is_account_lan_message(LANES_REQUEST));
        assert!(is_account_lan_message(PULL_REQUEST));
        // The answers are not requests, and no other message type is the registry's to take.
        assert!(!is_account_lan_message(LANES_RESPONSE));
        assert!(!is_account_lan_message(PULL_RESPONSE));
        assert!(!is_account_lan_message("book_sync_request"));
    }

    // -- the request to pull ------------------------------------------------

    /// What the device was asked to pull from, and how the pull ends.
    struct RecordingPull {
        pulled: Mutex<Vec<String>>,
        outcome: Result<(), String>,
        busy: AtomicBool,
        /// [`PullRequest::automatic`] of each pull made.
        automatic: Mutex<Vec<bool>>,
    }

    impl RecordingPull {
        fn new(outcome: Result<(), String>) -> Self {
            Self {
                pulled: Mutex::new(Vec::new()),
                outcome,
                busy: AtomicBool::new(false),
                automatic: Mutex::new(Vec::new()),
            }
        }
        fn pulled(&self) -> Vec<String> {
            self.pulled.lock().unwrap().clone()
        }
    }

    impl PullBack for RecordingPull {
        fn begin(&self) -> Option<Box<dyn PendingPull + '_>> {
            (!self.busy.load(Ordering::SeqCst)).then(|| Box::new(self) as Box<dyn PendingPull + '_>)
        }
    }

    #[async_trait]
    impl PendingPull for &RecordingPull {
        async fn pull_from(&self, peer_device_id: &str, automatic: bool) -> Result<(), String> {
            self.automatic.lock().unwrap().push(automatic);
            self.pulled.lock().unwrap().push(peer_device_id.to_string());
            self.outcome.clone()
        }
    }

    /// Ask the serving device to pull, as `from` would, and read the answer as `from` would.
    async fn ask_pull(
        w: &World,
        from: &NodeIdentity,
        pull: &RecordingPull,
        payload: serde_json::Value,
    ) -> Option<PullResponse> {
        let engine = FakeEngine::new(1, vec![]);
        let lan = LanServer {
            pull_back: pull,
            ..w.lan(&engine)
        };
        let envelope = w.request(from, PULL_REQUEST, payload);
        let out = handle(
            &lan,
            &w.server_crypto(),
            &RateLimiter::new(1000, RATE_WINDOW),
            Instant::now(),
            LanInput::Envelope(&envelope),
        )
        .await;
        let LanOutcome::Answer(sealed) = out else {
            return None;
        };
        let crypto = CryptoService::new(clone_identity(from), InMemoryNonceStore::new());
        let (message, _) = crypto.open(&sealed, &[peer_info(&w.server)]).unwrap();
        assert_eq!(message.message_type, PULL_RESPONSE);
        Some(serde_json::from_value(message.payload).unwrap())
    }

    #[tokio::test]
    async fn a_device_of_the_account_that_asks_is_pulled_from_and_told_when_it_is_done() {
        let w = World::new().await;
        let pull = RecordingPull::new(Ok(()));

        let answer = ask_pull(&w, &w.requester, &pull, serde_json::json!({}))
            .await
            .expect("an authorized device is answered");

        assert_eq!(answer.status, PullStatus::Done);
        assert_eq!(pull.pulled(), ["dev-requester"]);
    }

    /// Turned away as busy, a requester retries: those tries must not count against its
    /// few requests to pull.
    #[tokio::test]
    async fn a_request_to_pull_turned_away_as_busy_is_not_counted() {
        let w = World::new().await;
        let pull = RecordingPull::new(Ok(()));
        pull.busy.store(true, Ordering::SeqCst);
        for _ in 0..=PULL_RATE_MAX_REQUESTS {
            assert!(
                ask_pull(&w, &w.requester, &pull, serde_json::json!({}))
                    .await
                    .is_none(),
                "a busy device gives no answer of its own"
            );
        }
        assert!(pull.pulled().is_empty());

        pull.busy.store(false, Ordering::SeqCst);
        let answer = ask_pull(&w, &w.requester, &pull, serde_json::json!({}))
            .await
            .unwrap();

        assert_eq!(answer.status, PullStatus::Done);
    }

    #[tokio::test]
    async fn the_device_pulled_from_is_the_one_the_registry_names_not_one_the_message_names() {
        let w = World::new().await;
        let pull = RecordingPull::new(Ok(()));

        // The message says whatever it likes: it names nobody.
        ask_pull(
            &w,
            &w.requester,
            &pull,
            serde_json::json!({ "device_id": "dev-stranger", "url": "http://10.0.0.1:1" }),
        )
        .await
        .unwrap();

        assert_eq!(pull.pulled(), ["dev-requester"]);
    }

    /// A tap and an older build say nothing: the pull is made as a tap makes it.
    #[tokio::test]
    async fn the_request_says_whether_the_exchange_is_automatic() {
        let w = World::new().await;
        let pull = RecordingPull::new(Ok(()));

        for payload in [
            serde_json::json!({ "automatic": true }),
            serde_json::json!({ "automatic": false }),
            serde_json::json!({}),
            serde_json::json!({ "automatic": "yes" }),
        ] {
            ask_pull(&w, &w.requester, &pull, payload).await.unwrap();
        }

        assert_eq!(*pull.automatic.lock().unwrap(), [true, false, false, false]);
    }

    #[tokio::test]
    async fn a_stranger_cannot_make_the_device_pull() {
        let w = World::new().await;
        let pull = RecordingPull::new(Ok(()));

        let answer = ask_pull(&w, &w.stranger, &pull, serde_json::json!({})).await;

        assert!(answer.is_none(), "refused like any unknown sender");
        assert!(pull.pulled().is_empty());
    }

    #[tokio::test]
    async fn a_pull_that_cannot_be_made_is_said_with_its_reason() {
        let w = World::new().await;
        let pull = RecordingPull::new(Err("peer_not_seen".to_string()));

        let answer = ask_pull(&w, &w.requester, &pull, serde_json::json!({}))
            .await
            .unwrap();

        assert_eq!(answer.status, PullStatus::Unavailable);
        assert_eq!(answer.reason.as_deref(), Some("peer_not_seen"));
    }

    #[tokio::test]
    async fn a_device_asking_again_and_again_is_limited() {
        let w = World::new().await;
        let engine = FakeEngine::new(1, vec![]);
        let pull = RecordingPull::new(Ok(()));
        let lan = LanServer {
            pull_back: &pull,
            ..w.lan(&engine)
        };
        let crypto = w.server_crypto();
        let limiter = RateLimiter::new(1000, RATE_WINDOW);
        let now = Instant::now();

        let mut statuses = Vec::new();
        for _ in 0..=PULL_RATE_MAX_REQUESTS {
            let envelope = w.request(&w.requester, PULL_REQUEST, serde_json::json!({}));
            let LanOutcome::Answer(sealed) =
                handle(&lan, &crypto, &limiter, now, LanInput::Envelope(&envelope)).await
            else {
                panic!("an authorized device is always answered");
            };
            let requester =
                CryptoService::new(clone_identity(&w.requester), InMemoryNonceStore::new());
            let (message, _) = requester.open(&sealed, &[peer_info(&w.server)]).unwrap();
            let answer: PullResponse = serde_json::from_value(message.payload).unwrap();
            statuses.push(answer.status);
        }

        assert_eq!(statuses.pop(), Some(PullStatus::RateLimited));
        assert!(statuses.iter().all(|s| *s == PullStatus::Done));
        assert_eq!(pull.pulled().len(), PULL_RATE_MAX_REQUESTS);
    }

    #[tokio::test]
    async fn a_device_that_cannot_pull_says_so() {
        let w = World::new().await;
        let engine = FakeEngine::new(1, vec![]);
        let envelope = w.request(&w.requester, PULL_REQUEST, serde_json::json!({}));
        let LanOutcome::Answer(sealed) = handle(
            &w.lan(&engine),
            &w.server_crypto(),
            &RateLimiter::new(1000, RATE_WINDOW),
            Instant::now(),
            LanInput::Envelope(&envelope),
        )
        .await
        else {
            panic!("answered");
        };
        let requester = CryptoService::new(clone_identity(&w.requester), InMemoryNonceStore::new());
        let (message, _) = requester.open(&sealed, &[peer_info(&w.server)]).unwrap();
        let answer: PullResponse = serde_json::from_value(message.payload).unwrap();
        assert_eq!(answer.status, PullStatus::Unavailable);
    }

    // -- the page -----------------------------------------------------------

    #[tokio::test]
    async fn a_page_carries_sealed_lanes_the_account_can_open() {
        let w = World::new().await;
        let engine = FakeEngine::new(7, vec![change("b1", 5), change("b2", 6)]);
        let lan = w.lan(&engine);
        let (registry, blob) = lan.registry().await.unwrap().unwrap();

        let answer = lan
            .serve(
                &registry,
                &blob,
                &LanesRequest {
                    registry_seq: 3,
                    ..Default::default()
                },
            )
            .await;

        assert_eq!(answer.status, LanesStatus::Ok);
        assert_eq!(answer.db_version, 7);
        assert!(!answer.restarted);
        assert_eq!(answer.lanes.len(), 2);
        assert!(answer.next.is_none());
        let first = &answer.lanes[0];
        assert_eq!(first.device_id, "dev-server");
        assert_eq!(
            first.opaque_id,
            w.bundle.opaque_id_b64("book", "b1"),
            "the lane key is the one the hub would use"
        );
        let frame = open_lane(&w, first);
        assert_eq!(
            (frame.t.as_str(), frame.u.as_str(), frame.h),
            ("book", "b1", 5)
        );
        assert_eq!(frame.c, b"changeset of b1");
        // Up to date: the registry does not ride along.
        assert!(answer.registry.is_none());
    }

    #[tokio::test]
    async fn a_requester_behind_gets_the_registry_as_adopted() {
        let w = World::new().await;
        let engine = FakeEngine::new(1, vec![]);
        let lan = w.lan(&engine);
        let (registry, blob) = lan.registry().await.unwrap().unwrap();

        let behind = lan
            .serve(
                &registry,
                &blob,
                &LanesRequest {
                    registry_seq: 2,
                    ..Default::default()
                },
            )
            .await;
        let sent = crate::services::account_sync_client::decode_blob_standard(
            &behind
                .registry
                .expect("the registry is newer than the requester's"),
        )
        .unwrap();
        assert_eq!(sent, blob, "byte for byte as adopted");
        // The requester can adopt it exactly as it would from the hub.
        assert!(DeviceRegistry::adopt(&sent, &w.bundle, ACCOUNT, 2).is_ok());

        let level = lan
            .serve(
                &registry,
                &blob,
                &LanesRequest {
                    registry_seq: 3,
                    ..Default::default()
                },
            )
            .await;
        assert!(level.registry.is_none());
        let ahead = lan
            .serve(
                &registry,
                &blob,
                &LanesRequest {
                    registry_seq: 9,
                    ..Default::default()
                },
            )
            .await;
        assert!(
            ahead.registry.is_none(),
            "an older registry is never pushed back"
        );
    }

    #[tokio::test]
    async fn a_cursor_above_the_clock_starts_over_and_says_so() {
        let w = World::new().await;
        let engine = FakeEngine::new(25, vec![change("b1", 21)]);
        let lan = w.lan(&engine);
        let (registry, blob) = lan.registry().await.unwrap().unwrap();

        // The requester holds 100 for this device, which went back to 20 and made edits.
        let restored = lan
            .serve(
                &registry,
                &blob,
                &LanesRequest {
                    cursor: ChangeCursor::after_version(100),
                    ..Default::default()
                },
            )
            .await;
        assert!(restored.restarted);
        assert_eq!(restored.db_version, 25);
        assert_eq!(restored.lanes.len(), 1);
        assert_eq!(engine.asked()[0].0, ChangeCursor::default());

        // A cursor at or below the clock is taken as it is.
        let normal = lan
            .serve(
                &registry,
                &blob,
                &LanesRequest {
                    cursor: ChangeCursor::after_version(25),
                    ..Default::default()
                },
            )
            .await;
        assert!(!normal.restarted);
        assert_eq!(engine.asked()[1].0, ChangeCursor::after_version(25));
    }

    #[tokio::test]
    async fn what_a_requester_may_ask_for_is_capped() {
        let w = World::new().await;
        let engine = FakeEngine::new(1, vec![]);
        let lan = w.lan(&engine);
        let (registry, blob) = lan.registry().await.unwrap().unwrap();

        let ask = |max_lanes, max_bytes| LanesRequest {
            max_lanes,
            max_bytes,
            ..Default::default()
        };
        lan.serve(&registry, &blob, &ask(u32::MAX, u32::MAX)).await;
        lan.serve(&registry, &blob, &ask(0, 0)).await;
        lan.serve(&registry, &blob, &ask(10, 1000)).await;

        let asked = engine.asked();
        assert_eq!(
            (asked[0].1, asked[0].2),
            (MAX_REQUEST_LANES, MAX_REQUEST_BYTES)
        );
        assert_eq!(
            (asked[1].1, asked[1].2),
            (MAX_REQUEST_LANES, MAX_REQUEST_BYTES)
        );
        assert_eq!((asked[2].1, asked[2].2), (10, 1000));
    }

    #[tokio::test]
    async fn a_cursor_that_is_not_one_never_reaches_the_engine() {
        let w = World::new().await;
        let engine = FakeEngine::new(1, vec![change("b1", 1)]);
        let lan = w.lan(&engine);
        let (registry, blob) = lan.registry().await.unwrap().unwrap();

        let bad = [
            ChangeCursor {
                version: -1,
                last: None,
            },
            ChangeCursor {
                version: 1,
                last: Some(("t".repeat(MAX_CURSOR_TABLE_BYTES + 1), vec![0])),
            },
            ChangeCursor {
                version: 1,
                last: Some(("books".to_string(), vec![0; MAX_CURSOR_KEY_BYTES + 1])),
            },
        ];
        for cursor in bad {
            let answer = lan
                .serve(
                    &registry,
                    &blob,
                    &LanesRequest {
                        cursor,
                        ..Default::default()
                    },
                )
                .await;
            assert_eq!(answer.status, LanesStatus::BadRequest);
            assert!(answer.lanes.is_empty());
        }
        assert!(engine.asked().is_empty());

        // The longest legitimate ones go through.
        let edge = ChangeCursor {
            version: 1,
            last: Some((
                "t".repeat(MAX_CURSOR_TABLE_BYTES),
                vec![0; MAX_CURSOR_KEY_BYTES],
            )),
        };
        let ok = lan
            .serve(
                &registry,
                &blob,
                &LanesRequest {
                    cursor: edge,
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(ok.status, LanesStatus::Ok);
    }

    #[tokio::test]
    async fn the_next_position_is_handed_back_as_the_engine_gave_it() {
        let w = World::new().await;
        let mut engine = FakeEngine::new(9, vec![change("b1", 4)]);
        let position = ChangeCursor {
            version: 4,
            last: Some(("books".to_string(), vec![1, 2, 3])),
        };
        engine.next = Some(position.clone());
        let lan = w.lan(&engine);
        let (registry, blob) = lan.registry().await.unwrap().unwrap();

        let answer = lan.serve(&registry, &blob, &LanesRequest::default()).await;
        assert_eq!(answer.next, Some(position));
        assert_eq!(answer.db_version, 9);
    }

    // -- the envelope -------------------------------------------------------

    async fn ask(
        w: &World,
        engine: &FakeEngine,
        from: &NodeIdentity,
        request: &LanesRequest,
    ) -> LanOutcome {
        let envelope = w.request(from, LANES_REQUEST, lanes_payload(request));
        handle(
            &w.lan(engine),
            &w.server_crypto(),
            &RateLimiter::new(10, RATE_WINDOW),
            Instant::now(),
            LanInput::Envelope(&envelope),
        )
        .await
    }

    #[tokio::test]
    async fn a_device_of_the_account_gets_a_sealed_answer_only_it_can_open() {
        let w = World::new().await;
        let engine = FakeEngine::new(3, vec![change("b1", 2)]);

        let LanOutcome::Answer(envelope) =
            ask(&w, &engine, &w.requester, &LanesRequest::default()).await
        else {
            panic!("a device of the account must be answered");
        };
        let answer = w.open_answer(&envelope);
        assert_eq!(answer.status, LanesStatus::Ok);
        assert_eq!(answer.lanes.len(), 1);

        // Sealed to the requester: nobody else opens it.
        let stranger = CryptoService::new(clone_identity(&w.stranger), InMemoryNonceStore::new());
        assert!(stranger.open(&envelope, &[peer_info(&w.server)]).is_err());
    }

    #[tokio::test]
    async fn a_stranger_is_answered_like_any_unknown_sender() {
        let w = World::new().await;
        let engine = FakeEngine::new(3, vec![change("b1", 2)]);
        let out = ask(&w, &engine, &w.stranger, &LanesRequest::default()).await;
        assert!(matches!(
            out,
            LanOutcome::Refused(CryptoError::UnknownSender)
        ));
        assert!(engine.asked().is_empty());
    }

    #[tokio::test]
    async fn a_removed_device_is_a_stranger() {
        let mut w = World::new().await;
        // The registry moves on without the requester.
        w.state = state_with(&w.bundle, vec![entry("dev-server", &w.server, "Server")], 4).await;
        let engine = FakeEngine::new(3, vec![change("b1", 2)]);
        let out = ask(&w, &engine, &w.requester, &LanesRequest::default()).await;
        assert!(matches!(
            out,
            LanOutcome::Refused(CryptoError::UnknownSender)
        ));
        assert!(engine.asked().is_empty());
    }

    #[tokio::test]
    async fn a_device_of_the_account_gets_no_other_message_type() {
        let w = World::new().await;
        let engine = FakeEngine::new(3, vec![change("b1", 2)]);
        let envelope = w.request(&w.requester, "book_sync_request", serde_json::json!({}));
        let out = handle(
            &w.lan(&engine),
            &w.server_crypto(),
            &RateLimiter::new(10, RATE_WINDOW),
            Instant::now(),
            LanInput::Envelope(&envelope),
        )
        .await;
        assert!(matches!(
            out,
            LanOutcome::Refused(CryptoError::UnknownSender)
        ));
        assert!(engine.asked().is_empty());
    }

    #[tokio::test]
    async fn the_same_envelope_is_never_answered_twice() {
        let w = World::new().await;
        let engine = FakeEngine::new(3, vec![]);
        let crypto = w.server_crypto();
        let limiter = RateLimiter::new(10, RATE_WINDOW);
        let envelope = w.request(
            &w.requester,
            LANES_REQUEST,
            lanes_payload(&LanesRequest::default()),
        );

        let first = handle(
            &w.lan(&engine),
            &crypto,
            &limiter,
            Instant::now(),
            LanInput::Envelope(&envelope),
        )
        .await;
        assert!(matches!(first, LanOutcome::Answer(_)));
        let replay = handle(
            &w.lan(&engine),
            &crypto,
            &limiter,
            Instant::now(),
            LanInput::Envelope(&envelope),
        )
        .await;
        assert!(matches!(
            replay,
            LanOutcome::Refused(CryptoError::ReplayDetected)
        ));
    }

    #[tokio::test]
    async fn a_request_that_cannot_be_read_is_answered_not_dropped() {
        let w = World::new().await;
        let engine = FakeEngine::new(3, vec![change("b1", 2)]);
        let envelope = w.request(
            &w.requester,
            LANES_REQUEST,
            serde_json::json!({ "cursor": "not a cursor" }),
        );
        let LanOutcome::Answer(sealed) = handle(
            &w.lan(&engine),
            &w.server_crypto(),
            &RateLimiter::new(10, RATE_WINDOW),
            Instant::now(),
            LanInput::Envelope(&envelope),
        )
        .await
        else {
            panic!("an authenticated sender is told what is wrong");
        };
        assert_eq!(w.open_answer(&sealed).status, LanesStatus::BadRequest);
        assert!(engine.asked().is_empty());
    }

    #[tokio::test]
    async fn a_device_that_asks_too_often_is_told_to_wait() {
        let w = World::new().await;
        let engine = FakeEngine::new(3, vec![change("b1", 2)]);
        let crypto = w.server_crypto();
        let limiter = RateLimiter::new(1, RATE_WINDOW);
        let now = Instant::now();

        let mut statuses = Vec::new();
        for _ in 0..2 {
            let envelope = w.request(
                &w.requester,
                LANES_REQUEST,
                lanes_payload(&LanesRequest::default()),
            );
            let LanOutcome::Answer(sealed) = handle(
                &w.lan(&engine),
                &crypto,
                &limiter,
                now,
                LanInput::Envelope(&envelope),
            )
            .await
            else {
                panic!("an authorized device is always answered");
            };
            statuses.push(w.open_answer(&sealed).status);
        }
        assert_eq!(statuses, [LanesStatus::Ok, LanesStatus::RateLimited]);
        assert_eq!(engine.asked().len(), 1, "the refused request cost nothing");
    }

    #[tokio::test]
    async fn a_paired_library_is_served_only_if_the_registry_lists_it() {
        let w = World::new().await;
        let engine = FakeEngine::new(3, vec![change("b1", 2)]);
        let crypto = w.server_crypto();
        let limiter = RateLimiter::new(10, RATE_WINDOW);
        let message = |_: ()| ClearMessage {
            message_type: LANES_REQUEST.to_string(),
            payload: lanes_payload(&LanesRequest::default()),
            timestamp: chrono::Utc::now().timestamp(),
            message_id: "m".to_string(),
            correlation_id: None,
            reply_to_mailbox: None,
            reply_to_write_token: None,
        };

        // A paired library that is also a device of the account.
        let paired_device = peer_info(&w.requester);
        let served = handle(
            &w.lan(&engine),
            &crypto,
            &limiter,
            Instant::now(),
            LanInput::Opened {
                sender: &paired_device,
                message: &message(()),
            },
        )
        .await;
        assert!(matches!(served, LanOutcome::Answer(_)));

        // A paired library that is not: the `peers` row is not enough.
        let paired_stranger = peer_info(&w.stranger);
        let refused = handle(
            &w.lan(&engine),
            &crypto,
            &limiter,
            Instant::now(),
            LanInput::Opened {
                sender: &paired_stranger,
                message: &message(()),
            },
        )
        .await;
        assert!(matches!(
            refused,
            LanOutcome::Refused(CryptoError::UnknownSender)
        ));
        assert_eq!(engine.asked().len(), 1);
    }

    /// A page at the cap must stay near the 4 MB the ADR promises on the wire, with the
    /// envelope as it is serialized today.
    #[tokio::test]
    async fn a_page_at_the_cap_stays_small_on_the_wire() {
        use rand::RngCore;
        let w = World::new().await;
        const LANE_BYTES: usize = 50 * 1024;
        // One lane more than the cap: the lane that crosses it stays in the page.
        let lanes = MAX_REQUEST_BYTES / LANE_BYTES + 1;
        let changes = (0..lanes)
            .map(|i| {
                let mut changeset = vec![0u8; LANE_BYTES];
                rand::rngs::OsRng.fill_bytes(&mut changeset);
                OutboundChange {
                    entity: EntityRef {
                        entity_type: "book".to_string(),
                        entity_uuid: format!("b{i}"),
                    },
                    deleted: false,
                    changeset,
                    hlc: 1,
                }
            })
            .collect();
        let engine = FakeEngine::new(3, changes);

        let LanOutcome::Answer(envelope) =
            ask(&w, &engine, &w.requester, &LanesRequest::default()).await
        else {
            panic!("an authorized device is answered");
        };

        let on_the_wire = serde_json::to_vec(&*envelope).unwrap().len();
        assert!(
            on_the_wire < 5_000_000,
            "a page at the cap weighs {on_the_wire} bytes on the wire"
        );
    }

    // -- the covers ---------------------------------------------------------

    /// A device with a few covers, recording what it was asked.
    struct FakeCovers {
        authored: Vec<(String, i64)>,
        batch: Vec<OutboundCover>,
        deferred: Vec<String>,
        reads: AtomicUsize,
        max_bytes: Mutex<Vec<usize>>,
    }

    impl FakeCovers {
        fn new(authored: Vec<(String, i64)>) -> Self {
            Self {
                authored,
                batch: Vec::new(),
                deferred: Vec::new(),
                reads: AtomicUsize::new(0),
                max_bytes: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl LanCovers for FakeCovers {
        async fn authored(&self) -> Result<Vec<(String, i64)>, SyncError> {
            Ok(self.authored.clone())
        }
        async fn read(&self, _: &[String], max_bytes: usize) -> Result<CoverBatch, SyncError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.max_bytes.lock().unwrap().push(max_bytes);
            Ok(CoverBatch {
                covers: self.batch.clone(),
                deferred: self.deferred.clone(),
            })
        }
    }

    fn part(part: LanesPart) -> LanesRequest {
        LanesRequest {
            part,
            ..Default::default()
        }
    }

    #[test]
    fn a_request_names_its_part_and_rows_are_the_default() {
        let read = |v: serde_json::Value| serde_json::from_value::<LanesRequest>(v).unwrap().part;
        assert_eq!(
            read(serde_json::json!({ "registry_seq": 1 })),
            LanesPart::Rows
        );
        assert_eq!(
            read(serde_json::json!({ "part": "cover_list" })),
            LanesPart::CoverList
        );
        assert_eq!(
            read(serde_json::json!({ "part": { "covers": { "book_uuids": ["a", "b"] } } })),
            LanesPart::Covers {
                book_uuids: vec!["a".to_string(), "b".to_string()]
            }
        );
        // And back: what a requester writes is what this side reads.
        let wanted = LanesPart::Covers {
            book_uuids: vec!["a".to_string()],
        };
        let wire = serde_json::to_value(part(wanted.clone())).unwrap();
        assert_eq!(read(wire), wanted);
    }

    #[tokio::test]
    async fn the_cover_list_is_what_the_device_authored_and_touches_no_row() {
        let w = World::new().await;
        let engine = FakeEngine::new(7, vec![change("b1", 5)]);
        let covers = FakeCovers::new(vec![("b1".to_string(), 100), ("b2".to_string(), 200)]);
        let lan = w.lan_with(&engine, &covers);
        let (registry, blob) = lan.registry().await.unwrap().unwrap();

        let answer = lan
            .serve(
                &registry,
                &blob,
                &LanesRequest {
                    registry_seq: 1,
                    ..part(LanesPart::CoverList)
                },
            )
            .await;

        assert_eq!(answer.status, LanesStatus::Ok);
        assert_eq!(
            answer.cover_list,
            vec![
                CoverEntry {
                    book_uuid: "b1".to_string(),
                    h: 100
                },
                CoverEntry {
                    book_uuid: "b2".to_string(),
                    h: 200
                },
            ]
        );
        assert!(!answer.cover_list_truncated);
        assert!(answer.lanes.is_empty());
        assert!(engine.asked().is_empty(), "no row page was built");
        assert!(
            answer.registry.is_some(),
            "an older registry rides any answer"
        );
    }

    #[tokio::test]
    async fn a_list_cut_at_the_cap_says_so() {
        let w = World::new().await;
        let engine = FakeEngine::new(1, vec![]);
        let all = (0..=MAX_COVER_LIST)
            .map(|i| (format!("b{i:06}"), i as i64))
            .collect();
        let covers = FakeCovers::new(all);
        let lan = w.lan_with(&engine, &covers);
        let (registry, blob) = lan.registry().await.unwrap().unwrap();

        let cut = lan
            .serve(&registry, &blob, &part(LanesPart::CoverList))
            .await;
        assert_eq!(cut.cover_list.len(), MAX_COVER_LIST);
        assert!(cut.cover_list_truncated);

        let whole = FakeCovers::new(vec![("b1".to_string(), 1)]);
        let lan = w.lan_with(&engine, &whole);
        let answer = lan
            .serve(&registry, &blob, &part(LanesPart::CoverList))
            .await;
        assert!(!answer.cover_list_truncated);
    }

    #[tokio::test]
    async fn a_cover_lane_is_sealed_like_the_hubs_and_the_account_opens_it() {
        let w = World::new().await;
        let engine = FakeEngine::new(1, vec![]);
        let mut covers = FakeCovers::new(vec![]);
        covers.batch = vec![OutboundCover {
            book_uuid: "b1".to_string(),
            bytes: b"JPEG".to_vec(),
            hlc: 1234,
        }];
        covers.deferred = vec!["b9".to_string()];
        let lan = w.lan_with(&engine, &covers);
        let (registry, blob) = lan.registry().await.unwrap().unwrap();

        let answer = lan
            .serve(
                &registry,
                &blob,
                &part(LanesPart::Covers {
                    book_uuids: vec!["b1".to_string(), "b9".to_string()],
                }),
            )
            .await;

        assert_eq!(answer.status, LanesStatus::Ok);
        assert_eq!(answer.lanes.len(), 1);
        let lane = &answer.lanes[0];
        assert_eq!(lane.device_id, "dev-server");
        assert_eq!(lane.opaque_id, w.bundle.opaque_id_b64("cover", "b1"));
        let frame = open_lane(&w, lane);
        assert_eq!(
            (frame.t.as_str(), frame.u.as_str(), frame.h, frame.d),
            ("cover", "b1", 1234, false)
        );
        assert_eq!(frame.c, b"JPEG");
        assert_eq!(answer.deferred_covers, vec!["b9".to_string()]);
        assert_eq!(
            covers.max_bytes.lock().unwrap().as_slice(),
            [MAX_REQUEST_BYTES]
        );
        assert!(engine.asked().is_empty());
    }

    #[tokio::test]
    async fn asking_for_more_covers_than_a_page_holds_reads_nothing() {
        let w = World::new().await;
        let engine = FakeEngine::new(1, vec![]);
        let covers = FakeCovers::new(vec![]);
        let lan = w.lan_with(&engine, &covers);
        let (registry, blob) = lan.registry().await.unwrap().unwrap();

        let ask = |n: usize| {
            part(LanesPart::Covers {
                book_uuids: (0..n).map(|i| format!("b{i}")).collect(),
            })
        };
        let too_many = lan
            .serve(&registry, &blob, &ask(MAX_COVERS_PER_REQUEST + 1))
            .await;
        assert_eq!(too_many.status, LanesStatus::BadRequest);
        assert_eq!(covers.reads.load(Ordering::SeqCst), 0);

        let enough = lan
            .serve(&registry, &blob, &ask(MAX_COVERS_PER_REQUEST))
            .await;
        assert_eq!(enough.status, LanesStatus::Ok);
        assert_eq!(covers.reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_device_without_covers_serves_an_empty_list() {
        let w = World::new().await;
        let engine = FakeEngine::new(1, vec![]);
        let lan = w.lan(&engine);
        let (registry, blob) = lan.registry().await.unwrap().unwrap();

        let list = lan
            .serve(&registry, &blob, &part(LanesPart::CoverList))
            .await;
        assert_eq!(list.status, LanesStatus::Ok);
        assert!(list.cover_list.is_empty());
        let bytes = lan
            .serve(
                &registry,
                &blob,
                &part(LanesPart::Covers {
                    book_uuids: vec!["b1".to_string()],
                }),
            )
            .await;
        assert_eq!(bytes.status, LanesStatus::Ok);
        assert!(bytes.lanes.is_empty());
    }
}
