//! The requesting side of the account exchange over the local network (ADR-075, D1 to D3).
//!
//! This device asks another device of its account for the lanes that device authored, and
//! applies them through the pipeline the hub road uses: H3 against the registry, the H5
//! floor of each lane, the retry queue, covers through the cover sink. A lane received by
//! both roads, in either order, gives the result of receiving it once.
//!
//! What the requester owns, and the serving side cannot do for it:
//! - the replay after a build replicates a new table, before it reads its cursor;
//! - the cursor of each peer, written only once the whole walk is applied (the position
//!   inside a version lives in memory for the time of one exchange);
//! - trusting nothing the peer says beyond what it can prove: a lane sealed under another
//!   device's id is dropped (every device holds the account key and could seal under
//!   anyone's id), and a registry the peer sends goes through `DeviceRegistry::adopt`;
//! - waiting when the peer is busy or the request was limited, then asking again.
//!
//! The network itself is behind [`Deliver`]: this module seals the request, opens the
//! answer and checks its type, and leaves the carrying (an HTTP POST to the peer's
//! address) to the caller.

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;

use crate::crypto::account_keys::AccountKeyBundle;
use crate::crypto::device_registry::DeviceRegistry;
use crate::crypto::envelope::{ClearMessage, EncryptedEnvelope};
use crate::services::account_lan_service::{
    LANES_REQUEST, LANES_RESPONSE, LanCovers, LanesPart, LanesRequest, LanesResponse, LanesStatus,
    MAX_COVERS_PER_REQUEST, PULL_REQUEST, PULL_RESPONSE, PullRequest, PullResponse, PullStatus,
    WireLane, cursor_is_sane, peer_info_of,
};
use crate::services::account_sync_client::{LanePull, decode_blob_standard};
use crate::services::account_sync_engine::{
    COVER_ENTITY_TYPE, ChangeCursor, CoverSink, MergeEngine, PeerCursor, PullProgress, SyncContext,
    SyncError, SyncStateStore, SyncStats, apply_pulled_lanes, cover_beats, local_registry_copy,
    replay_if_replicated_set_changed, retry_pending_lanes,
};
use crate::services::crypto_service::{CryptoService, NonceStore, PeerInfo};

/// Pages of rows one exchange reads before it gives up on a peer that never ends them.
/// Far above a real library (a page is up to 500 entities).
pub const MAX_ROW_PAGES: usize = 10_000;
/// Times one batch of covers is asked again for the ones the page had no room for.
pub const MAX_COVER_ROUNDS: usize = 8;

// ---------------------------------------------------------------------------
// The wire
// ---------------------------------------------------------------------------

/// What the carrying of a sealed request brought back.
pub enum Delivered {
    /// The peer's sealed answer.
    Envelope(EncryptedEnvelope),
    /// The peer cannot answer for now (HTTP 503): a rate limit, its session being closed,
    /// or, for a request to pull, an exchange of its own. Ask again after a delay.
    Busy,
}

/// Carries a sealed request to one peer and brings back what it answered. The HTTP road
/// implements it; the tests carry the envelope to the serving side in the same process.
/// Any other outcome (a refusal, a network failure) is an error.
#[async_trait]
pub trait Deliver: Send + Sync {
    async fn deliver(&self, envelope: &EncryptedEnvelope) -> Result<Delivered, SyncError>;
}

/// What [`LanTransport::ask`] returns.
pub enum LanReply {
    Answer(Box<LanesResponse>),
    Busy,
}

/// One request to one peer, sealed and opened. Bound to the peer it talks to.
#[async_trait]
pub trait LanTransport: Send + Sync {
    async fn ask(&self, request: &LanesRequest) -> Result<LanReply, SyncError>;
}

/// [`LanTransport`] over the E2EE envelope (ADR-003): the request is sealed to the peer's
/// X25519 key taken from the registry, and the answer must open under that peer's keys
/// and be a [`LANES_RESPONSE`].
pub struct SealedTransport<'a, N: NonceStore> {
    crypto: &'a CryptoService<N>,
    peer: PeerInfo,
    deliver: &'a dyn Deliver,
}

impl<'a, N: NonceStore> SealedTransport<'a, N> {
    pub fn new(crypto: &'a CryptoService<N>, peer: PeerInfo, deliver: &'a dyn Deliver) -> Self {
        Self {
            crypto,
            peer,
            deliver,
        }
    }
}

#[async_trait]
impl<N: NonceStore> LanTransport for SealedTransport<'_, N> {
    async fn ask(&self, request: &LanesRequest) -> Result<LanReply, SyncError> {
        let payload = serde_json::to_value(request)
            .map_err(|e| SyncError::Encoding(format!("lanes request: {e}")))?;
        let message = ClearMessage {
            message_type: LANES_REQUEST.to_string(),
            payload,
            timestamp: chrono::Utc::now().timestamp(),
            message_id: uuid::Uuid::new_v4().to_string(),
            correlation_id: None,
            reply_to_mailbox: None,
            reply_to_write_token: None,
        };
        let request_id = message.message_id.clone();
        let envelope = self
            .crypto
            .seal(&self.peer.x25519_public, &message)
            .map_err(|e| SyncError::Crypto(e.to_string()))?;
        match self.deliver.deliver(&envelope).await? {
            Delivered::Busy => Ok(LanReply::Busy),
            Delivered::Envelope(answer) => {
                // Only the peer the request was sealed to can have sealed this.
                let (opened, _) = self
                    .crypto
                    .open(&answer, std::slice::from_ref(&self.peer))
                    .map_err(|e| SyncError::Crypto(format!("the peer's answer: {e}")))?;
                if opened.message_type != LANES_RESPONSE {
                    return Err(SyncError::Transport(format!(
                        "the peer answered with a {} message",
                        opened.message_type
                    )));
                }
                check_answer_to(&opened, &request_id)?;
                let response = serde_json::from_value(opened.payload)
                    .map_err(|e| SyncError::Encoding(format!("lanes response: {e}")))?;
                Ok(LanReply::Answer(Box::new(response)))
            }
        }
    }
}

/// The answer is to the request just sent, not to an earlier one kept back and given now:
/// sealed by the right device and not yet seen, it would open all the same.
fn check_answer_to(answer: &ClearMessage, request_id: &str) -> Result<(), SyncError> {
    if answer.correlation_id.as_deref() == Some(request_id) {
        return Ok(());
    }
    Err(SyncError::Transport(
        "the peer's answer is not to this request".to_string(),
    ))
}

/// What the peer answered when this device asked it to pull (the second half of a tap).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerPull {
    /// The peer pulled from this device and its exchange completed: both are up to date.
    Done,
    /// The peer holds its session for an exchange of its own: it pulls when its person asks.
    Busy,
    /// This device asked too often.
    RateLimited,
    /// The peer could not pull now, for this reason.
    Unavailable(String),
}

/// Ask the peer to pull from this device, and wait for it to say it has (ADR-075, D5).
///
/// The message only says whether the exchange is `automatic`, and the pull it sets off
/// asks nobody to pull in turn. The answer is read only under the peer's keys, so `Done` is the peer's own word. The
/// session lock must NOT be held while this waits: the answer comes after the peer's own
/// pull, and a device that holds its lock turns away a request to pull.
pub async fn ask_to_pull<N: NonceStore>(
    crypto: &CryptoService<N>,
    peer: &PeerInfo,
    deliver: &dyn Deliver,
    automatic: bool,
) -> Result<PeerPull, SyncError> {
    let payload = serde_json::to_value(PullRequest { automatic })
        .map_err(|e| SyncError::Encoding(format!("pull request: {e}")))?;
    let message = ClearMessage {
        message_type: PULL_REQUEST.to_string(),
        payload,
        timestamp: chrono::Utc::now().timestamp(),
        message_id: uuid::Uuid::new_v4().to_string(),
        correlation_id: None,
        reply_to_mailbox: None,
        reply_to_write_token: None,
    };
    let request_id = message.message_id.clone();
    let envelope = crypto
        .seal(&peer.x25519_public, &message)
        .map_err(|e| SyncError::Crypto(e.to_string()))?;
    let answer = match deliver.deliver(&envelope).await? {
        Delivered::Busy => return Ok(PeerPull::Busy),
        Delivered::Envelope(answer) => answer,
    };
    let (opened, _) = crypto
        .open(&answer, std::slice::from_ref(peer))
        .map_err(|e| SyncError::Crypto(format!("the peer's answer: {e}")))?;
    if opened.message_type != PULL_RESPONSE {
        return Err(SyncError::Transport(format!(
            "the peer answered with a {} message",
            opened.message_type
        )));
    }
    check_answer_to(&opened, &request_id)?;
    let response: PullResponse = serde_json::from_value(opened.payload)
        .map_err(|e| SyncError::Encoding(format!("pull response: {e}")))?;
    Ok(match response.status {
        PullStatus::Done => PeerPull::Done,
        PullStatus::RateLimited => PeerPull::RateLimited,
        PullStatus::Unavailable => {
            PeerPull::Unavailable(response.reason.unwrap_or_else(|| "unavailable".to_string()))
        }
    })
}

// ---------------------------------------------------------------------------
// The exchange
// ---------------------------------------------------------------------------

/// How long to wait before asking a peer again when it was busy or limited the requester.
/// The delay grows with each try and is jittered, so that two devices that asked each
/// other at the same moment do not come back at the same moment.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Tries in all, the first included.
    pub attempts: u32,
    pub base: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: 6,
            base: Duration::from_millis(400),
        }
    }
}

impl RetryPolicy {
    fn delay(&self, attempt: u32) -> Duration {
        let base = self.base.as_millis() as u64;
        if base == 0 {
            return Duration::ZERO;
        }
        Duration::from_millis(base * (u64::from(attempt) + 1) + rand::random::<u64>() % base)
    }
}

/// What one exchange with one peer did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LanExchangeStats {
    /// Pages of rows read.
    pub pages: usize,
    /// Lanes of the retry queue that merged this time (they come from earlier cycles).
    pub retried_applied: usize,
    pub rows_applied: usize,
    pub covers_applied: usize,
    /// Lanes the engine refused: queued for retry, not lost.
    pub failed: usize,
    /// Lanes dropped because they were sealed under another device's id than the peer's.
    pub foreign_lanes: usize,
    /// The peer's registry was newer and was adopted.
    pub registry_adopted: bool,
    /// The peer's clock was below the cursor kept for it (a restore): it was read again
    /// from the start.
    pub restarted: bool,
    /// Covers asked for after comparing the peer's list with this device's floors.
    pub covers_asked: usize,
}

/// This device, ready to ask.
pub struct LanExchange<'a> {
    pub engine: &'a dyn MergeEngine,
    pub state: &'a dyn SyncStateStore,
    pub bundle: &'a AccountKeyBundle,
    pub account_id: &'a str,
    pub device_id: &'a str,
    pub cover_sink: &'a dyn CoverSink,
    /// The covers this device authored: one of them is not replaced by an older one.
    pub own_covers: &'a dyn LanCovers,
    pub retry: RetryPolicy,
}

impl LanExchange<'_> {
    /// Read the rows then the covers `peer_device_id` authored, and apply them.
    pub async fn exchange(
        &self,
        transport: &dyn LanTransport,
        peer_device_id: &str,
    ) -> Result<LanExchangeStats, SyncError> {
        let mut out = LanExchangeStats::default();
        self.exchange_into(transport, peer_device_id, &mut out)
            .await?;
        Ok(out)
    }

    /// [`Self::exchange`] counting into `out` as it goes: after an error, `out` still says
    /// what was written before it.
    pub async fn exchange_into(
        &self,
        transport: &dyn LanTransport,
        peer_device_id: &str,
        out: &mut LanExchangeStats,
    ) -> Result<(), SyncError> {
        // D2: before the cursor is read. A device that syncs first by the local network
        // after an update would otherwise never replay.
        replay_if_replicated_set_changed(self.engine, self.state, self.account_id).await?;

        // An absent registry means "accept every lane" in the pipeline: not here. Nobody
        // is authorized until this device holds the signed registry.
        let (mut registry, _) = local_registry_copy(self.state, self.account_id, self.bundle)
            .await?
            .ok_or_else(|| {
                SyncError::Registry("no device registry: nobody is authorized".into())
            })?;
        // The peer answers under its latest id whichever of its entries was asked: read
        // under that one, or every lane it serves would be dropped as foreign.
        let peer_device_id = registry
            .current_id_of(peer_device_id)
            .unwrap_or(peer_device_id)
            .to_string();
        let peer_device_id = peer_device_id.as_str();
        check_parties(&registry, self.device_id, peer_device_id)?;
        let mut ctx = SyncContext {
            account_id: self.account_id.to_string(),
            device_id: self.device_id.to_string(),
            authorized_devices: Some(registry.clone()),
        };
        // The queue of lanes an earlier cycle could not merge is retried here too: a
        // device that only uses the local network would otherwise never retry them.
        let mut retry_stats = SyncStats::default();
        let mut progress = PullProgress {
            queued: retry_pending_lanes(self.engine, self.state, self.account_id, &mut retry_stats)
                .await?,
            skipped_unknown: 0,
        };
        out.retried_applied = retry_stats.applied;
        let mut row_stats = SyncStats::default();

        // ---- rows ------------------------------------------------------------
        let stored = self
            .state
            .peer_cursor(self.account_id, peer_device_id)
            .await?;
        // A copy that stopped half-way starts again at the position kept after its last
        // page applied; otherwise, after the last version received in full.
        let mut cursor = match self
            .state
            .peer_resume(self.account_id, peer_device_id)
            .await?
        {
            Some(resume) => resume,
            None => ChangeCursor::after_version(stored.row_version),
        };
        let complete_version = loop {
            out.pages += 1;
            if out.pages > MAX_ROW_PAGES {
                return Err(SyncError::Transport(
                    "the peer never ended its pages".to_string(),
                ));
            }
            let response = self
                .ask(
                    transport,
                    &LanesRequest {
                        registry_seq: registry.registry_seq,
                        part: LanesPart::Rows,
                        cursor: cursor.clone(),
                        ..Default::default()
                    },
                )
                .await?;
            out.restarted |= response.restarted;
            self.adopt_registry(&response, &mut registry, &mut ctx, peer_device_id, out)
                .await?;
            let applied = self
                .apply(
                    &ctx,
                    peer_device_id,
                    response.lanes,
                    &mut row_stats,
                    &mut progress,
                    out,
                )
                .await;
            out.rows_applied = row_stats.applied;
            out.failed = row_stats.failed;
            applied?;
            // A page with a dropped lane is not received: the position stays before it.
            self.refuse_dropped_lanes(out)?;
            match response.next {
                Some(next) => {
                    // A peer that hands back the position it was given would have this
                    // loop read the same page for ever.
                    if next == cursor {
                        return Err(SyncError::Transport(
                            "the peer did not move its cursor".to_string(),
                        ));
                    }
                    // The position is kept and sent back: one the peer would refuse
                    // would fail every exchange after this one.
                    if !cursor_is_sane(&next) {
                        return Err(SyncError::Transport(
                            "the peer sent a cursor out of bounds".to_string(),
                        ));
                    }
                    cursor = next;
                    // Once the page is applied: a copy that stops from here on is not
                    // read again from its first page.
                    self.state
                        .set_peer_resume(self.account_id, peer_device_id, Some(&cursor))
                        .await?;
                }
                None => break response.db_version,
            }
        };
        // Only now, with the whole walk applied, is the version recorded as received in
        // full (and the position of the walk forgotten, as the cursor is written). Before
        // that an interrupted copy resumes at its last page; the floors drop the lanes of
        // the page that was being applied when it stopped.
        self.state
            .set_peer_cursor(
                self.account_id,
                peer_device_id,
                PeerCursor {
                    row_version: complete_version,
                    cover_hlc: stored.cover_hlc,
                },
            )
            .await?;
        if progress.skipped_unknown > 0 {
            tracing::info!(
                skipped = progress.skipped_unknown,
                "skipped lanes of types this build does not replicate yet"
            );
        }

        // ---- covers ----------------------------------------------------------
        self.covers(
            transport,
            &mut registry,
            &mut ctx,
            peer_device_id,
            &mut progress,
            out,
        )
        .await
    }

    /// The covers the peer authored that this device does not hold in a version at least
    /// as recent: the list first, then the bytes of those, a page at a time.
    async fn covers(
        &self,
        transport: &dyn LanTransport,
        registry: &mut DeviceRegistry,
        ctx: &mut SyncContext,
        peer_device_id: &str,
        progress: &mut PullProgress,
        out: &mut LanExchangeStats,
    ) -> Result<(), SyncError> {
        let list = self
            .ask(
                transport,
                &LanesRequest {
                    registry_seq: registry.registry_seq,
                    part: LanesPart::CoverList,
                    ..Default::default()
                },
            )
            .await?;
        self.adopt_registry(&list, registry, ctx, peer_device_id, out)
            .await?;
        if list.cover_list_truncated {
            tracing::warn!(
                "the peer's list of covers was cut: the covers past it wait for a later exchange"
            );
        }

        // The highest `h` across all the devices of the account wins, on whichever road it
        // came (ADR-075, "Before PR 2", point 3). A cover set on this device counts by its
        // file's time; one received counts by the floor of the device it came from.
        let authored_here: HashMap<String, i64> =
            self.own_covers.authored().await?.into_iter().collect();
        let mut wanted = Vec::new();
        let mut listed = std::collections::HashSet::new();
        for entry in &list.cover_list {
            // A book the peer lists twice is asked for once.
            if !listed.insert(entry.book_uuid.as_str()) {
                continue;
            }
            let lane = self
                .bundle
                .opaque_id_b64(COVER_ENTITY_TYPE, &entry.book_uuid);
            // The best cover this device holds: the one it set itself, by its file's time,
            // or the best lane applied from any device. The peer's wins by the same rule
            // as when a lane is applied (`cover_beats`), the same second included.
            let own = authored_here
                .get(&entry.book_uuid)
                .map(|h| (*h, self.device_id.to_string()));
            let applied = self.state.highest_lane_hlc(self.account_id, &lane).await?;
            let held = own.into_iter().chain(applied).max();
            let asked = match &held {
                Some((h, device)) => cover_beats(entry.h, peer_device_id, *h, device),
                None => entry.h > 0,
            };
            if asked {
                wanted.push(entry.book_uuid.clone());
            }
        }
        out.covers_asked = wanted.len();

        let mut cover_stats = SyncStats::default();
        for batch in wanted.chunks(MAX_COVERS_PER_REQUEST) {
            let mut todo = batch.to_vec();
            for _ in 0..MAX_COVER_ROUNDS {
                let response = self
                    .ask(
                        transport,
                        &LanesRequest {
                            registry_seq: registry.registry_seq,
                            part: LanesPart::Covers {
                                book_uuids: todo.clone(),
                            },
                            ..Default::default()
                        },
                    )
                    .await?;
                if response.lanes.len() > todo.len() {
                    return Err(SyncError::Transport(
                        "the peer sent more covers than were asked for".to_string(),
                    ));
                }
                self.adopt_registry(&response, registry, ctx, peer_device_id, out)
                    .await?;
                let failed_before = out.failed - cover_stats.failed;
                let applied = self
                    .apply(
                        ctx,
                        peer_device_id,
                        response.lanes,
                        &mut cover_stats,
                        progress,
                        out,
                    )
                    .await;
                out.covers_applied = cover_stats.applied;
                out.failed = failed_before + cover_stats.failed;
                applied?;
                // Ask again only for what was asked and the page had no room for.
                todo.retain(|uuid| response.deferred_covers.contains(uuid));
                if todo.is_empty() {
                    break;
                }
            }
            if !todo.is_empty() {
                tracing::warn!(
                    left = todo.len(),
                    "covers the peer deferred past the rounds of this exchange; they wait for the next"
                );
            }
        }
        self.refuse_dropped_lanes(out)
    }

    /// The exchange fails when part of what the peer served was dropped as foreign: the app
    /// must not be told that this device is up to date with it.
    fn refuse_dropped_lanes(&self, out: &LanExchangeStats) -> Result<(), SyncError> {
        if out.foreign_lanes > 0 {
            return Err(SyncError::Transport(format!(
                "the peer served {} lanes sealed under another device's id",
                out.foreign_lanes
            )));
        }
        Ok(())
    }

    /// One request, asked again after a delay while the peer is busy or has limited us.
    async fn ask(
        &self,
        transport: &dyn LanTransport,
        request: &LanesRequest,
    ) -> Result<LanesResponse, SyncError> {
        let attempts = self.retry.attempts.max(1);
        for attempt in 0..attempts {
            match transport.ask(request).await? {
                LanReply::Busy => {}
                LanReply::Answer(response) => match response.status {
                    LanesStatus::Ok => return Ok(*response),
                    LanesStatus::RateLimited => {}
                    LanesStatus::BadRequest => {
                        return Err(SyncError::Transport(
                            "the peer could not read the request".to_string(),
                        ));
                    }
                    LanesStatus::Unavailable => {
                        return Err(SyncError::Transport(
                            "the peer cannot serve its lanes now".to_string(),
                        ));
                    }
                },
            }
            if attempt + 1 < attempts {
                tokio::time::sleep(self.retry.delay(attempt)).await;
            }
        }
        Err(SyncError::PeerBusy)
    }

    /// Adopt the registry the peer sent, when it sent one. It goes through the same
    /// signature, account and anti-rollback checks as the hub's, and is kept as adopted.
    /// If the new registry no longer lists this device or the peer, the exchange stops:
    /// what that peer served is not applied.
    async fn adopt_registry(
        &self,
        response: &LanesResponse,
        registry: &mut DeviceRegistry,
        ctx: &mut SyncContext,
        peer_device_id: &str,
        out: &mut LanExchangeStats,
    ) -> Result<(), SyncError> {
        let Some(blob_b64) = response.registry.as_deref() else {
            return Ok(());
        };
        let blob = decode_blob_standard(blob_b64).map_err(|e| SyncError::Crypto(e.to_string()))?;
        let last_seen = self.state.registry_seq(self.account_id).await?.max(0) as u64;
        let adopted = DeviceRegistry::adopt(&blob, self.bundle, self.account_id, last_seen)
            .map_err(|e| SyncError::Registry(e.to_string()))?;
        self.state
            .store_registry(self.account_id, adopted.registry_seq as i64, &blob)
            .await?;
        *registry = adopted;
        ctx.authorized_devices = Some(registry.clone());
        out.registry_adopted = true;
        check_parties(registry, self.device_id, peer_device_id)
    }

    /// Apply the lanes of one answer, minus the ones the peer had no right to serve.
    async fn apply(
        &self,
        ctx: &SyncContext,
        peer_device_id: &str,
        lanes: Vec<WireLane>,
        stats: &mut SyncStats,
        progress: &mut PullProgress,
        out: &mut LanExchangeStats,
    ) -> Result<(), SyncError> {
        let (own, foreign): (Vec<_>, Vec<_>) = lanes
            .into_iter()
            .partition(|lane| lane.device_id == peer_device_id);
        if !foreign.is_empty() {
            out.foreign_lanes += foreign.len();
            tracing::warn!(
                count = foreign.len(),
                "the peer served lanes sealed under another device's id; dropped"
            );
        }
        let pulled: Vec<LanePull> = own
            .into_iter()
            .map(|lane| LanePull {
                opaque_id: lane.opaque_id,
                device_id: lane.device_id,
                change_seq: 0,
                deleted: lane.deleted,
                size_bucket: 0,
                blob: lane.blob,
            })
            .collect();
        apply_pulled_lanes(
            self.engine,
            self.bundle,
            self.state,
            ctx,
            self.cover_sink,
            &pulled,
            stats,
            progress,
        )
        .await
    }
}

/// This device and the peer must both be listed in the registry in force.
fn check_parties(
    registry: &DeviceRegistry,
    own_device_id: &str,
    peer_device_id: &str,
) -> Result<(), SyncError> {
    if peer_device_id == own_device_id {
        return Err(SyncError::Registry("a device does not ask itself".into()));
    }
    if !registry.is_authorized(own_device_id) {
        return Err(SyncError::Registry(
            "this device is no longer listed in the account's registry".into(),
        ));
    }
    let peer = registry
        .device(peer_device_id)
        .ok_or_else(|| SyncError::Registry("the peer is not a device of the account".into()))?;
    if peer_info_of(peer).is_none() {
        return Err(SyncError::Registry("the peer's key is not valid".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::device_registry::DeviceEntry;
    use crate::crypto::identity::NodeIdentity;
    use crate::services::account_lan_service::{
        CoverBatch, CoverEntry, LanInput, LanOutcome, LanServer, NoCovers, NoPullBack, RATE_WINDOW,
        RateLimiter, WireLane, handle,
    };
    use crate::services::account_sync_client::encode_blob_standard;
    use crate::services::account_sync_engine::{
        ApplyOutcome, ChangePage, DbSyncStateStore, EntityRef, InboundChange, MergeEngineError,
        OutboundChange, OutboundCover, seal_lane,
    };
    use crate::services::crypto_service::InMemoryNonceStore;
    use sea_orm::{ConnectOptions, ConnectionTrait, Database, Statement};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    const ACCOUNT: &str = "acct-1";
    const SERVER: &str = "dev-server";
    const REQUESTER: &str = "dev-requester";

    // -- doubles ------------------------------------------------------------

    /// The serving device's engine: a list of authored entities, paged `page` at a time
    /// in the order the real engine uses (version, then key).
    struct PagingEngine {
        version: i64,
        entities: Vec<OutboundChange>,
        page: usize,
        asked: Mutex<Vec<ChangeCursor>>,
    }

    impl PagingEngine {
        fn new(version: i64, entities: Vec<OutboundChange>, page: usize) -> Self {
            Self {
                version,
                entities,
                page,
                asked: Mutex::new(Vec::new()),
            }
        }
        fn asked(&self) -> Vec<ChangeCursor> {
            self.asked.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl MergeEngine for PagingEngine {
        async fn local_version(&self) -> Result<i64, MergeEngineError> {
            Ok(self.version)
        }
        async fn changes_since(&self, _: i64) -> Result<Vec<OutboundChange>, MergeEngineError> {
            Ok(self.entities.clone())
        }
        async fn changes_page(
            &self,
            after: &ChangeCursor,
            _: usize,
            _: usize,
        ) -> Result<ChangePage, MergeEngineError> {
            self.asked.lock().unwrap().push(after.clone());
            let mut remaining: Vec<OutboundChange> = self
                .entities
                .iter()
                .filter(|c| match &after.last {
                    None => c.hlc > after.version,
                    Some((_, key)) => {
                        c.hlc > after.version
                            || (c.hlc == after.version
                                && c.entity.entity_uuid.as_bytes() > key.as_slice())
                    }
                })
                .cloned()
                .collect();
            remaining.sort_by(|a, b| {
                (a.hlc, &a.entity.entity_uuid).cmp(&(b.hlc, &b.entity.entity_uuid))
            });
            let more = remaining.len() > self.page;
            remaining.truncate(self.page);
            let next = more.then(|| {
                let last = remaining.last().unwrap();
                ChangeCursor {
                    version: last.hlc,
                    last: Some((
                        "book".to_string(),
                        last.entity.entity_uuid.as_bytes().to_vec(),
                    )),
                }
            });
            Ok(ChangePage {
                changes: remaining,
                next,
                version: self.version,
            })
        }
        async fn apply(&self, _: &InboundChange) -> Result<ApplyOutcome, MergeEngineError> {
            unreachable!("the serving side never writes")
        }
    }

    /// The requesting device's engine: it records what it was given.
    #[derive(Default)]
    struct RecordingEngine {
        applied: Mutex<Vec<(String, Vec<u8>)>>,
        fingerprint: Option<i64>,
    }

    impl RecordingEngine {
        fn applied_uuids(&self) -> Vec<String> {
            self.applied
                .lock()
                .unwrap()
                .iter()
                .map(|(u, _)| u.clone())
                .collect()
        }
    }

    #[async_trait]
    impl MergeEngine for RecordingEngine {
        async fn local_version(&self) -> Result<i64, MergeEngineError> {
            Ok(0)
        }
        async fn changes_since(&self, _: i64) -> Result<Vec<OutboundChange>, MergeEngineError> {
            Ok(Vec::new())
        }
        async fn apply(&self, change: &InboundChange) -> Result<ApplyOutcome, MergeEngineError> {
            self.applied
                .lock()
                .unwrap()
                .push((change.entity.entity_uuid.clone(), change.changeset.clone()));
            Ok(ApplyOutcome::complete())
        }
        fn replicated_set_fingerprint(&self) -> Option<i64> {
            self.fingerprint
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        written: Mutex<Vec<(String, Vec<u8>, i64)>>,
    }

    #[async_trait]
    impl CoverSink for RecordingSink {
        async fn write_cover(&self, uuid: &str, bytes: &[u8], hlc: i64) -> Result<(), SyncError> {
            self.written
                .lock()
                .unwrap()
                .push((uuid.to_string(), bytes.to_vec(), hlc));
            Ok(())
        }
    }

    /// Covers a device authored; one is served per read and the rest deferred, so a
    /// deferred cover has to be asked again.
    struct Covers {
        authored: Vec<(String, i64)>,
    }

    #[async_trait]
    impl LanCovers for Covers {
        async fn authored(&self) -> Result<Vec<(String, i64)>, SyncError> {
            Ok(self.authored.clone())
        }
        async fn read(&self, uuids: &[String], _: usize) -> Result<CoverBatch, SyncError> {
            let mut covers = Vec::new();
            let mut deferred = Vec::new();
            for uuid in uuids {
                match self.authored.iter().find(|(u, _)| u == uuid) {
                    Some((_, h)) if covers.is_empty() => covers.push(OutboundCover {
                        book_uuid: uuid.clone(),
                        bytes: format!("JPEG-{uuid}").into_bytes(),
                        hlc: *h,
                    }),
                    Some(_) => deferred.push(uuid.clone()),
                    None => {}
                }
            }
            Ok(CoverBatch { covers, deferred })
        }
    }

    /// Take one from `counter` unless it is at zero, and say whether one was taken.
    /// Written with `compare_exchange` so that it builds on every toolchain: the closure
    /// helpers of the atomics changed name between Rust versions.
    fn take_one(counter: &AtomicUsize) -> bool {
        let mut seen = counter.load(Ordering::SeqCst);
        while seen > 0 {
            match counter.compare_exchange(seen, seen - 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return true,
                Err(now) => seen = now,
            }
        }
        false
    }

    /// The serving side in the same process: the envelope goes through the real service.
    struct InProcess<'a> {
        server: LanServer<'a>,
        crypto: CryptoService<InMemoryNonceStore>,
        limiter: RateLimiter,
        busy: AtomicUsize,
        fail_after: AtomicUsize,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Deliver for InProcess<'_> {
        async fn deliver(&self, envelope: &EncryptedEnvelope) -> Result<Delivered, SyncError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call >= self.fail_after.load(Ordering::SeqCst) {
                return Err(SyncError::Transport("the network dropped".to_string()));
            }
            if take_one(&self.busy) {
                return Ok(Delivered::Busy);
            }
            match handle(
                &self.server,
                &self.crypto,
                &self.limiter,
                Instant::now(),
                LanInput::Envelope(envelope),
            )
            .await
            {
                LanOutcome::Answer(sealed) => Ok(Delivered::Envelope(*sealed)),
                LanOutcome::Refused(e) => Err(SyncError::Transport(format!("refused: {e}"))),
                LanOutcome::Busy => Ok(Delivered::Busy),
            }
        }
    }

    /// A peer that says what the test scripts, whatever it is asked.
    struct Scripted {
        replies: Mutex<VecDeque<Result<LanReply, SyncError>>>,
        requests: Mutex<Vec<LanesRequest>>,
    }

    impl Scripted {
        fn new(replies: Vec<LanesResponse>) -> Self {
            Self {
                replies: Mutex::new(
                    replies
                        .into_iter()
                        .map(|r| Ok(LanReply::Answer(Box::new(r))))
                        .collect(),
                ),
                requests: Mutex::new(Vec::new()),
            }
        }
        fn requests(&self) -> Vec<LanesRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl LanTransport for Scripted {
        async fn ask(&self, request: &LanesRequest) -> Result<LanReply, SyncError> {
            self.requests.lock().unwrap().push(request.clone());
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(SyncError::Transport("nothing more scripted".into())))
        }
    }

    fn response(status: LanesStatus) -> LanesResponse {
        serde_json::from_value(serde_json::json!({ "status": status })).unwrap()
    }

    fn ok(f: impl FnOnce(&mut LanesResponse)) -> LanesResponse {
        let mut r = response(LanesStatus::Ok);
        f(&mut r);
        r
    }

    // -- the world ----------------------------------------------------------

    fn entry(device_id: &str, identity: &NodeIdentity) -> DeviceEntry {
        DeviceEntry {
            device_id: device_id.to_string(),
            ed25519_pk: identity.verifying_key().to_bytes(),
            x25519_pk: identity.x25519_public_key().to_bytes(),
            name: device_id.to_string(),
        }
    }

    fn copy_of(identity: &NodeIdentity) -> NodeIdentity {
        let (signing, x25519) = identity.export_secret_bytes();
        NodeIdentity::from_bytes(&signing, &x25519)
    }

    async fn state_db() -> DbSyncStateStore {
        let mut opts = ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1);
        let db = Database::connect(opts).await.unwrap();
        for sql in [
            "CREATE TABLE account_sync_state (account_id TEXT PRIMARY KEY, \
             pull_cursor INTEGER NOT NULL DEFAULT 0, push_version INTEGER NOT NULL DEFAULT 0, \
             registry_seq INTEGER NOT NULL DEFAULT 0, last_synced_at TEXT, \
             full_repush_done INTEGER NOT NULL DEFAULT 0, \
             replicated_set_fingerprint INTEGER NOT NULL DEFAULT 0, registry_blob BLOB)",
            "CREATE TABLE account_lane_hlc (account_id TEXT NOT NULL, opaque_id TEXT NOT NULL, \
             device_id TEXT NOT NULL, last_hlc INTEGER NOT NULL DEFAULT 0, updated_at TEXT, \
             PRIMARY KEY (account_id, opaque_id, device_id))",
            "CREATE TABLE account_pending_lane (account_id TEXT NOT NULL, opaque_id TEXT NOT NULL, \
             device_id TEXT NOT NULL, entity_type TEXT NOT NULL, entity_uuid TEXT NOT NULL, \
             deleted INTEGER NOT NULL DEFAULT 0, changeset BLOB NOT NULL, hlc INTEGER NOT NULL, \
             attempts INTEGER NOT NULL DEFAULT 0, first_seen_at TEXT, updated_at TEXT, \
             PRIMARY KEY (account_id, opaque_id, device_id))",
            "CREATE TABLE account_peer_cursor (account_id TEXT NOT NULL, \
             peer_device_id TEXT NOT NULL, row_version INTEGER NOT NULL DEFAULT 0, \
             cover_hlc INTEGER NOT NULL DEFAULT 0, updated_at TEXT, \
             resume_version INTEGER, resume_table TEXT, resume_key BLOB, \
             PRIMARY KEY (account_id, peer_device_id))",
        ] {
            db.execute(Statement::from_string(
                db.get_database_backend(),
                sql.to_owned(),
            ))
            .await
            .unwrap();
        }
        DbSyncStateStore::new(db)
    }

    fn signed(bundle: &AccountKeyBundle, seq: u64, devices: Vec<DeviceEntry>) -> Vec<u8> {
        DeviceRegistry {
            account_id: ACCOUNT.to_string(),
            registry_seq: seq,
            devices,
        }
        .sign(&bundle.signing_key())
        .unwrap()
    }

    /// One account, a serving device and a requesting one, each with its own database. A
    /// third device is listed in both registries.
    struct World {
        bundle: AccountKeyBundle,
        server_id: NodeIdentity,
        requester_id: NodeIdentity,
        third: NodeIdentity,
        server_state: DbSyncStateStore,
        requester_state: DbSyncStateStore,
    }

    impl World {
        async fn new() -> Self {
            let bundle = AccountKeyBundle::generate();
            let (server_id, requester_id, third) = (
                NodeIdentity::generate(),
                NodeIdentity::generate(),
                NodeIdentity::generate(),
            );
            let blob = signed(
                &bundle,
                3,
                vec![
                    entry(SERVER, &server_id),
                    entry(REQUESTER, &requester_id),
                    entry("dev-third", &third),
                ],
            );
            let (server_state, requester_state) = (state_db().await, state_db().await);
            for state in [&server_state, &requester_state] {
                state.store_registry(ACCOUNT, 3, &blob).await.unwrap();
            }
            Self {
                bundle,
                server_id,
                requester_id,
                third,
                server_state,
                requester_state,
            }
        }

        fn server<'a>(
            &'a self,
            engine: &'a PagingEngine,
            covers: &'a dyn LanCovers,
        ) -> InProcess<'a> {
            InProcess {
                server: LanServer {
                    engine,
                    state: &self.server_state,
                    bundle: &self.bundle,
                    account_id: ACCOUNT,
                    device_id: SERVER,
                    covers,
                    pull_back: &NoPullBack {},
                },
                crypto: CryptoService::new(copy_of(&self.server_id), InMemoryNonceStore::new()),
                limiter: RateLimiter::new(1000, RATE_WINDOW),
                busy: AtomicUsize::new(0),
                fail_after: AtomicUsize::new(usize::MAX),
                calls: AtomicUsize::new(0),
            }
        }

        fn requester_crypto(&self) -> CryptoService<InMemoryNonceStore> {
            CryptoService::new(copy_of(&self.requester_id), InMemoryNonceStore::new())
        }

        fn server_peer(&self) -> PeerInfo {
            PeerInfo {
                verifying_key: self.server_id.verifying_key(),
                x25519_public: self.server_id.x25519_public_key(),
            }
        }

        fn requester<'a>(
            &'a self,
            engine: &'a RecordingEngine,
            sink: &'a RecordingSink,
            own_covers: &'a dyn LanCovers,
        ) -> LanExchange<'a> {
            LanExchange {
                engine,
                state: &self.requester_state,
                bundle: &self.bundle,
                account_id: ACCOUNT,
                device_id: REQUESTER,
                cover_sink: sink,
                own_covers,
                retry: RetryPolicy {
                    attempts: 4,
                    base: Duration::ZERO,
                },
            }
        }

        /// Run an exchange against `server` with the requester's keys, through envelopes.
        async fn run(
            &self,
            server: &InProcess<'_>,
            engine: &RecordingEngine,
            sink: &RecordingSink,
            own_covers: &dyn LanCovers,
        ) -> Result<LanExchangeStats, SyncError> {
            let crypto = self.requester_crypto();
            let transport = SealedTransport::new(&crypto, self.server_peer(), server);
            self.requester(engine, sink, own_covers)
                .exchange(&transport, SERVER)
                .await
        }
    }

    fn book(uuid: &str, hlc: i64) -> OutboundChange {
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

    fn five_books() -> Vec<OutboundChange> {
        vec![
            book("b1", 1),
            book("b2", 2),
            book("b3", 3),
            book("b4", 3),
            book("b5", 4),
        ]
    }

    // -- rows ---------------------------------------------------------------

    #[tokio::test]
    async fn a_walk_of_several_pages_is_applied_and_its_version_kept() {
        let w = World::new().await;
        let peer = PagingEngine::new(7, five_books(), 2);
        let server = w.server(&peer, &NoCovers);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        let stats = w.run(&server, &mine, &sink, &NoCovers).await.unwrap();

        assert_eq!(mine.applied_uuids(), ["b1", "b2", "b3", "b4", "b5"]);
        assert_eq!((stats.pages, stats.rows_applied, stats.failed), (3, 5, 0));
        assert_eq!(
            w.requester_state
                .peer_cursor(ACCOUNT, SERVER)
                .await
                .unwrap()
                .row_version,
            7,
            "the version of the last page: an edit made during the copy is above it"
        );
        let lane = w.bundle.opaque_id_b64("book", "b1");
        assert_eq!(
            w.requester_state
                .lane_hlc(ACCOUNT, &lane, SERVER)
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn a_second_exchange_asks_only_above_the_version_it_kept() {
        let w = World::new().await;
        let peer = PagingEngine::new(7, five_books(), 2);
        let server = w.server(&peer, &NoCovers);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());
        w.run(&server, &mine, &sink, &NoCovers).await.unwrap();

        let again = w.run(&server, &mine, &sink, &NoCovers).await.unwrap();

        assert_eq!(peer.asked().last(), Some(&ChangeCursor::after_version(7)));
        assert_eq!((again.pages, again.rows_applied), (1, 0));
        assert_eq!(mine.applied_uuids().len(), 5);
    }

    #[tokio::test]
    async fn an_interrupted_copy_keeps_the_old_cursor_and_the_floors_spare_the_rework() {
        let w = World::new().await;
        let peer = PagingEngine::new(7, five_books(), 2);
        let server = w.server(&peer, &NoCovers);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        // The network drops after the first page.
        server.fail_after.store(1, Ordering::SeqCst);
        assert!(w.run(&server, &mine, &sink, &NoCovers).await.is_err());
        assert_eq!(
            w.requester_state
                .peer_cursor(ACCOUNT, SERVER)
                .await
                .unwrap()
                .row_version,
            0,
            "an incomplete version is never stored"
        );
        assert_eq!(mine.applied_uuids(), ["b1", "b2"]);

        server.fail_after.store(usize::MAX, Ordering::SeqCst);
        let rest = w.run(&server, &mine, &sink, &NoCovers).await.unwrap();

        assert_eq!(
            rest.rows_applied, 3,
            "the copy resumes after the first page: the two applied are not asked for again"
        );
        assert_eq!(mine.applied_uuids(), ["b1", "b2", "b3", "b4", "b5"]);
        assert_eq!(
            w.requester_state
                .peer_cursor(ACCOUNT, SERVER)
                .await
                .unwrap()
                .row_version,
            7
        );
    }

    /// A copy that does not end in one go is not read again from its first page: the
    /// position after each page applied is kept, and the next exchange starts there.
    #[tokio::test]
    async fn an_interrupted_copy_resumes_where_it_stopped() {
        let w = World::new().await;
        let peer = PagingEngine::new(7, five_books(), 2);
        let server = w.server(&peer, &NoCovers);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        server.fail_after.store(1, Ordering::SeqCst);
        assert!(w.run(&server, &mine, &sink, &NoCovers).await.is_err());
        let left = w
            .requester_state
            .peer_resume(ACCOUNT, SERVER)
            .await
            .unwrap()
            .expect("the position after the first page");
        assert_eq!(
            w.requester_state
                .peer_cursor(ACCOUNT, SERVER)
                .await
                .unwrap()
                .row_version,
            0,
            "the version is still not complete"
        );

        server.fail_after.store(usize::MAX, Ordering::SeqCst);
        let asked_before = peer.asked().len();
        let rest = w.run(&server, &mine, &sink, &NoCovers).await.unwrap();

        assert_eq!(peer.asked()[asked_before], left, "starts where it stopped");
        assert_eq!((rest.pages, rest.rows_applied), (2, 3));
        assert_eq!(mine.applied_uuids(), ["b1", "b2", "b3", "b4", "b5"]);
        assert_eq!(
            w.requester_state
                .peer_resume(ACCOUNT, SERVER)
                .await
                .unwrap(),
            None,
            "a complete walk leaves no position"
        );
        assert_eq!(
            w.requester_state
                .peer_cursor(ACCOUNT, SERVER)
                .await
                .unwrap()
                .row_version,
            7
        );
    }

    #[tokio::test]
    async fn a_peer_restored_below_the_cursor_is_read_again_from_the_start() {
        let w = World::new().await;
        w.requester_state
            .set_peer_cursor(
                ACCOUNT,
                SERVER,
                PeerCursor {
                    row_version: 100,
                    cover_hlc: 0,
                },
            )
            .await
            .unwrap();
        // The peer went back to 25 and made edits since.
        let peer = PagingEngine::new(25, vec![book("b1", 21), book("b2", 24)], 10);
        let server = w.server(&peer, &NoCovers);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        let stats = w.run(&server, &mine, &sink, &NoCovers).await.unwrap();

        assert!(stats.restarted);
        assert_eq!(mine.applied_uuids(), ["b1", "b2"]);
        assert_eq!(
            w.requester_state
                .peer_cursor(ACCOUNT, SERVER)
                .await
                .unwrap()
                .row_version,
            25,
            "the cursor comes down with the peer's clock"
        );
    }

    #[tokio::test]
    async fn the_replay_after_a_new_table_comes_before_the_cursor_is_read() {
        let w = World::new().await;
        w.requester_state
            .set_replicated_set_fingerprint(ACCOUNT, 1)
            .await
            .unwrap();
        w.requester_state
            .set_peer_cursor(
                ACCOUNT,
                SERVER,
                PeerCursor {
                    row_version: 50,
                    cover_hlc: 0,
                },
            )
            .await
            .unwrap();
        let peer = PagingEngine::new(60, five_books(), 10);
        let server = w.server(&peer, &NoCovers);
        let mine = RecordingEngine {
            fingerprint: Some(2),
            ..Default::default()
        };

        w.run(&server, &mine, &RecordingSink::default(), &NoCovers)
            .await
            .unwrap();

        assert_eq!(
            peer.asked()[0],
            ChangeCursor::after_version(0),
            "read from the start once"
        );
        assert_eq!(
            w.requester_state
                .replicated_set_fingerprint(ACCOUNT)
                .await
                .unwrap(),
            2
        );
    }

    // -- the peer cannot make this device do what it likes ---------------------

    /// What was dropped was not received: saying "synchronised" and writing the cursor would
    /// have this device skip it for good.
    #[tokio::test]
    async fn lanes_sealed_under_another_devices_id_fail_the_exchange_and_keep_the_cursor() {
        let w = World::new().await;
        let forged = seal_lane(
            &w.bundle,
            ACCOUNT.as_bytes(),
            b"dev-third",
            "book".to_string(),
            "bx".to_string(),
            false,
            b"not the peer's".to_vec(),
            5,
        )
        .unwrap();
        let script = Scripted::new(vec![ok(|r| {
            r.db_version = 5;
            r.next = Some(ChangeCursor::after_version(3));
            r.lanes = vec![WireLane {
                opaque_id: forged.opaque_id,
                device_id: "dev-third".to_string(),
                deleted: false,
                blob: forged.blob,
            }];
        })]);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        let outcome = w
            .requester(&mine, &sink, &NoCovers)
            .exchange(&script, SERVER)
            .await;

        assert!(
            matches!(outcome, Err(SyncError::Transport(_))),
            "got {outcome:?}"
        );
        assert!(mine.applied_uuids().is_empty());
        assert_eq!(
            w.requester_state
                .peer_cursor(ACCOUNT, SERVER)
                .await
                .unwrap()
                .row_version,
            0,
            "the cursor stays where it was"
        );
        assert_eq!(
            w.requester_state
                .peer_resume(ACCOUNT, SERVER)
                .await
                .unwrap(),
            None,
            "nor does the position move past a page that was dropped"
        );
    }

    /// The position kept is sent back to the peer on the next exchange, and the peer
    /// refuses one outside its bounds: one such answer, kept, would fail every exchange
    /// after it. It is refused here, before anything is written.
    #[tokio::test]
    async fn a_position_the_peer_would_refuse_is_not_kept() {
        let w = World::new().await;
        let script = Scripted::new(vec![ok(|r| {
            r.db_version = 5;
            // Far past the longest key a real entity has.
            r.next = Some(ChangeCursor {
                version: 3,
                last: Some(("books".to_string(), vec![0; 100_000])),
            });
        })]);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        let outcome = w
            .requester(&mine, &sink, &NoCovers)
            .exchange(&script, SERVER)
            .await;

        assert!(
            matches!(outcome, Err(SyncError::Transport(_))),
            "got {outcome:?}"
        );
        assert_eq!(
            w.requester_state
                .peer_resume(ACCOUNT, SERVER)
                .await
                .unwrap(),
            None
        );
    }

    /// A device renamed between two enrollments is listed twice, under two names: it answers
    /// under its latest id, so that is the one to read from whichever entry was asked.
    #[tokio::test]
    async fn a_peer_asked_under_an_older_enrollment_is_read_under_its_latest_id() {
        let w = World::new().await;
        let blob = signed(
            &w.bundle,
            4,
            vec![
                entry("dev-server-old", &w.server_id),
                entry(SERVER, &w.server_id),
                entry(REQUESTER, &w.requester_id),
                entry("dev-third", &w.third),
            ],
        );
        for state in [&w.server_state, &w.requester_state] {
            state.store_registry(ACCOUNT, 4, &blob).await.unwrap();
        }
        let peer = PagingEngine::new(7, five_books(), 2);
        let server = w.server(&peer, &NoCovers);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        let crypto = w.requester_crypto();
        let transport = SealedTransport::new(&crypto, w.server_peer(), &server);
        let stats = w
            .requester(&mine, &sink, &NoCovers)
            .exchange(&transport, "dev-server-old")
            .await
            .unwrap();

        assert_eq!(mine.applied_uuids(), ["b1", "b2", "b3", "b4", "b5"]);
        assert_eq!((stats.rows_applied, stats.foreign_lanes), (5, 0));
        assert_eq!(
            w.requester_state
                .peer_cursor(ACCOUNT, SERVER)
                .await
                .unwrap()
                .row_version,
            7,
            "the cursor is kept under the id the peer answers under"
        );
    }

    #[tokio::test]
    async fn a_peer_that_does_not_move_its_cursor_is_an_error_not_a_loop() {
        let w = World::new().await;
        let stuck = ok(|r| r.next = Some(ChangeCursor::after_version(0)));
        let script = Scripted::new(vec![stuck]);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        let result = w
            .requester(&mine, &sink, &NoCovers)
            .exchange(&script, SERVER)
            .await;

        assert!(matches!(result, Err(SyncError::Transport(_))));
        assert_eq!(
            w.requester_state
                .peer_cursor(ACCOUNT, SERVER)
                .await
                .unwrap(),
            PeerCursor::default()
        );
    }

    #[tokio::test]
    async fn an_answer_of_another_type_or_from_another_device_is_refused() {
        let w = World::new().await;
        let requester = w.requester_crypto();
        let to_requester = |sender: &NodeIdentity, message_type: &str| {
            CryptoService::new(copy_of(sender), InMemoryNonceStore::new())
                .seal(
                    &w.requester_id.x25519_public_key(),
                    &ClearMessage {
                        message_type: message_type.to_string(),
                        payload: serde_json::json!({ "status": "ok" }),
                        timestamp: chrono::Utc::now().timestamp(),
                        message_id: "m".to_string(),
                        correlation_id: None,
                        reply_to_mailbox: None,
                        reply_to_write_token: None,
                    },
                )
                .unwrap()
        };
        struct Fixed(Mutex<Option<EncryptedEnvelope>>);
        #[async_trait]
        impl Deliver for Fixed {
            async fn deliver(&self, _: &EncryptedEnvelope) -> Result<Delivered, SyncError> {
                Ok(Delivered::Envelope(self.0.lock().unwrap().take().unwrap()))
            }
        }

        let wrong_type = Fixed(Mutex::new(Some(to_requester(
            &w.server_id,
            "book_sync_response",
        ))));
        let transport = SealedTransport::new(&requester, w.server_peer(), &wrong_type);
        assert!(matches!(
            transport.ask(&LanesRequest::default()).await,
            Err(SyncError::Transport(_))
        ));

        // Sealed by someone else than the peer the request went to.
        let impostor = Fixed(Mutex::new(Some(to_requester(&w.third, LANES_RESPONSE))));
        let transport = SealedTransport::new(&requester, w.server_peer(), &impostor);
        assert!(matches!(
            transport.ask(&LanesRequest::default()).await,
            Err(SyncError::Crypto(_))
        ));
    }

    // -- asking the peer to pull --------------------------------------------

    /// What the peer was asked to pull from, and how its pull ends.
    struct PullRecorder {
        pulled: Mutex<Vec<String>>,
        outcome: Result<(), String>,
    }

    impl crate::services::account_lan_service::PullBack for PullRecorder {
        fn begin(&self) -> Option<Box<dyn crate::services::account_lan_service::PendingPull + '_>> {
            Some(Box::new(self))
        }
    }

    #[async_trait]
    impl crate::services::account_lan_service::PendingPull for &PullRecorder {
        async fn pull_from(&self, peer_device_id: &str, _: bool) -> Result<(), String> {
            self.pulled.lock().unwrap().push(peer_device_id.to_string());
            self.outcome.clone()
        }
    }

    fn recorder(outcome: Result<(), String>) -> PullRecorder {
        PullRecorder {
            pulled: Mutex::new(Vec::new()),
            outcome,
        }
    }

    #[tokio::test]
    async fn a_peer_that_pulled_confirms_it_and_nothing_else_is_asked_of_it() {
        let w = World::new().await;
        let engine = PagingEngine::new(7, vec![], 10);
        let pull = recorder(Ok(()));
        let mut server = w.server(&engine, &NoCovers);
        server.server.pull_back = &pull;
        let requester = w.requester_crypto();

        let outcome = ask_to_pull(&requester, &w.server_peer(), &server, false).await;

        assert_eq!(outcome.unwrap(), PeerPull::Done);
        assert_eq!(*pull.pulled.lock().unwrap(), [REQUESTER]);
        assert_eq!(
            server.calls.load(Ordering::SeqCst),
            1,
            "one message, no more"
        );
    }

    #[tokio::test]
    async fn a_busy_peer_is_not_waited_for_a_peer_that_cannot_pull_says_why() {
        let w = World::new().await;
        let engine = PagingEngine::new(7, vec![], 10);
        let requester = w.requester_crypto();

        // Busy: the peer holds its session for an exchange of its own. The tap falls back
        // to one direction at once, it does not ask again.
        let pull = recorder(Ok(()));
        let mut server = w.server(&engine, &NoCovers);
        server.server.pull_back = &pull;
        server.busy.store(1, Ordering::SeqCst);
        assert_eq!(
            ask_to_pull(&requester, &w.server_peer(), &server, false)
                .await
                .unwrap(),
            PeerPull::Busy
        );
        assert!(pull.pulled.lock().unwrap().is_empty());

        let pull = recorder(Err("restart_required".to_string()));
        let mut server = w.server(&engine, &NoCovers);
        server.server.pull_back = &pull;
        assert_eq!(
            ask_to_pull(&requester, &w.server_peer(), &server, false)
                .await
                .unwrap(),
            PeerPull::Unavailable("restart_required".to_string())
        );
    }

    #[tokio::test]
    async fn a_peer_that_asked_too_often_is_told_to_wait() {
        let w = World::new().await;
        let engine = PagingEngine::new(7, vec![], 10);
        let pull = recorder(Ok(()));
        let mut server = w.server(&engine, &NoCovers);
        server.server.pull_back = &pull;
        let requester = w.requester_crypto();

        let mut last = PeerPull::Done;
        for _ in 0..=crate::services::account_lan_service::PULL_RATE_MAX_REQUESTS {
            last = ask_to_pull(&requester, &w.server_peer(), &server, false)
                .await
                .unwrap();
        }

        assert_eq!(last, PeerPull::RateLimited);
    }

    #[tokio::test]
    async fn the_confirmation_must_come_from_the_peer_asked_and_be_a_pull_answer() {
        let w = World::new().await;
        let requester = w.requester_crypto();
        let to_requester = |sender: &NodeIdentity, message_type: &str| {
            CryptoService::new(copy_of(sender), InMemoryNonceStore::new())
                .seal(
                    &w.requester_id.x25519_public_key(),
                    &ClearMessage {
                        message_type: message_type.to_string(),
                        payload: serde_json::json!({ "status": "done" }),
                        timestamp: chrono::Utc::now().timestamp(),
                        message_id: "m".to_string(),
                        correlation_id: None,
                        reply_to_mailbox: None,
                        reply_to_write_token: None,
                    },
                )
                .unwrap()
        };
        struct Fixed(Mutex<Option<EncryptedEnvelope>>);
        #[async_trait]
        impl Deliver for Fixed {
            async fn deliver(&self, _: &EncryptedEnvelope) -> Result<Delivered, SyncError> {
                Ok(Delivered::Envelope(self.0.lock().unwrap().take().unwrap()))
            }
        }

        // The answer to another request is no confirmation.
        let wrong_type = Fixed(Mutex::new(Some(to_requester(&w.server_id, LANES_RESPONSE))));
        assert!(matches!(
            ask_to_pull(&requester, &w.server_peer(), &wrong_type, false).await,
            Err(SyncError::Transport(_))
        ));
        // Neither is one sealed by someone else: a device cannot vouch for another.
        let impostor = Fixed(Mutex::new(Some(to_requester(&w.third, PULL_RESPONSE))));
        assert!(matches!(
            ask_to_pull(&requester, &w.server_peer(), &impostor, false).await,
            Err(SyncError::Crypto(_))
        ));
    }

    /// Someone between the two devices keeps an answer back and gives it for the next
    /// request: sealed by the right device and not yet seen, it opens, but it answers
    /// another question.
    struct Holding<'a> {
        inner: &'a InProcess<'a>,
        held: Mutex<Option<EncryptedEnvelope>>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Deliver for Holding<'_> {
        async fn deliver(&self, envelope: &EncryptedEnvelope) -> Result<Delivered, SyncError> {
            let answer = self.inner.deliver(envelope).await?;
            let Delivered::Envelope(answer) = answer else {
                return Ok(answer);
            };
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                *self.held.lock().unwrap() = Some(answer);
                return Ok(Delivered::Busy);
            }
            Ok(Delivered::Envelope(
                self.held.lock().unwrap().take().unwrap(),
            ))
        }
    }

    #[tokio::test]
    async fn an_answer_held_back_does_not_confirm_the_next_pull_request() {
        let w = World::new().await;
        let engine = PagingEngine::new(7, vec![], 10);
        let pull = recorder(Ok(()));
        let mut server = w.server(&engine, &NoCovers);
        server.server.pull_back = &pull;
        let holding = Holding {
            inner: &server,
            held: Mutex::new(None),
            calls: AtomicUsize::new(0),
        };
        let requester = w.requester_crypto();

        assert_eq!(
            ask_to_pull(&requester, &w.server_peer(), &holding, false)
                .await
                .unwrap(),
            PeerPull::Busy
        );
        let replayed = ask_to_pull(&requester, &w.server_peer(), &holding, false).await;

        assert!(
            matches!(replayed, Err(SyncError::Transport(_))),
            "got {replayed:?}"
        );
    }

    #[tokio::test]
    async fn a_page_held_back_is_not_taken_for_the_answer_to_the_next_request() {
        let w = World::new().await;
        let peer = PagingEngine::new(7, five_books(), 2);
        let server = w.server(&peer, &NoCovers);
        let holding = Holding {
            inner: &server,
            held: Mutex::new(None),
            calls: AtomicUsize::new(0),
        };
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());
        let crypto = w.requester_crypto();
        let transport = SealedTransport::new(&crypto, w.server_peer(), &holding);

        let outcome = w
            .requester(&mine, &sink, &NoCovers)
            .exchange(&transport, SERVER)
            .await;

        assert!(
            matches!(outcome, Err(SyncError::Transport(_))),
            "got {outcome:?}"
        );
        assert!(mine.applied_uuids().is_empty());
    }

    // -- waiting ------------------------------------------------------------

    #[tokio::test]
    async fn a_busy_peer_is_asked_again_and_one_that_stays_busy_is_an_error() {
        let w = World::new().await;
        let peer = PagingEngine::new(7, five_books(), 10);
        let server = w.server(&peer, &NoCovers);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        server.busy.store(2, Ordering::SeqCst);
        let stats = w.run(&server, &mine, &sink, &NoCovers).await.unwrap();
        assert_eq!(stats.rows_applied, 5);

        let w = World::new().await;
        let server = w.server(&peer, &NoCovers);
        let mine = RecordingEngine::default();
        server.busy.store(100, Ordering::SeqCst);
        let result = w.run(&server, &mine, &sink, &NoCovers).await;
        assert!(matches!(&result, Err(SyncError::PeerBusy)));
        assert!(mine.applied_uuids().is_empty());
        assert_eq!(
            w.requester_state
                .peer_cursor(ACCOUNT, SERVER)
                .await
                .unwrap(),
            PeerCursor::default()
        );
    }

    #[tokio::test]
    async fn a_limited_request_is_waited_out_and_asked_again() {
        let w = World::new().await;
        let script = Scripted::new(vec![
            response(LanesStatus::RateLimited),
            ok(|r| r.db_version = 4),
            ok(|_| {}),
        ]);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        w.requester(&mine, &sink, &NoCovers)
            .exchange(&script, SERVER)
            .await
            .unwrap();

        let rows: Vec<_> = script
            .requests()
            .into_iter()
            .filter(|r| r.part == LanesPart::Rows)
            .collect();
        assert_eq!(rows.len(), 2, "the same request, twice");
        assert_eq!(
            w.requester_state
                .peer_cursor(ACCOUNT, SERVER)
                .await
                .unwrap()
                .row_version,
            4
        );
    }

    #[tokio::test]
    async fn a_request_the_peer_cannot_read_or_serve_is_not_retried() {
        for status in [LanesStatus::BadRequest, LanesStatus::Unavailable] {
            let w = World::new().await;
            let script = Scripted::new(vec![response(status), ok(|_| {})]);
            let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());
            let result = w
                .requester(&mine, &sink, &NoCovers)
                .exchange(&script, SERVER)
                .await;
            assert!(matches!(result, Err(SyncError::Transport(_))));
            assert_eq!(script.requests().len(), 1);
        }
    }

    // -- the registry -------------------------------------------------------

    #[tokio::test]
    async fn a_newer_registry_is_adopted_and_kept_as_the_peer_signed_it() {
        let w = World::new().await;
        let newcomer = NodeIdentity::generate();
        let newer = signed(
            &w.bundle,
            4,
            vec![
                entry(SERVER, &w.server_id),
                entry(REQUESTER, &w.requester_id),
                entry("dev-third", &w.third),
                entry("dev-new", &newcomer),
            ],
        );
        w.server_state
            .store_registry(ACCOUNT, 4, &newer)
            .await
            .unwrap();
        let peer = PagingEngine::new(7, five_books(), 10);
        let server = w.server(&peer, &NoCovers);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        let stats = w.run(&server, &mine, &sink, &NoCovers).await.unwrap();

        assert!(stats.registry_adopted);
        assert_eq!(w.requester_state.registry_seq(ACCOUNT).await.unwrap(), 4);
        assert_eq!(
            w.requester_state.registry_blob(ACCOUNT).await.unwrap(),
            Some(newer),
            "kept byte for byte"
        );
        assert_eq!(stats.rows_applied, 5);
    }

    #[tokio::test]
    async fn a_registry_that_drops_the_peer_or_this_device_stops_the_exchange() {
        let lane = |w: &World| {
            let sealed = seal_lane(
                &w.bundle,
                ACCOUNT.as_bytes(),
                SERVER.as_bytes(),
                "book".to_string(),
                "b1".to_string(),
                false,
                b"x".to_vec(),
                1,
            )
            .unwrap();
            WireLane {
                opaque_id: sealed.opaque_id,
                device_id: SERVER.to_string(),
                deleted: false,
                blob: sealed.blob,
            }
        };
        for dropped in [SERVER, REQUESTER] {
            let w = World::new().await;
            let kept: Vec<DeviceEntry> = [
                (SERVER, &w.server_id),
                (REQUESTER, &w.requester_id),
                ("dev-third", &w.third),
            ]
            .into_iter()
            .filter(|(id, _)| *id != dropped)
            .map(|(id, identity)| entry(id, identity))
            .collect();
            let blob = signed(&w.bundle, 4, kept);
            let l = lane(&w);
            let script = Scripted::new(vec![ok(|r| {
                r.registry = Some(encode_blob_standard(&blob));
                r.lanes = vec![l];
            })]);
            let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

            let result = w
                .requester(&mine, &sink, &NoCovers)
                .exchange(&script, SERVER)
                .await;

            assert!(
                matches!(result, Err(SyncError::Registry(_))),
                "dropping {dropped}"
            );
            assert!(
                mine.applied_uuids().is_empty(),
                "nothing it served is applied"
            );
        }
    }

    #[tokio::test]
    async fn a_registry_older_than_ours_is_refused() {
        let w = World::new().await;
        let older = signed(
            &w.bundle,
            2,
            vec![
                entry(SERVER, &w.server_id),
                entry(REQUESTER, &w.requester_id),
            ],
        );
        let script = Scripted::new(vec![ok(|r| {
            r.registry = Some(encode_blob_standard(&older))
        })]);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        let result = w
            .requester(&mine, &sink, &NoCovers)
            .exchange(&script, SERVER)
            .await;

        assert!(matches!(result, Err(SyncError::Registry(_))));
        assert_eq!(w.requester_state.registry_seq(ACCOUNT).await.unwrap(), 3);
    }

    #[tokio::test]
    async fn nobody_is_authorized_without_a_registry_or_for_a_stranger_or_for_itself() {
        let w = World::new().await;
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());
        let script = Scripted::new(vec![]);
        let exchange = w.requester(&mine, &sink, &NoCovers);
        for peer in [REQUESTER, "dev-nobody"] {
            let result = exchange.exchange(&script, peer).await;
            assert!(matches!(result, Err(SyncError::Registry(_))), "{peer}");
        }
        assert!(script.requests().is_empty());

        let bare = World::new().await;
        let empty = state_db().await;
        let exchange = LanExchange {
            state: &empty,
            ..bare.requester(&mine, &sink, &NoCovers)
        };
        assert!(matches!(
            exchange.exchange(&script, SERVER).await,
            Err(SyncError::Registry(_))
        ));
        assert!(script.requests().is_empty());
    }

    // -- covers -------------------------------------------------------------

    #[tokio::test]
    async fn a_cover_is_asked_only_when_no_device_holds_it_at_least_as_recent() {
        let w = World::new().await;
        // b1: another device already gave us a more recent one. b2: nobody did.
        // b3: this device set its own, more recent. b4: the peer's is more recent than ours.
        let lane = |uuid: &str| w.bundle.opaque_id_b64("cover", uuid);
        w.requester_state
            .set_lane_hlc(ACCOUNT, &lane("b1"), "dev-third", 200)
            .await
            .unwrap();
        w.requester_state
            .set_lane_hlc(ACCOUNT, &lane("b4"), "dev-third", 50)
            .await
            .unwrap();
        let own = Covers {
            authored: vec![("b3".to_string(), 150)],
        };
        let listed = ["b1", "b2", "b3", "b4"].map(|u| CoverEntry {
            book_uuid: u.to_string(),
            h: 100,
        });
        let script = Scripted::new(vec![
            ok(|_| {}),
            ok(|r| r.cover_list = listed.to_vec()),
            ok(|_| {}),
            ok(|_| {}),
        ]);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        let stats = w
            .requester(&mine, &sink, &own)
            .exchange(&script, SERVER)
            .await
            .unwrap();

        let asked: Vec<_> = script
            .requests()
            .into_iter()
            .filter_map(|r| match r.part {
                LanesPart::Covers { book_uuids } => Some(book_uuids),
                _ => None,
            })
            .collect();
        assert_eq!(asked, [vec!["b2".to_string(), "b4".to_string()]]);
        assert_eq!(stats.covers_asked, 2);
    }

    #[tokio::test]
    async fn two_covers_of_the_same_second_are_settled_by_device_id_as_on_the_hub_road() {
        let w = World::new().await;
        // The peer is `dev-server`, which sorts after `dev-requester` and `dev-aaa` and
        // before `dev-third`. Every cover below is of the second the peer lists.
        let lane = |uuid: &str| w.bundle.opaque_id_b64("cover", uuid);
        w.requester_state
            .set_lane_hlc(ACCOUNT, &lane("held-by-greater"), "dev-third", 100)
            .await
            .unwrap();
        w.requester_state
            .set_lane_hlc(ACCOUNT, &lane("held-by-lesser"), "dev-aaa", 100)
            .await
            .unwrap();
        let own = Covers {
            authored: vec![("set-here".to_string(), 100)],
        };
        let listed = ["held-by-greater", "held-by-lesser", "set-here"].map(|u| CoverEntry {
            book_uuid: u.to_string(),
            h: 100,
        });
        let script = Scripted::new(vec![
            ok(|_| {}),
            ok(|r| r.cover_list = listed.to_vec()),
            ok(|_| {}),
            ok(|_| {}),
        ]);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        w.requester(&mine, &sink, &own)
            .exchange(&script, SERVER)
            .await
            .unwrap();

        let asked: Vec<_> = script
            .requests()
            .into_iter()
            .filter_map(|r| match r.part {
                LanesPart::Covers { book_uuids } => Some(book_uuids),
                _ => None,
            })
            .collect();
        assert_eq!(
            asked,
            [vec!["held-by-lesser".to_string(), "set-here".to_string()]],
            "the peer's cover wins against a lesser id, loses against a greater one"
        );
    }

    #[tokio::test]
    async fn covers_travel_in_two_steps_and_a_deferred_one_is_asked_again() {
        let w = World::new().await;
        let authored = vec![
            ("b1".to_string(), 100),
            ("b2".to_string(), 110),
            ("b3".to_string(), 120),
        ];
        let peer = PagingEngine::new(1, vec![], 10);
        let covers = Covers { authored };
        let server = w.server(&peer, &covers);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        let stats = w.run(&server, &mine, &sink, &NoCovers).await.unwrap();

        // One cover per answer: the other two come back deferred and are asked again.
        assert_eq!((stats.covers_asked, stats.covers_applied), (3, 3));
        let written = sink.written.lock().unwrap().clone();
        assert_eq!(
            written,
            vec![
                ("b1".to_string(), b"JPEG-b1".to_vec(), 100),
                ("b2".to_string(), b"JPEG-b2".to_vec(), 110),
                ("b3".to_string(), b"JPEG-b3".to_vec(), 120),
            ]
        );
        let lane = w.bundle.opaque_id_b64("cover", "b2");
        assert_eq!(
            w.requester_state
                .lane_hlc(ACCOUNT, &lane, SERVER)
                .await
                .unwrap(),
            110
        );

        // The floors now say it is all held: a second exchange asks for nothing.
        let again = w.run(&server, &mine, &sink, &NoCovers).await.unwrap();
        assert_eq!((again.covers_asked, again.covers_applied), (0, 0));
    }

    #[tokio::test]
    async fn a_book_listed_twice_is_asked_for_once() {
        let w = World::new().await;
        let entry = CoverEntry {
            book_uuid: "b1".to_string(),
            h: 100,
        };
        let script = Scripted::new(vec![
            ok(|_| {}),
            ok(|r| r.cover_list = vec![entry.clone(), entry.clone()]),
            ok(|_| {}),
        ]);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        let stats = w
            .requester(&mine, &sink, &NoCovers)
            .exchange(&script, SERVER)
            .await
            .unwrap();

        assert_eq!(stats.covers_asked, 1);
        let asked: Vec<_> = script
            .requests()
            .into_iter()
            .filter_map(|r| match r.part {
                LanesPart::Covers { book_uuids } => Some(book_uuids),
                _ => None,
            })
            .collect();
        assert_eq!(asked, [vec!["b1".to_string()]]);
    }

    #[tokio::test]
    async fn a_policy_of_no_attempts_still_asks_once() {
        let w = World::new().await;
        let script = Scripted::new(vec![ok(|r| r.db_version = 3), ok(|_| {})]);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());
        let mut exchange = w.requester(&mine, &sink, &NoCovers);
        exchange.retry.attempts = 0;

        exchange.exchange(&script, SERVER).await.unwrap();

        assert!(!script.requests().is_empty());
    }

    #[tokio::test]
    async fn a_peer_that_sends_more_covers_than_were_asked_is_an_error() {
        let w = World::new().await;
        let sealed = |uuid: &str| {
            let lane = seal_lane(
                &w.bundle,
                ACCOUNT.as_bytes(),
                SERVER.as_bytes(),
                "cover".to_string(),
                uuid.to_string(),
                false,
                b"JPEG".to_vec(),
                100,
            )
            .unwrap();
            WireLane {
                opaque_id: lane.opaque_id,
                device_id: SERVER.to_string(),
                deleted: false,
                blob: lane.blob,
            }
        };
        let script = Scripted::new(vec![
            ok(|_| {}),
            ok(|r| {
                r.cover_list = vec![CoverEntry {
                    book_uuid: "b1".to_string(),
                    h: 100,
                }]
            }),
            ok(|r| r.lanes = vec![sealed("b1"), sealed("b2")]),
        ]);
        let (mine, sink) = (RecordingEngine::default(), RecordingSink::default());

        let result = w
            .requester(&mine, &sink, &NoCovers)
            .exchange(&script, SERVER)
            .await;

        assert!(matches!(result, Err(SyncError::Transport(_))));
        assert!(sink.written.lock().unwrap().is_empty());
    }
}
