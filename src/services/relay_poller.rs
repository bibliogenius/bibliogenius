//! Background relay poller — periodically checks the relay hub for incoming messages.
//!
//! See SECURITY_GUIDELINES.md §B10 for polling jitter requirements.
//! ADR-012: Added reply-to deposit logic and correlation matching for relay request-response.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sea_orm::{ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set};

use tokio::sync::RwLock;

use crate::api::e2ee::{build_known_peers, dispatch_clear_message};

/// Cooldown tracker for relay-based peer views (keyed by peer ID).
/// 15-minute cooldown per peer, same as the HTTP middleware.
static RELAY_VIEW_COOLDOWN: std::sync::LazyLock<RwLock<HashMap<i32, Instant>>> =
    std::sync::LazyLock::new(|| RwLock::new(HashMap::new()));

/// Count a relay-based library view from a peer, with 15-min cooldown per peer ID.
async fn count_relay_view(db: &sea_orm::DatabaseConnection, peer_id: i32) {
    tracing::debug!("View counter: counting relay view for peer {peer_id}");
    let cooldown = Duration::from_secs(900);
    let now = Instant::now();

    // Fast path: read-only check
    {
        let map = RELAY_VIEW_COOLDOWN.read().await;
        if let Some(&last) = map.get(&peer_id)
            && now.duration_since(last) < cooldown
        {
            tracing::debug!("View counter: peer {peer_id} in cooldown, skipping");
            return;
        }
    }

    // Slow path: write lock
    let mut map = RELAY_VIEW_COOLDOWN.write().await;
    if let Some(&last) = map.get(&peer_id)
        && now.duration_since(last) < cooldown
    {
        return;
    }
    map.insert(peer_id, now);
    if map.len() > 100 {
        map.retain(|_, last| now.duration_since(*last) < cooldown);
    }
    drop(map);

    tracing::debug!("View counter: recording peer view in DB");
    crate::api::view_counter::record_peer_view(db).await;
}

/// Fetch follower view count from the hub and sync it to local SQLite.
/// Called periodically (~every 30 min) from the polling loop.
async fn sync_follower_views(db: &sea_orm::DatabaseConnection) {
    use crate::services::hub_directory_service::HubDirectoryService;

    // 1. Get our hub directory config (contains our node_id)
    let config = match HubDirectoryService::get_config(db).await {
        Ok(Some(c)) => c,
        _ => return, // Not registered on hub, nothing to sync
    };

    // 2. Fetch our own profile from the hub (includes view_count)
    let svc = HubDirectoryService::new();
    match svc.get_profile(db, &config.node_id).await {
        Ok(profile) => {
            if let Some(count) = profile.view_count
                && let Err(e) = crate::api::view_counter::record_follower_views(db, count).await
            {
                tracing::warn!("Failed to record follower views: {e}");
            }
        }
        Err(e) => {
            tracing::debug!("Follower views sync skipped: {e:?}");
        }
    }
}

use crate::api::relay::get_my_relay_config;
use crate::crypto::envelope::ClearMessage;
use crate::infrastructure::AppState;
use crate::models::peer;
use crate::services::catalog_events::{self, CatalogChangedEvent};
use crate::services::crypto_service::MAX_TIMESTAMP_DRIFT_SECS;
use crate::services::e2ee_transport::E2eeTransportError;
use crate::services::nudge_events::{self, NudgeEvent, NudgeSource};
use crate::services::profile_events::{self, ProfileChangedEvent};
use crate::services::relay_transport::{BLOB_TOO_LARGE_STATUS, RelayBlob, RelayTransport};

/// Start the background relay polling loop.
///
/// Polls at `interval` + random jitter (0-10s per B10) for incoming messages.
/// Each message is opened, dispatched through the standard E2EE pipeline,
/// then acknowledged (deleted from the relay).
pub async fn start_relay_polling(state: AppState, interval: Duration) {
    use rand::Rng;

    tracing::info!("Relay poller: started (interval: {}s)", interval.as_secs());

    // ADR-073: the hub gate is closed until the app says the user agreed to
    // register. Waiting for it here, rather than skipping a cycle, means a
    // consenting installation reads its mailbox the moment the gate opens:
    // nothing is delayed by a whole interval, nothing is lost.
    let mut gate = crate::services::hub_gate::subscribe();
    crate::services::hub_gate::opened(&mut gate).await;

    // First poll immediately (auto-heal stale mailboxes without waiting 60s)
    if let Err(e) = poll_once(&state, NudgeSource::Polling).await {
        tracing::warn!("Relay poller: {e}");
    }

    let mut poll_count: u32 = 0;

    loop {
        // Jitter: 0-10 seconds (B10: prevent timing correlation)
        let jitter_ms = rand::thread_rng().gen_range(0..10_000);
        tokio::time::sleep(interval + Duration::from_millis(jitter_ms)).await;

        // A gate closed meanwhile: sleep until it opens again, then poll.
        crate::services::hub_gate::opened(&mut gate).await;

        if let Err(e) = poll_once(&state, NudgeSource::Polling).await {
            tracing::warn!("Relay poller: {e}");
        }

        // Sync follower views from hub every ~30 polls (~30 min at 60s interval)
        poll_count += 1;
        if poll_count.is_multiple_of(30) {
            sync_follower_views(state.db()).await;
        }
    }
}

/// Execute a single poll cycle. Public so it can be triggered by `poll_now` endpoint (ADR-012).
///
/// `source` indicates which subsystem triggered this cycle (timer, WS nudge, manual).
/// It is forwarded to the nudge event bus so Flutter UI consumers can distinguish
/// fast-path (WebSocket) from fallback-path (Polling) updates.
///
/// Uses `try_lock()` on `AppState::relay_poll_lock` to prevent concurrent executions.
/// If another cycle is already running, returns `Ok(())` immediately — the running
/// cycle will fetch and ack all pending messages, so no messages are lost.
///
/// Callers that must not drop their trigger (e.g. the WS nudge `poll_worker`) should
/// use `poll_once_wait()` instead, which blocks until the lock is free.
pub async fn poll_once(state: &AppState, source: NudgeSource) -> Result<(), String> {
    // Prevent double-processing: timer, WS nudge, poll_now, and peer.rs can all call
    // poll_once() concurrently. Without this guard they would each fetch the same
    // relay messages before acks go through, leading to duplicate processing.
    let _poll_guard = match state.relay_poll_lock().try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            tracing::debug!("poll_once({source:?}): another cycle is already running, skipping");
            return Ok(());
        }
    };
    poll_inner(state, source).await
}

/// Like `poll_once`, but waits for the lock instead of skipping if another cycle is running.
///
/// Used exclusively by the WS nudge `poll_worker` to guarantee that every WS nudge
/// triggers a poll cycle. Other callers (timer, `poll_now`, peer.rs) use `poll_once()`
/// (skip-if-busy) so the double-processing guard is still effective — only one cycle
/// runs at a time and all others are safely discarded.
pub(crate) async fn poll_once_wait(state: &AppState, source: NudgeSource) -> Result<(), String> {
    // Wait for any in-progress cycle to finish, then run our own.
    // lock().await (not try_lock) ensures WS nudges are never silently dropped.
    let _poll_guard = state.relay_poll_lock().lock().await;
    poll_inner(state, source).await
}

/// Inner poll logic, called with the relay poll lock already held.
async fn poll_inner(state: &AppState, source: NudgeSource) -> Result<(), String> {
    // ADR-073: nothing is read from the hub before the user agreed to
    // register. The transport refuses anyway; returning here keeps a silent
    // installation from logging a refusal every cycle.
    if !crate::services::hub_gate::is_open() {
        tracing::debug!("Relay poller: hub gate closed, skipping");
        return Ok(());
    }

    let db = state.db();

    // 1. Load my relay config
    let config = match get_my_relay_config(db).await {
        Some(c) => c,
        None => {
            tracing::debug!("Relay poller: No relay config, skipping");
            return Ok(());
        }
    };

    // 2. Get crypto service (optional - only needed for encrypted messages)
    let crypto_service = state.crypto_service().cloned();

    // 3. Poll relay for pending messages (does not require crypto)
    let relay = RelayTransport::new(crypto_service.clone());
    let (envelopes, raw_blobs) = match relay
        .poll(&config.relay_url, &config.mailbox_uuid, &config.read_token)
        .await
    {
        Ok(result) => result,
        Err(E2eeTransportError::PeerError(404, _)) => {
            // Mailbox expired or deleted on the hub - auto-recreate
            tracing::warn!(
                "Relay poller: Mailbox {} not found (expired/deleted), recreating...",
                config.mailbox_uuid
            );
            match recreate_mailbox(db, &config.relay_url, &config.mailbox_uuid).await {
                Ok(new_uuid) => {
                    tracing::info!("Relay poller: New mailbox created: {new_uuid}");
                    // Notify peers of new credentials (requires crypto, handled internally)
                    notify_peers_of_new_credentials(state, &config.relay_url, &new_uuid).await;
                }
                Err(e) => {
                    tracing::warn!("Relay poller: Failed to recreate mailbox: {e}");
                }
            }
            return Ok(());
        }
        Err(e) => return Err(format!("poll failed: {e}")),
    };

    if envelopes.is_empty() && raw_blobs.is_empty() {
        tracing::debug!(
            "Relay poller: No messages in mailbox {}",
            config.mailbox_uuid
        );
        // The hub also nudges on directory events (a follow request, its
        // approval, a borrow request, its answer), which deposit nothing in
        // the mailbox (ADR-017). A poll the sidecar triggered that finds it
        // empty is therefore news of that kind: the app's lists are told to
        // refresh (ADR-078 D4). The periodic poll finds an empty mailbox
        // every cycle and tells nobody.
        if source == NudgeSource::WebSocket {
            nudge_events::bus().emit(NudgeEvent {
                mailbox_id: config.mailbox_uuid.clone(),
                source,
            });
        }
        return Ok(());
    }

    tracing::info!(
        "Relay poller: Received {} encrypted + {} raw message(s) from relay",
        envelopes.len(),
        raw_blobs.len()
    );

    // 4a. Process raw messages first (e.g., connection requests from new peers).
    // These do NOT require crypto and must always be processed.
    for blob in &raw_blobs {
        let RelayBlob::Raw(msg_id, bytes) = blob else {
            continue;
        };
        if let Err(e) = handle_raw_relay_message(db, bytes).await {
            tracing::warn!("Relay poller: Failed to process raw message {msg_id}: {e}");
        }
        // Always ACK raw messages to prevent mailbox bloat.
        // Failed messages are not retryable (malformed data won't fix itself).
        if let Err(e) = relay
            .ack(
                &config.relay_url,
                &config.mailbox_uuid,
                &config.read_token,
                *msg_id,
            )
            .await
        {
            tracing::error!(
                "Relay poller: Failed to ack raw message {msg_id}: {e} \
                 (message remains in mailbox, sidecar will re-nudge)"
            );
        }
    }

    // 4b. Encrypted messages require the crypto service.
    // If crypto is not ready, leave encrypted messages in the mailbox for next cycle.
    let Some(crypto_svc) = crypto_service else {
        if !envelopes.is_empty() {
            tracing::warn!(
                "Relay poller: {} encrypted message(s) pending but crypto not ready - will retry next cycle",
                envelopes.len()
            );
        }
        // Phase 3a (ADR-017): if raw blobs were processed, signal Flutter listeners
        // even though encrypted processing is deferred.
        if !raw_blobs.is_empty() {
            nudge_events::bus().emit(NudgeEvent {
                mailbox_id: config.mailbox_uuid.clone(),
                source,
            });
        }
        return Ok(());
    };

    // 4c. Load all E2EE-capable peers
    //     (reload after raw processing, new peers may exist)
    let peers = peer::Entity::find()
        .filter(peer::Column::KeyExchangeDone.eq(true))
        .all(db)
        .await
        .map_err(|e| format!("failed to load peers: {e}"))?;

    let (known_peers, peer_models) = build_known_peers(&peers);
    if known_peers.is_empty() && !envelopes.is_empty() {
        tracing::warn!("Relay poller: No known E2EE peers, cannot process encrypted messages");
        // Raw blobs were already processed and acked in step 4a.
        // Emit nudge so Flutter refreshes for those (e.g. a connection_request
        // that just created a new peer entry), even though encrypted messages
        // are deferred to the next cycle. Mirrors the crypto-not-ready path in 4b.
        if !raw_blobs.is_empty() {
            nudge_events::bus().emit(NudgeEvent {
                mailbox_id: config.mailbox_uuid.clone(),
                source,
            });
        }
        return Ok(());
    }

    // 5. Process each encrypted message
    for (message_id, envelope) in &envelopes {
        match process_relay_message(
            state,
            &config.relay_url,
            &crypto_svc,
            envelope,
            &known_peers,
            &peer_models,
        )
        .await
        {
            Ok(()) => {}
            Err(e) => {
                tracing::warn!("Relay poller: Failed to process message {message_id}: {e}");
            }
        }
        // Always ACK to prevent mailbox bloat. E2EE messages that fail to
        // decrypt (wrong key, unknown sender) won't succeed on retry.
        if let Err(e) = relay
            .ack(
                &config.relay_url,
                &config.mailbox_uuid,
                &config.read_token,
                *message_id,
            )
            .await
        {
            tracing::error!(
                "Relay poller: Failed to ack message {message_id}: {e} \
                 (message remains in mailbox - risk of double processing on next nudge)"
            );
        }
    }

    // Phase 3a (ADR-017): signal Flutter listeners that fresh data was persisted.
    // Reaching this point means at least one message (raw or encrypted) was processed,
    // because the empty case returns early above.
    nudge_events::bus().emit(NudgeEvent {
        mailbox_id: config.mailbox_uuid.clone(),
        source,
    });

    Ok(())
}

/// Message types that carry state and stay worth handling after waiting in the
/// mailbox of an offline recipient, along with `RESPONSE_TYPES`. Any other type
/// is dropped past `MAX_TIMESTAMP_DRIFT_SECS`: nobody waits for the answer to an
/// old question any more, and a backlog of answers would fill the requester's
/// mailbox, where the oldest messages are evicted.
const LATE_DELIVERY_TYPES: &[&str] = &[
    "loan_request",
    "loan_confirmation",
    "loan_offer",
    "status_update",
    "peer_disconnect",
    "relay_credential_update",
];

/// Past this age, the borrower may no longer be waiting for the answer to its loan
/// request (`DEFAULT_E2EE_RELAY_TIMEOUT`, 90 seconds). The margin covers a small
/// clock difference. A larger one only costs an automatic approval, or lets one
/// through as it could before.
const LATE_LOAN_REQUEST_SECS: i64 = 60;

/// Name older versions send in `library_manifest_response` when the library
/// kept its default name: the seed of their legacy `libraries` table.
const LEGACY_PLACEHOLDER_LIBRARY_NAME: &str = "My Library";

/// Message types that produce a response payload (request-response pattern).
const REQUEST_RESPONSE_TYPES: &[&str] = &[
    "book_sync_request",
    "search_request",
    "library_manifest_request",
    "library_page_request",
    "library_search_request",
    "loan_request",
    "public_stats_request",  // ADR-022: leaderboard relay sync
    "catalog_delta_request", // ADR-029: delta sync over relay
    "avatar_sync_request",   // ADR-025: avatar + library_name sync over relay
];

/// Response message types (correlation targets, ADR-012).
const RESPONSE_TYPES: &[&str] = &[
    "library_manifest_response",
    "library_page_response",
    "library_search_response",
    "loan_request_response",
    "request_status_response",
    "book_sync_response",
    "public_stats_response",  // ADR-022: leaderboard relay sync
    "catalog_delta_response", // ADR-029: delta sync over relay
    "avatar_sync_response",   // ADR-025: avatar + library_name sync over relay
];

/// Process a single relay message through the existing E2EE pipeline.
///
/// ADR-012 extensions:
/// - If the message is a response with `correlation_id`, resolve the pending request.
/// - If the message is a request with `reply_to_*` fields, compute the response
///   and deposit it in the requester's mailbox.
async fn process_relay_message(
    state: &AppState,
    relay_url: &str,
    crypto_service: &Arc<
        crate::services::crypto_service::CryptoService<
            crate::infrastructure::nonce_store::SqliteNonceStore,
        >,
    >,
    envelope: &crate::crypto::envelope::EncryptedEnvelope,
    known_peers: &[crate::services::crypto_service::PeerInfo],
    peer_models: &[peer::Model],
) -> Result<(), String> {
    let db = state.db();

    // Open the envelope
    let (clear_message, peer_index) = crypto_service
        .open_relayed(envelope, known_peers)
        .map_err(|e| format!("failed to open envelope: {e}"))?;

    let sender_peer = &peer_models[peer_index];
    tracing::info!(
        "Relay poller: Received '{}' from peer {} ({})",
        clear_message.message_type,
        sender_peer.name,
        sender_peer.id
    );

    let age_secs = chrono::Utc::now()
        .timestamp()
        .saturating_sub(clear_message.timestamp);
    let message_type = clear_message.message_type.as_str();
    if age_secs > MAX_TIMESTAMP_DRIFT_SECS
        && !LATE_DELIVERY_TYPES.contains(&message_type)
        && !RESPONSE_TYPES.contains(&message_type)
    {
        tracing::info!(
            "Relay poller: dropped '{message_type}' from peer {}, {age_secs}s old",
            sender_peer.id
        );
        return Ok(());
    }

    // An ex-peer still holds our write token: until the owner restores the
    // pairing it may only leave or move its own mailbox (ADR-072 D4), and be
    // told that it waits once it asked to pair again. The message is acked,
    // so it is not fetched again.
    if !matches!(
        clear_message.message_type.as_str(),
        "peer_disconnect" | "relay_credential_update"
    ) && crate::services::hub_catalog_readers::held_back(db, sender_peer)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!("Relay poller: ended pairing lookup failed: {e}");
            false
        })
    {
        let reply_to = clear_message
            .reply_to_mailbox
            .as_deref()
            .zip(clear_message.reply_to_write_token.as_deref());
        let waiting = if REQUEST_RESPONSE_TYPES.contains(&message_type) {
            crate::api::e2ee::waiting_ex_peer_answer(sender_peer, message_type)
        } else {
            None
        };
        if let (Some((response_type, payload)), Some((mailbox, write_token))) = (waiting, reply_to)
        {
            // Told that it waits, where its request asks. What is stored of
            // its mailbox does not follow a library not let back in.
            let answer = ClearMessage {
                message_type: response_type.to_string(),
                payload,
                timestamp: chrono::Utc::now().timestamp(),
                message_id: uuid::Uuid::new_v4().to_string(),
                correlation_id: clear_message.correlation_id.clone(),
                reply_to_mailbox: None,
                reply_to_write_token: None,
            };
            return RelayTransport::new(Some(crypto_service.clone()))
                .deposit_response(
                    relay_url,
                    mailbox,
                    write_token,
                    &known_peers[peer_index].x25519_public,
                    &answer,
                )
                .await
                .map_err(|e| format!("failed to deposit the answer to a waiting ex-peer: {e}"));
        }
        tracing::warn!(
            "Relay poller: dropped '{}' from peer {} whose pairing was ended",
            clear_message.message_type,
            sender_peer.id
        );
        return Ok(());
    }

    // Handle relay credential updates (peer recreated their mailbox)
    if clear_message.message_type == "relay_credential_update" {
        return handle_credential_update(db, sender_peer, &clear_message).await;
    }

    // ADR-023: Handle public_stats_push (peer beat their personal best).
    // Fire-and-forget: upsert scores in local cache, emit on leaderboard event bus.
    if clear_message.message_type == "public_stats_push" {
        return handle_public_stats_push(state, sender_peer, &clear_message).await;
    }

    // Handle catalog-changed notifications (peer added or removed a book).
    // Fire-and-forget: emit on the catalog event bus so Flutter screens
    // subscribed via `subscribe_catalog_changes()` can trigger a re-sync.
    //
    // ADR-029: the delta attempt is driven Flutter-side via the
    // `try_peer_catalog_delta` FRB binding. Keeping the trigger there rather
    // than spawning inside the poller avoids propagating `Send` bounds into
    // the `process_relay_message` future and keeps a single owner of the
    // "delta then fallback" decision.
    // ADR-025: Handle profile_changed nudge (peer edited avatar / library_name / ...).
    // Flutter drives the pull via `try_peer_avatar_pull(peer_id)` after
    // receiving this event — keeps `try_send_e2ee` non-Send state off the
    // poller task (same rationale as `catalog_changed`, ADR-029).
    if clear_message.message_type == "profile_changed" {
        let changed: Vec<String> = clear_message
            .payload
            .get("changed")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        tracing::info!(
            "Relay poller: profile_changed from peer {} ({}, changed={:?})",
            sender_peer.name,
            sender_peer.id,
            changed
        );
        profile_events::bus().emit(ProfileChangedEvent {
            peer_id: sender_peer.id,
            changed,
        });
        return Ok(());
    }

    if clear_message.message_type == "catalog_changed" {
        let peer_library_uuid = clear_message
            .payload
            .get("library_uuid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        tracing::info!(
            "Relay poller: catalog changed from peer {} ({}, library_uuid={:?})",
            sender_peer.name,
            sender_peer.id,
            peer_library_uuid
        );
        catalog_events::bus().emit(CatalogChangedEvent {
            peer_library_uuid,
            peer_id: sender_peer.id,
            // `delta_applied` is always false at emit time — the Flutter
            // handler calls `try_peer_catalog_delta` and branches on its
            // return value. This field is reserved for a future auto-trigger
            // pathway (see ADR-029 IN11).
            delta_applied: false,
        });
        return Ok(());
    }

    // ADR-012: Check if this is a response with a correlation_id
    if RESPONSE_TYPES.contains(&clear_message.message_type.as_str()) {
        // Opened with the sender's pinned keys, a refusal is the owner's own.
        // A fresh one is acted on at once. An older one only when somebody
        // still waits for it: sealed before the owner accepted us and
        // collected after, it would empty a copy that is valid by now.
        let fresh = age_secs <= MAX_TIMESTAMP_DRIFT_SECS;
        if fresh {
            crate::api::e2ee::forget_catalogue_of_waiting_owner(db, sender_peer, &clear_message)
                .await;
        }

        // Update peer name if the response includes a library_name that
        // differs from what we have locally (relay peers have no other
        // sync path for name changes).
        // The legacy placeholder is never a rename: older versions answer
        // the manifest with the seed of their legacy `libraries` table.
        if let Some(new_name) = clear_message
            .payload
            .get("library_name")
            .and_then(|v| v.as_str())
            .filter(|n| {
                !n.is_empty() && *n != sender_peer.name && *n != LEGACY_PLACEHOLDER_LIBRARY_NAME
            })
        {
            tracing::info!(
                "Relay poller: peer {} renamed '{}' -> '{}'",
                sender_peer.id,
                sender_peer.name,
                new_name
            );
            let _ = peer::Entity::update_many()
                .filter(peer::Column::Id.eq(sender_peer.id))
                .col_expr(
                    peer::Column::Name,
                    sea_orm::sea_query::Expr::value(new_name.to_string()),
                )
                .col_expr(
                    peer::Column::UpdatedAt,
                    sea_orm::sea_query::Expr::value(chrono::Utc::now().to_rfc3339()),
                )
                .exec(db)
                .await;
        }

        if let Some(ref corr_id) = clear_message.correlation_id {
            if state.resolve_relay_request(corr_id, clear_message.payload.clone()) {
                if !fresh {
                    crate::api::e2ee::forget_catalogue_of_waiting_owner(
                        db,
                        sender_peer,
                        &clear_message,
                    )
                    .await;
                }
                tracing::info!(
                    "Relay poller: Resolved correlation {} for '{}'",
                    corr_id,
                    clear_message.message_type
                );
                return Ok(());
            }
            tracing::debug!(
                "Relay poller: No pending listener for correlation {} (message type: {})",
                corr_id,
                clear_message.message_type
            );
        }
        // Response without correlation or without a listener - just ack it
        return Ok(());
    }

    if message_type == "loan_request" && age_secs > LATE_LOAN_REQUEST_SECS {
        return handle_late_loan_request(
            state.db(),
            relay_url,
            crypto_service,
            &clear_message,
            &known_peers[peer_index],
            sender_peer,
        )
        .await;
    }

    // ADR-012: For request-response types with reply_to fields,
    // compute the response and deposit it in the requester's mailbox.
    let has_reply_to =
        clear_message.reply_to_mailbox.is_some() && clear_message.reply_to_write_token.is_some();

    if has_reply_to && REQUEST_RESPONSE_TYPES.contains(&clear_message.message_type.as_str()) {
        return handle_relay_request_response(
            state,
            relay_url,
            crypto_service,
            &clear_message,
            known_peers,
            peer_index,
            sender_peer,
        )
        .await;
    }

    // Standard dispatch (fire-and-forget messages, or request-response without reply_to)
    let our_uuid = state.identity_service.library_uuid().map(|s| s.to_string());
    let response = dispatch_clear_message(
        state,
        crypto_service,
        &clear_message,
        known_peers,
        peer_index,
        sender_peer,
        our_uuid.as_deref(),
    )
    .await;

    if response.status().is_server_error() {
        return Err(format!(
            "handler returned {} for '{}' from peer {}",
            response.status(),
            clear_message.message_type,
            sender_peer.name
        ));
    }

    Ok(())
}

/// Handle a loan request the borrower has stopped waiting for.
///
/// Nobody waits for the synchronous answer any more, so it would be dropped on
/// arrival. A request that waited is therefore never approved automatically: that
/// would lend a book the borrower never hears about. The lender decides, and accepting sends the
/// usual `loan_confirmation`. An automatic refusal travels as a `status_update`,
/// which needs nobody waiting.
async fn handle_late_loan_request(
    db: &sea_orm::DatabaseConnection,
    relay_url: &str,
    crypto_service: &Arc<
        crate::services::crypto_service::CryptoService<
            crate::infrastructure::nonce_store::SqliteNonceStore,
        >,
    >,
    clear_message: &ClearMessage,
    sender_info: &crate::services::crypto_service::PeerInfo,
    sender_peer: &peer::Model,
) -> Result<(), String> {
    let reply_to = clear_message
        .reply_to_mailbox
        .as_deref()
        .zip(clear_message.reply_to_write_token.as_deref());
    if let Some((mailbox, write_token)) = reply_to {
        update_peer_relay_from_reply_to(db, sender_peer.id, relay_url, mailbox, write_token).await;
    }

    let outcome =
        crate::api::e2ee::handle_late_loan_request_for_relay(db, sender_peer, clear_message).await;
    if let Some(error) = outcome.get("error").and_then(|v| v.as_str()) {
        return Err(format!("late loan request not saved: {error}"));
    }
    if outcome.get("status").and_then(|v| v.as_str()) != Some("rejected") {
        return Ok(());
    }

    let Some(requester_request_id) = clear_message
        .payload
        .get("requester_request_id")
        .and_then(|v| v.as_str())
    else {
        return Ok(());
    };
    let target = match reply_to {
        Some((mailbox, write_token)) => Some((relay_url, mailbox, write_token)),
        None => sender_peer
            .relay_url
            .as_deref()
            .zip(sender_peer.mailbox_id.as_deref())
            .zip(sender_peer.relay_write_token.as_deref())
            .map(|((url, mailbox), write_token)| (url, mailbox, write_token)),
    };
    let Some((url, mailbox, write_token)) = target else {
        return Err("no mailbox to report a late refusal to".to_string());
    };

    let refusal = crate::services::e2ee_transport::DirectTransport::build_message(
        "status_update",
        serde_json::json!({ "loan_id": requester_request_id, "status": "rejected" }),
    );
    RelayTransport::new(Some(crypto_service.clone()))
        .deposit_response(
            url,
            mailbox,
            write_token,
            &sender_info.x25519_public,
            &refusal,
        )
        .await
        .map_err(|e| format!("failed to deposit late refusal: {e}"))
}

/// Handle a request-response message that arrived via relay with reply_to fields (ADR-012).
///
/// 1. Compute the response payload using the appropriate handler
/// 2. Seal and deposit the response in the requester's mailbox
async fn handle_relay_request_response(
    state: &AppState,
    relay_url: &str,
    crypto_service: &Arc<
        crate::services::crypto_service::CryptoService<
            crate::infrastructure::nonce_store::SqliteNonceStore,
        >,
    >,
    clear_message: &ClearMessage,
    known_peers: &[crate::services::crypto_service::PeerInfo],
    peer_index: usize,
    sender_peer: &peer::Model,
) -> Result<(), String> {
    let db = state.db();
    let reply_to_mailbox = clear_message.reply_to_mailbox.as_ref().unwrap();
    let reply_to_write_token = clear_message.reply_to_write_token.as_ref().unwrap();

    // Persist the sender's current relay credentials so we can reach them later
    // (e.g. notify the borrower after update_request_status).
    update_peer_relay_from_reply_to(
        db,
        sender_peer.id,
        relay_url,
        reply_to_mailbox,
        reply_to_write_token,
    )
    .await;

    // A library the owner has not accepted yet is told so, in place of the
    // catalogue it asked for.
    let pending_answer =
        crate::api::e2ee::connection_pending_answer(db, sender_peer, &clear_message.message_type)
            .await;
    let withheld = pending_answer.is_some();

    // Determine response type and compute payload
    let (response_type, response_payload) = if let Some(answer) = pending_answer {
        answer
    } else {
        match clear_message.message_type.as_str() {
            "library_manifest_request" => (
                "library_manifest_response",
                crate::api::e2ee::handle_library_manifest_request(
                    db,
                    state.identity_service.library_uuid(),
                )
                .await,
            ),
            "library_page_request" => (
                "library_page_response",
                crate::api::e2ee::handle_library_page_request(db, clear_message).await,
            ),
            "library_search_request" => (
                "library_search_response",
                crate::api::e2ee::handle_library_search_via_relay(db, clear_message).await,
            ),
            "book_sync_request" => {
                let client_hash = clear_message
                    .payload
                    .get("catalog_hash")
                    .and_then(|v| v.as_str());
                (
                    "book_sync_response",
                    crate::api::e2ee::handle_book_sync_request(db, client_hash).await,
                )
            }
            "search_request" => (
                "search_response",
                crate::api::e2ee::handle_search_request(db, clear_message).await,
            ),
            "loan_request" => (
                "loan_request_response",
                crate::api::e2ee::handle_loan_request_for_relay(db, sender_peer, clear_message)
                    .await,
            ),
            "request_status_query" => (
                "request_status_response",
                crate::api::e2ee::handle_request_status_query(db, clear_message).await,
            ),
            // ADR-022: leaderboard relay sync - bundle all four leaderboard stats in one round-trip
            "public_stats_request" => (
                "public_stats_response",
                crate::utils::leaderboard_relay::build_local_stats_bundle(state).await,
            ),
            // ADR-029: delta sync over E2EE relay
            "catalog_delta_request" => (
                "catalog_delta_response",
                crate::api::e2ee::handle_catalog_delta_request(state, clear_message).await,
            ),
            // ADR-025: avatar + library_name sync over E2EE relay
            "avatar_sync_request" => (
                "avatar_sync_response",
                crate::api::e2ee::handle_avatar_sync_request(state, clear_message).await,
            ),
            _ => {
                // For other request-response types, fall back to standard dispatch
                let our_uuid = state.identity_service.library_uuid().map(|s| s.to_string());
                let response = dispatch_clear_message(
                    state,
                    crypto_service,
                    clear_message,
                    known_peers,
                    peer_index,
                    sender_peer,
                    our_uuid.as_deref(),
                )
                .await;
                if response.status().is_server_error() {
                    return Err(format!(
                        "handler returned {} for '{}' from peer {}",
                        response.status(),
                        clear_message.message_type,
                        sender_peer.name
                    ));
                }
                return Ok(());
            }
        }
    };

    // Count relay-based library views (browsing/search) with per-peer cooldown
    if !withheld
        && matches!(
            clear_message.message_type.as_str(),
            "library_manifest_request" | "library_page_request" | "library_search_request"
        )
    {
        count_relay_view(db, sender_peer.id).await;
    }

    // Build response ClearMessage with correlation_id from the original request
    let response_msg = ClearMessage {
        message_type: response_type.to_string(),
        payload: response_payload,
        timestamp: chrono::Utc::now().timestamp(),
        message_id: uuid::Uuid::new_v4().to_string(),
        correlation_id: clear_message.correlation_id.clone(),
        reply_to_mailbox: None,
        reply_to_write_token: None,
    };

    // Deposit encrypted response in requester's mailbox
    let relay = RelayTransport::new(Some(crypto_service.clone()));
    let requester_key = &known_peers[peer_index].x25519_public;
    let mut deposited = relay
        .deposit_response(
            relay_url,
            reply_to_mailbox,
            reply_to_write_token,
            requester_key,
            &response_msg,
        )
        .await;

    let too_large = |deposited: &Result<(), E2eeTransportError>| {
        matches!(
            deposited,
            Err(E2eeTransportError::PeerError(BLOB_TOO_LARGE_STATUS, _))
        )
    };

    // A delta window that does not fit in one relay blob is rebuilt with
    // half the rows until it does. The requester applies what it receives
    // and stores the cursor of the last row covered, and `has_more` tells it
    // the rest is still to come: nothing is skipped.
    if response_type == "catalog_delta_response" {
        let since = clear_message.payload.get("since").and_then(|v| v.as_i64());
        let mut limit = crate::api::e2ee::catalog_delta_request_limit(clear_message);
        while too_large(&deposited) && limit > 1 {
            limit /= 2;
            tracing::info!(
                "Relay poller: delta too large for one relay blob, retrying with {limit} rows for peer {}",
                sender_peer.name
            );
            let smaller_request = ClearMessage {
                payload: serde_json::json!({ "since": since, "limit": limit }),
                ..clear_message.clone()
            };
            let smaller_msg = ClearMessage {
                payload: crate::api::e2ee::handle_catalog_delta_request(state, &smaller_request)
                    .await,
                message_id: uuid::Uuid::new_v4().to_string(),
                ..response_msg.clone()
            };
            deposited = relay
                .deposit_response(
                    relay_url,
                    reply_to_mailbox,
                    reply_to_write_token,
                    requester_key,
                    &smaller_msg,
                )
                .await;
        }
    }

    // A whole catalog that does not fit in one relay blob can never be
    // delivered this way. Answer with a short message instead of nothing, so
    // the requester does not wait for a response that will not come.
    if response_type == "book_sync_response" && too_large(&deposited) {
        tracing::warn!(
            "Relay poller: catalog too large for one relay blob, telling peer {} to keep its cache",
            sender_peer.name
        );
        let fallback_msg = ClearMessage {
            payload: oversized_book_sync_fallback(&response_msg.payload),
            message_id: uuid::Uuid::new_v4().to_string(),
            ..response_msg
        };
        deposited = relay
            .deposit_response(
                relay_url,
                reply_to_mailbox,
                reply_to_write_token,
                requester_key,
                &fallback_msg,
            )
            .await;
    }
    deposited.map_err(|e| format!("failed to deposit relay response: {e}"))?;

    tracing::info!(
        "Relay poller: Deposited '{}' response for peer {} (correlation: {:?})",
        response_type,
        sender_peer.name,
        clear_message.correlation_id
    );

    Ok(())
}

/// Answer to a `book_sync_request` whose full catalog does not fit in one
/// relay blob.
///
/// The requester treats any status other than "unchanged" as a full snapshot
/// and would wipe its cache on an empty book list, so the answer says
/// "unchanged". It carries no `catalog_hash`: the requester must not record a
/// hash for books it never received. The profile fields are kept so a
/// relay-only peer still refreshes the name and avatar.
fn oversized_book_sync_fallback(full_payload: &serde_json::Value) -> serde_json::Value {
    let mut fallback = serde_json::json!({ "status": "unchanged" });
    for key in ["avatar_config", "library_name"] {
        if let Some(value) = full_payload.get(key) {
            fallback[key] = value.clone();
        }
    }
    fallback
}

/// Recreate a relay mailbox on the hub when the existing one has expired or been deleted.
///
/// Creates a new mailbox via the hub API and updates `my_relay_config` in the local database.
/// Peers will learn the new credentials on their next sync: they ask for them
/// over the encrypted endpoint (older versions still serve them on `/api/config`).
pub async fn recreate_mailbox(
    db: &sea_orm::DatabaseConnection,
    relay_url: &str,
    stale_mailbox_uuid: &str,
) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let response = RelayTransport::create_mailbox(&client, relay_url)
        .await
        .map_err(|e| format!("Failed to reach relay hub: {e}"))?;

    if !response.status().is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(format!("Relay hub error: {body}"));
    }

    let result: serde_json::Value = response
        .json()
        .await
        .map_err(|e| format!("Invalid relay response: {e}"))?;

    let mailbox_uuid = result
        .get("uuid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let read_token = result
        .get("read_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let write_token = result
        .get("write_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    if mailbox_uuid.is_empty() || read_token.is_empty() || write_token.is_empty() {
        return Err("Relay hub returned incomplete mailbox data".to_string());
    }

    // Update my_relay_config (replace singleton row) only if it still holds
    // the mailbox that answered 404: a setup (another hub, or a renewal on
    // this one) or a disconnect may have replaced or removed it meanwhile.
    let _relay_write = crate::services::relay_session::relay_config_write_lock()
        .lock()
        .await;
    let still_stale = crate::api::relay::get_my_relay_config(db)
        .await
        .is_some_and(|c| c.mailbox_uuid == stale_mailbox_uuid);
    if !still_stale {
        return Err("Relay config changed during mailbox recreation".to_string());
    }

    let _ = db
        .execute(sea_orm::Statement::from_string(
            db.get_database_backend(),
            "DELETE FROM my_relay_config".to_owned(),
        ))
        .await;

    let config = crate::models::relay_config::ActiveModel {
        id: Set(1),
        relay_url: Set(relay_url.to_string()),
        mailbox_uuid: Set(mailbox_uuid.clone()),
        read_token: Set(read_token),
        write_token: Set(write_token),
        created_at: Set(chrono::Utc::now().to_rfc3339()),
    };

    config
        .insert(db)
        .await
        .map_err(|e| format!("Failed to save relay config: {e}"))?;

    crate::services::relay_session::mark_mailbox_created_this_session();

    tracing::info!("Relay: Mailbox recreated successfully");
    Ok(mailbox_uuid)
}

/// Persist a peer's relay credentials learned from incoming `reply_to_*` fields.
///
/// Called whenever a relay request arrives with `reply_to_mailbox` /
/// `reply_to_write_token` fields. These fields carry the sender's **current**
/// mailbox credentials, so storing them ensures we can reach that peer later
/// (e.g. `update_request_status` notifying the borrower after accept/reject).
///
/// This fixes the unidirectional relay bug: without this update the Mac could
/// silently fail to notify an iPhone whose `relay_write_token` was `None` or stale.
pub async fn update_peer_relay_from_reply_to(
    db: &sea_orm::DatabaseConnection,
    peer_id: i32,
    relay_url: &str,
    reply_to_mailbox: &str,
    reply_to_write_token: &str,
) {
    if reply_to_mailbox.is_empty() || reply_to_write_token.is_empty() {
        return;
    }

    match peer::Entity::find_by_id(peer_id).one(db).await {
        Ok(Some(existing)) => {
            // Skip the write if nothing has changed.
            if existing.mailbox_id.as_deref() == Some(reply_to_mailbox)
                && existing.relay_write_token.as_deref() == Some(reply_to_write_token)
            {
                return;
            }
            let mut active: peer::ActiveModel = existing.into();
            active.relay_url = Set(Some(relay_url.to_string()));
            active.mailbox_id = Set(Some(reply_to_mailbox.to_string()));
            active.relay_write_token = Set(Some(reply_to_write_token.to_string()));
            // ADR-032: fresh reply-to credentials indicate the peer's mailbox
            // is live; clear any stale-token gate we had on them.
            active.relay_write_token_invalid_at = Set(None);
            active.updated_at = Set(chrono::Utc::now().to_rfc3339());
            if let Err(e) = active.update(db).await {
                tracing::warn!(
                    "Relay poller: Failed to update relay credentials for peer {peer_id}: {e}"
                );
            } else {
                tracing::info!(
                    "Relay poller: Updated relay credentials for peer {peer_id} \
                     from reply_to fields (mailbox: {reply_to_mailbox})"
                );
            }
        }
        Ok(None) => {
            // Linked-device peer or unknown id — no peers row to update.
            tracing::info!(
                "Relay poller: peer {peer_id} not found in peers table (linked device?), relay credentials NOT stored"
            );
        }
        Err(e) => {
            tracing::warn!(
                "Relay poller: DB error looking up peer {peer_id} for credential update: {e}"
            );
        }
    }
}

/// Handle a `public_stats_push` fire-and-forget message (ADR-023).
///
/// A peer has beaten their personal best and is pushing their updated stats bundle.
/// Upsert scores in local cache (same logic as ADR-022 Phase 2), then emit a
/// `LeaderboardChangedEvent` so Flutter providers can auto-refresh.
async fn handle_public_stats_push(
    state: &AppState,
    sender_peer: &peer::Model,
    message: &ClearMessage,
) -> Result<(), String> {
    use crate::utils::leaderboard_relay::PublicStatsBundle;

    let bundle: PublicStatsBundle = serde_json::from_value(message.payload.clone())
        .map_err(|e| format!("invalid public_stats_push payload: {e}"))?;

    tracing::info!(
        "Relay poller: public_stats_push from peer {} ({})",
        sender_peer.name,
        sender_peer.id
    );

    // Upsert scores into all game caches (clear_disabled=false for push:
    // the absence of a module in the push just means "no update").
    crate::utils::leaderboard_relay::apply_stats_bundle_to_caches(
        state.db(),
        sender_peer.id,
        &sender_peer.name,
        &bundle,
        false,
        crate::utils::leaderboard_relay::BundleSource::Relay,
    )
    .await;

    // Emit on leaderboard event bus so Flutter providers can auto-refresh
    crate::services::leaderboard_events::bus().emit(
        crate::services::leaderboard_events::LeaderboardChangedEvent {
            peer_id: sender_peer.id,
        },
    );

    Ok(())
}

/// Handle a `relay_credential_update` message from a peer who recreated their mailbox.
///
/// Updates the peer's relay credentials in our database so future relay sends
/// use the correct mailbox UUID and write token.
async fn handle_credential_update(
    db: &sea_orm::DatabaseConnection,
    sender_peer: &peer::Model,
    message: &ClearMessage,
) -> Result<(), String> {
    let payload = &message.payload;
    let new_relay_url = payload
        .get("relay_url")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let new_mailbox_id = payload
        .get("mailbox_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let new_write_token = payload
        .get("write_token")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if new_relay_url.is_empty() || new_mailbox_id.is_empty() || new_write_token.is_empty() {
        return Err("relay_credential_update: incomplete payload".to_string());
    }

    if let Ok(Some(existing)) = peer::Entity::find_by_id(sender_peer.id).one(db).await {
        let mut active: peer::ActiveModel = existing.into();
        active.relay_url = Set(Some(new_relay_url.to_string()));
        active.mailbox_id = Set(Some(new_mailbox_id.to_string()));
        active.relay_write_token = Set(Some(new_write_token.to_string()));
        // ADR-032: peer just broadcast fresh credentials, clear any stale-token gate.
        active.relay_write_token_invalid_at = Set(None);
        active.updated_at = Set(chrono::Utc::now().to_rfc3339());
        active
            .update(db)
            .await
            .map_err(|e| format!("Failed to update peer relay credentials: {e}"))?;
        tracing::info!(
            "Relay: Updated credentials for peer {} (new mailbox: {})",
            sender_peer.name,
            new_mailbox_id
        );
    }

    Ok(())
}

/// Handle a raw (non-E2EE) relay message.
///
/// Currently supports `connection_request`: a new peer sends their info via
/// the relay because they accepted our invite link without WiFi (no direct
/// HTTP handshake possible). We save them as a peer so future E2EE
/// communication can work.
///
/// Security: the message is not encrypted, but it was deposited using
/// our mailbox write_token (shared via the invite link). Anyone with the
/// invite can deposit a connection request - this is by design (the invite
/// is the trust anchor).
async fn handle_raw_relay_message(
    db: &sea_orm::DatabaseConnection,
    bytes: &[u8],
) -> Result<(), String> {
    // Try to parse as JSON
    let json: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("not valid JSON: {e}"))?;

    let msg_type = json.get("type").and_then(|v| v.as_str()).unwrap_or("");

    match msg_type {
        "connection_request" => handle_connection_request(db, &json).await,
        _ => {
            tracing::warn!(
                "Relay poller: Unknown raw message type '{}', discarding",
                msg_type
            );
            // Acknowledge unknown messages to avoid infinite retry
            Ok(())
        }
    }
}

/// Process a `connection_request` raw relay message.
///
/// Creates or updates the sender as a peer with their E2EE keys and relay
/// credentials so that future encrypted communication can work.
async fn handle_connection_request(
    db: &sea_orm::DatabaseConnection,
    json: &serde_json::Value,
) -> Result<(), String> {
    let name = json
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown Library");
    let url = json.get("url").and_then(|v| v.as_str()).unwrap_or("");
    let ed25519_key = json
        .get("ed25519_public_key")
        .and_then(|v| v.as_str())
        .map(String::from);
    let x25519_key = json
        .get("x25519_public_key")
        .and_then(|v| v.as_str())
        .map(String::from);
    let relay_url = json
        .get("relay_url")
        .and_then(|v| v.as_str())
        .map(String::from);
    let mailbox_id = json
        .get("mailbox_id")
        .and_then(|v| v.as_str())
        .map(String::from);
    let relay_write_token = json
        .get("relay_write_token")
        .and_then(|v| v.as_str())
        .map(String::from);
    let library_uuid = json
        .get("library_uuid")
        .and_then(|v| v.as_str())
        .map(String::from);

    // URL may be empty when the sender has no WiFi (relay-only connection).
    // Use a unique placeholder to satisfy the NOT NULL UNIQUE constraint on peers.url.
    // It will be replaced with the real URL on the first direct WiFi sync.
    // A declared address is kept by its origin only (ADR-026); one that may
    // not be contacted is left out and the peer stays reachable by relay.
    let declared_origin = if url.is_empty() {
        None
    } else {
        crate::api::peer::peer_origin(url)
            .inspect_err(|e| {
                tracing::warn!(
                    "Relay poller: connection_request from '{}' declares an unusable address ({e})",
                    name
                );
            })
            .ok()
    };
    let peer_url = declared_origin.unwrap_or_else(|| {
        let unique_part = ed25519_key
            .as_deref()
            .map(String::from)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        format!("relay://{unique_part}")
    });

    let key_exchange_done = ed25519_key.is_some() && x25519_key.is_some();
    let has_relay_creds =
        relay_url.is_some() && mailbox_id.is_some() && relay_write_token.is_some();

    if !has_relay_creds {
        tracing::warn!(
            "Relay poller: connection_request from '{}' has no relay credentials; \
             we will not be able to reach this peer via relay",
            name
        );
    }

    tracing::info!(
        "Relay poller: Received connection_request from '{}' (url: {}, e2ee: {}, relay: {})",
        name,
        peer_url,
        key_exchange_done,
        has_relay_creds
    );

    // Check if peer already exists (by library_uuid first, then ed25519 key, then URL)
    let existing_by_uuid = if let Some(ref uuid) = library_uuid {
        peer::Entity::find()
            .filter(peer::Column::LibraryUuid.eq(uuid.as_str()))
            .one(db)
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    let existing_by_key = if existing_by_uuid.is_none() {
        if let Some(ref key) = ed25519_key {
            peer::Entity::find()
                .filter(peer::Column::PublicKey.eq(key.as_str()))
                .one(db)
                .await
                .ok()
                .flatten()
        } else {
            None
        }
    } else {
        None
    };

    let existing_by_url = if existing_by_key.is_none() && !peer_url.starts_with("relay://") {
        peer::Entity::find()
            .filter(crate::api::peer::stored_under_url(&peer_url))
            .one(db)
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    let existing = existing_by_uuid.or(existing_by_key).or(existing_by_url);

    if let Some(existing_peer) = existing {
        // The message is not authenticated: our write token, which every
        // invitation we shared carries, is enough to deposit it. It may
        // refresh a known peer that presents exactly the keys we hold (a
        // recreated mailbox, a new scan from the mobile network); it never
        // rotates stored keys nor changes a stored uuid, the same rule as
        // the LAN pairing request (ADR-026). A row that never exchanged
        // keys adopts them, as a first exchange does. A message without keys
        // cannot match a row that has some, so it refreshes nothing there.
        let keys_contradict = existing_peer.key_exchange_done
            && (existing_peer.public_key != ed25519_key
                || existing_peer.x25519_public_key != x25519_key);
        let uuid_contradicts = matches!(
            (existing_peer.library_uuid.as_deref(), library_uuid.as_deref()),
            (Some(stored), Some(declared)) if stored != declared
        );
        if keys_contradict || uuid_contradicts {
            tracing::warn!(
                "Relay poller: connection_request for peer {} presented another identity, ignored",
                existing_peer.id
            );
            return Ok(());
        }
        let peer_id = existing_peer.id;
        let adopts_keys = !existing_peer.key_exchange_done && key_exchange_done;
        let mut active: peer::ActiveModel = existing_peer.into();
        active.name = Set(name.to_string());
        if adopts_keys {
            active.public_key = Set(ed25519_key);
            active.x25519_public_key = Set(x25519_key);
            active.key_exchange_done = Set(true);
        }
        if relay_url.is_some() {
            active.relay_url = Set(relay_url);
        }
        if mailbox_id.is_some() {
            active.mailbox_id = Set(mailbox_id);
        }
        if relay_write_token.is_some() {
            active.relay_write_token = Set(relay_write_token);
            // ADR-032: a fresh connection_request means the peer has a live
            // mailbox and sent us new credentials. Clear any stale-token gate.
            active.relay_write_token_invalid_at = Set(None);
        }
        // The uuid of a known peer is left to the signed manifest (ADR-030):
        // this message only cites public values, and ADR-053 approves hub
        // follows by uuid. Its status is left to the owner too: a request
        // anyone holding our write token can deposit never accepts a peer
        // that waits for approval.
        active.last_seen = Set(Some(chrono::Utc::now().to_rfc3339()));
        active.updated_at = Set(chrono::Utc::now().to_rfc3339());
        active
            .update(db)
            .await
            .map_err(|e| format!("Failed to update peer from connection_request: {e}"))?;

        tracing::info!(
            "Relay poller: Updated existing peer {} from connection_request",
            peer_id
        );
    } else {
        // A new peer waits for the owner when connection validation is on,
        // as on the LAN path, and always when the owner ended a pairing with
        // this library, known by its uuid or its signing key: the ex-peer
        // still holds our write token and must not pair itself back in
        // (ADR-072 D4).
        let pairing_ended = crate::services::hub_catalog_readers::pairing_ended(
            db,
            library_uuid.as_deref(),
            ed25519_key.as_deref(),
        )
        .await
        .unwrap_or(true);
        let pending = pairing_ended || crate::api::peer::is_connection_validation_enabled(db).await;
        let connection_status = if pending { "pending" } else { "accepted" };
        let new_peer = peer::ActiveModel {
            name: Set(name.to_string()),
            url: Set(peer_url),
            public_key: Set(ed25519_key),
            x25519_public_key: Set(x25519_key),
            key_exchange_done: Set(key_exchange_done),
            relay_url: Set(relay_url),
            mailbox_id: Set(mailbox_id),
            relay_write_token: Set(relay_write_token),
            library_uuid: Set(library_uuid),
            connection_status: Set(connection_status.to_string()),
            auto_approve: Set(!pending),
            last_seen: Set(Some(chrono::Utc::now().to_rfc3339())),
            created_at: Set(chrono::Utc::now().to_rfc3339()),
            updated_at: Set(chrono::Utc::now().to_rfc3339()),
            ..Default::default()
        };
        peer::Entity::insert(new_peer)
            .exec(db)
            .await
            .map_err(|e| format!("Failed to insert peer from connection_request: {e}"))?;

        tracing::info!(
            "Relay poller: Created new peer '{}' from connection_request (status={})",
            name,
            connection_status
        );
        if pending {
            crate::services::notification_service::emit(
                db,
                crate::domain::CreateNotification {
                    event_type: crate::domain::NotificationEventType::ConnectionRequest,
                    title: name.to_string(),
                    body: None,
                    ref_type: Some("peer".to_string()),
                    ref_id: Some(name.to_string()),
                },
            )
            .await;
        }
    }

    Ok(())
}

/// After recreating our mailbox (or switching hubs), notify our E2EE peers of the new credentials.
///
/// A library still waiting for the owner, or whose pairing the owner ended,
/// is left out: the first gets the credentials once accepted.
///
/// Deposits a `relay_credential_update` message in each peer's relay mailbox.
/// If a peer's mailbox is also expired (404), the notification silently fails
/// and credentials will be exchanged on the next direct sync.
pub async fn notify_peers_of_new_credentials(state: &AppState, relay_url: &str, new_mailbox: &str) {
    let db = state.db();

    let crypto_service = match state.crypto_service() {
        Some(svc) => svc.clone(),
        None => return,
    };

    // Load our fresh relay config (just created)
    let my_config = match get_my_relay_config(db).await {
        Some(c) => c,
        None => return,
    };

    // Load E2EE peers that have relay credentials
    let peers = match peer::Entity::find()
        .filter(peer::Column::KeyExchangeDone.eq(true))
        .all(db)
        .await
    {
        Ok(p) => p,
        Err(_) => return,
    };

    let message = credential_update_message(relay_url, new_mailbox, &my_config.write_token);
    let relay = RelayTransport::new(Some(crypto_service));

    for p in &peers {
        if crate::api::peer::may_receive_relay_credentials(db, p).await {
            deposit_credential_update(&relay, &message, p).await;
        }
    }
}

/// Send our current relay credentials to one peer, sealed, in its own
/// mailbox. The caller has checked that the owner accepted this library.
/// Returns whether they were deposited.
pub(crate) async fn send_credentials_to_peer(state: &AppState, p: &peer::Model) -> bool {
    let Some(crypto_service) = state.crypto_service().cloned() else {
        return false;
    };
    let Some(config) = get_my_relay_config(state.db()).await else {
        return false;
    };
    let message =
        credential_update_message(&config.relay_url, &config.mailbox_uuid, &config.write_token);
    deposit_credential_update(&RelayTransport::new(Some(crypto_service)), &message, p).await
}

/// A `relay_credential_update` message. The read token never goes in it.
fn credential_update_message(relay_url: &str, mailbox_id: &str, write_token: &str) -> ClearMessage {
    ClearMessage {
        message_type: "relay_credential_update".to_string(),
        payload: serde_json::json!({
            "relay_url": relay_url,
            "mailbox_id": mailbox_id,
            "write_token": write_token,
        }),
        timestamp: chrono::Utc::now().timestamp(),
        message_id: uuid::Uuid::new_v4().to_string(),
        correlation_id: None,
        reply_to_mailbox: None,
        reply_to_write_token: None,
    }
}

/// Deposit `message` in the relay mailbox of `p`, sealed for the key pinned
/// on its row. Returns whether it was: a peer without a mailbox or a usable
/// key gets nothing.
async fn deposit_credential_update(
    relay: &RelayTransport,
    message: &ClearMessage,
    p: &peer::Model,
) -> bool {
    let (Some(peer_relay_url), Some(peer_mailbox), Some(peer_write_token)) =
        (&p.relay_url, &p.mailbox_id, &p.relay_write_token)
    else {
        return false;
    };
    let Some(x_arr) = p
        .x25519_public_key
        .as_deref()
        .and_then(|x25519_hex| hex::decode(x25519_hex).ok())
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
    else {
        return false;
    };
    let peer_x25519 = x25519_dalek::PublicKey::from(x_arr);

    match relay
        .send(
            peer_relay_url,
            peer_mailbox,
            peer_write_token,
            &peer_x25519,
            message,
        )
        .await
    {
        Ok(()) => {
            tracing::info!("Relay: Sent our relay credentials to peer {}", p.id);
            true
        }
        Err(E2eeTransportError::PeerError(404, _)) => {
            // Peer's mailbox also expired - credentials will sync later via WiFi
            tracing::info!(
                "Relay: Peer {} mailbox also expired, credential sync deferred",
                p.id
            );
            false
        }
        Err(e) => {
            tracing::warn!(
                "Relay: Failed to send our relay credentials to peer {}: {e}",
                p.id
            );
            false
        }
    }
}

#[cfg(test)]
mod raw_connection_request_tests {
    //! A raw `connection_request` is deposited with our mailbox write token,
    //! which every invitation link we ever shared carries. It may create a
    //! peer (the invitation is the trust anchor for that) and refresh the
    //! relay credentials of a peer that presents exactly the keys we hold;
    //! it may never rotate a known peer's keys or change its uuid.
    use super::handle_connection_request;
    use crate::db;
    use crate::models::peer;
    use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, PaginatorTrait, Set};

    const KEY_A_ED: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const KEY_A_X: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
    const KEY_B_ED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const KEY_B_X: &str = "b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1";
    const UUID_A: &str = "94df3033-4a30-4307-8b82-1c5941474b99";
    const UUID_B: &str = "a5a1150e-d93d-4e0c-a488-6d867d3f8e39";

    async fn setup_db() -> DatabaseConnection {
        db::init_db("sqlite::memory:").await.expect("init db")
    }

    async fn insert_trusted_a(db: &DatabaseConnection) -> i32 {
        let now = chrono::Utc::now().to_rfc3339();
        peer::ActiveModel {
            name: Set("Store app".to_string()),
            url: Set("http://192.168.1.25:8000".to_string()),
            library_uuid: Set(Some(UUID_A.to_string())),
            public_key: Set(Some(KEY_A_ED.to_string())),
            x25519_public_key: Set(Some(KEY_A_X.to_string())),
            key_exchange_done: Set(true),
            relay_url: Set(Some("https://hub.bibliogenius.org".to_string())),
            mailbox_id: Set(Some("mailbox-a".to_string())),
            relay_write_token: Set(Some("token-a".to_string())),
            relay_write_token_invalid_at: Set(Some("2026-10-21T05:00:00Z".to_string())),
            connection_status: Set("accepted".to_string()),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert peer")
        .id
    }

    fn message(
        name: &str,
        library_uuid: Option<&str>,
        keys: (&str, &str),
        mailbox: (&str, &str),
    ) -> serde_json::Value {
        serde_json::json!({
            "type": "connection_request",
            "name": name,
            "url": "",
            "library_uuid": library_uuid,
            "ed25519_public_key": keys.0,
            "x25519_public_key": keys.1,
            "relay_url": "https://hub.bibliogenius.org",
            "mailbox_id": mailbox.0,
            "relay_write_token": mailbox.1,
        })
    }

    async fn peer_by_id(db: &DatabaseConnection, id: i32) -> peer::Model {
        peer::Entity::find_by_id(id)
            .one(db)
            .await
            .expect("find")
            .expect("exists")
    }

    fn message_from(url: &str) -> serde_json::Value {
        let mut json = message(
            "Library B",
            Some(UUID_B),
            (KEY_B_ED, KEY_B_X),
            ("mailbox-b", "token-b"),
        );
        json["url"] = serde_json::Value::String(url.to_string());
        json
    }

    async fn only_peer(db: &DatabaseConnection) -> peer::Model {
        let mut peers = peer::Entity::find().all(db).await.expect("list peers");
        assert_eq!(peers.len(), 1);
        peers.remove(0)
    }

    #[tokio::test]
    async fn a_new_peer_is_stored_under_the_origin_of_its_address() {
        let db = setup_db().await;

        handle_connection_request(&db, &message_from("http://192.168.1.40:8000/a/b?c=d#e"))
            .await
            .expect("handled");

        assert_eq!(only_peer(&db).await.url, "http://192.168.1.40:8000");
    }

    #[tokio::test]
    async fn a_new_peer_whose_address_cannot_be_used_is_kept_as_relay_only() {
        for address in ["http://169.254.169.254/latest", "ftp://192.168.1.40/file"] {
            let db = setup_db().await;

            handle_connection_request(&db, &message_from(address))
                .await
                .expect("handled");

            let stored = only_peer(&db).await;
            assert!(
                stored.url.starts_with("relay://"),
                "{address}: {}",
                stored.url
            );
            assert_eq!(stored.mailbox_id.as_deref(), Some("mailbox-b"));
        }
    }

    #[tokio::test]
    async fn other_keys_under_a_known_uuid_rewrite_nothing() {
        let db = setup_db().await;
        let a = insert_trusted_a(&db).await;

        handle_connection_request(
            &db,
            &message(
                "Attacker",
                Some(UUID_A),
                (KEY_B_ED, KEY_B_X),
                ("mailbox-x", "token-x"),
            ),
        )
        .await
        .expect("handled");

        let stored = peer_by_id(&db, a).await;
        assert_eq!(
            stored.public_key.as_deref(),
            Some(KEY_A_ED),
            "keys never rotate here"
        );
        assert_eq!(stored.x25519_public_key.as_deref(), Some(KEY_A_X));
        assert_eq!(stored.mailbox_id.as_deref(), Some("mailbox-a"));
        assert_eq!(stored.name, "Store app");
        assert_eq!(stored.library_uuid.as_deref(), Some(UUID_A));
        assert_eq!(
            peer::Entity::find().count(&db).await.unwrap(),
            1,
            "no row for a forged identity"
        );
    }

    #[tokio::test]
    async fn a_known_key_with_another_x25519_or_uuid_rewrites_nothing() {
        let db = setup_db().await;
        let a = insert_trusted_a(&db).await;

        handle_connection_request(
            &db,
            &message(
                "Attacker",
                None,
                (KEY_A_ED, KEY_B_X),
                ("mailbox-x", "token-x"),
            ),
        )
        .await
        .expect("handled");
        handle_connection_request(
            &db,
            &message(
                "Attacker",
                Some(UUID_B),
                (KEY_A_ED, KEY_A_X),
                ("mailbox-x", "token-x"),
            ),
        )
        .await
        .expect("handled");

        let stored = peer_by_id(&db, a).await;
        assert_eq!(stored.x25519_public_key.as_deref(), Some(KEY_A_X));
        assert_eq!(stored.library_uuid.as_deref(), Some(UUID_A));
        assert_eq!(stored.mailbox_id.as_deref(), Some("mailbox-a"));
        assert_eq!(stored.name, "Store app");
    }

    #[tokio::test]
    async fn the_same_keys_refresh_the_relay_credentials() {
        // A recreated its mailbox and scanned our QR again from the 4G.
        let db = setup_db().await;
        let a = insert_trusted_a(&db).await;

        handle_connection_request(
            &db,
            &message(
                "Store app, renamed",
                Some(UUID_A),
                (KEY_A_ED, KEY_A_X),
                ("mailbox-new", "token-new"),
            ),
        )
        .await
        .expect("handled");

        let stored = peer_by_id(&db, a).await;
        assert_eq!(stored.mailbox_id.as_deref(), Some("mailbox-new"));
        assert_eq!(stored.relay_write_token.as_deref(), Some("token-new"));
        assert!(
            stored.relay_write_token_invalid_at.is_none(),
            "ADR-032 gate lifted"
        );
        assert_eq!(stored.name, "Store app, renamed");
        assert_eq!(stored.public_key.as_deref(), Some(KEY_A_ED));
    }

    #[tokio::test]
    async fn a_missing_uuid_is_not_filled_on_a_known_peer() {
        let db = setup_db().await;
        let a = insert_trusted_a(&db).await;
        peer::Entity::update_many()
            .col_expr(
                peer::Column::LibraryUuid,
                sea_orm::sea_query::Expr::value(Option::<String>::None),
            )
            .exec(&db)
            .await
            .expect("clear uuid");

        handle_connection_request(
            &db,
            &message(
                "Store app",
                Some(UUID_B),
                (KEY_A_ED, KEY_A_X),
                ("mailbox-a", "token-a"),
            ),
        )
        .await
        .expect("handled");

        assert_eq!(
            peer_by_id(&db, a).await.library_uuid,
            None,
            "uuid waits for ADR-030"
        );
    }

    #[tokio::test]
    async fn an_unknown_library_is_created_as_a_peer() {
        let db = setup_db().await;
        insert_trusted_a(&db).await;

        handle_connection_request(
            &db,
            &message(
                "New friend",
                Some(UUID_B),
                (KEY_B_ED, KEY_B_X),
                ("mailbox-b", "token-b"),
            ),
        )
        .await
        .expect("handled");

        assert_eq!(peer::Entity::find().count(&db).await.unwrap(), 2);
    }

    async fn enable_connection_validation(db: &DatabaseConnection) {
        use sea_orm::ConnectionTrait;
        db.execute_unprepared(
            "INSERT OR REPLACE INTO installation_profile
                (id, profile_type, enabled_modules, created_at, updated_at)
             VALUES (1, 'individual', '[\"connection_validation\"]', '2026-01-01', '2026-01-01')",
        )
        .await
        .expect("profile");
    }

    async fn peer_by_uuid(db: &DatabaseConnection, uuid: &str) -> peer::Model {
        use sea_orm::{ColumnTrait, QueryFilter};
        peer::Entity::find()
            .filter(peer::Column::LibraryUuid.eq(uuid))
            .one(db)
            .await
            .expect("find")
            .expect("exists")
    }

    #[tokio::test]
    async fn a_library_whose_pairing_we_ended_waits_for_the_owner() {
        // The ex-peer still holds our mailbox write token from the
        // invitation: it must not be able to pair itself back in.
        let db = setup_db().await;
        crate::services::hub_catalog_readers::record_pairing_end(&db, Some(UUID_B), None)
            .await
            .unwrap();

        handle_connection_request(
            &db,
            &message(
                "Ex peer",
                Some(UUID_B),
                (KEY_B_ED, KEY_B_X),
                ("mailbox-b", "token-b"),
            ),
        )
        .await
        .expect("handled");

        let stored = peer_by_uuid(&db, UUID_B).await;
        assert_eq!(stored.connection_status, "pending");
        assert!(!stored.auto_approve);
    }

    #[tokio::test]
    async fn an_ex_peer_shouting_its_signing_key_still_waits_for_the_owner() {
        let db = setup_db().await;
        crate::services::hub_catalog_readers::record_pairing_end(&db, Some(UUID_B), Some(KEY_B_ED))
            .await
            .unwrap();
        let shouted = KEY_B_ED.to_uppercase();

        handle_connection_request(
            &db,
            &message(
                "Ex peer",
                None,
                (&shouted, KEY_B_X),
                ("mailbox-b", "token-b"),
            ),
        )
        .await
        .expect("handled");

        use sea_orm::{ColumnTrait, QueryFilter};
        let stored = peer::Entity::find()
            .filter(peer::Column::PublicKey.eq(shouted.as_str()))
            .one(&db)
            .await
            .expect("find")
            .expect("exists");
        assert_eq!(stored.connection_status, "pending");
    }

    #[tokio::test]
    async fn an_ex_peer_leaving_out_its_uuid_still_waits_for_the_owner() {
        // Without its uuid the request is recognised by its signing key.
        let db = setup_db().await;
        crate::services::hub_catalog_readers::record_pairing_end(&db, Some(UUID_B), Some(KEY_B_ED))
            .await
            .unwrap();

        handle_connection_request(
            &db,
            &message(
                "Ex peer",
                None,
                (KEY_B_ED, KEY_B_X),
                ("mailbox-b", "token-b"),
            ),
        )
        .await
        .expect("handled");

        use sea_orm::{ColumnTrait, QueryFilter};
        let stored = peer::Entity::find()
            .filter(peer::Column::PublicKey.eq(KEY_B_ED))
            .one(&db)
            .await
            .expect("find")
            .expect("exists");
        assert_eq!(stored.connection_status, "pending");
        assert!(!stored.auto_approve);
    }

    #[tokio::test]
    async fn connection_validation_holds_a_relay_request_too() {
        let db = setup_db().await;
        enable_connection_validation(&db).await;

        handle_connection_request(
            &db,
            &message(
                "New friend",
                Some(UUID_B),
                (KEY_B_ED, KEY_B_X),
                ("mailbox-b", "token-b"),
            ),
        )
        .await
        .expect("handled");

        assert_eq!(peer_by_uuid(&db, UUID_B).await.connection_status, "pending");
    }

    #[tokio::test]
    async fn without_validation_a_new_relay_peer_is_accepted_as_before() {
        let db = setup_db().await;

        handle_connection_request(
            &db,
            &message(
                "New friend",
                Some(UUID_B),
                (KEY_B_ED, KEY_B_X),
                ("mailbox-b", "token-b"),
            ),
        )
        .await
        .expect("handled");

        let stored = peer_by_uuid(&db, UUID_B).await;
        assert_eq!(stored.connection_status, "accepted");
        assert!(stored.auto_approve);
    }

    #[tokio::test]
    async fn a_relay_request_never_accepts_a_pending_peer() {
        let db = setup_db().await;
        let a = insert_trusted_a(&db).await;
        let mut pending: peer::ActiveModel = peer_by_id(&db, a).await.into();
        pending.connection_status = Set("pending".to_string());
        pending.auto_approve = Set(false);
        pending.update(&db).await.unwrap();

        handle_connection_request(
            &db,
            &message(
                "Store app",
                Some(UUID_A),
                (KEY_A_ED, KEY_A_X),
                ("mailbox-a2", "token-a2"),
            ),
        )
        .await
        .expect("handled");

        let stored = peer_by_id(&db, a).await;
        assert_eq!(stored.connection_status, "pending");
        assert!(!stored.auto_approve);
        // The relay credentials of a peer presenting its keys still refresh.
        assert_eq!(stored.mailbox_id.as_deref(), Some("mailbox-a2"));
    }
}

#[cfg(test)]
mod ended_pairing_dispatch_tests {
    //! Where the refusal of an ex-peer's messages is wired: the relay poller
    //! drops them before any handler, and the E2EE dispatch refuses them.
    use std::sync::Arc;

    use axum::http::StatusCode;
    use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};

    use super::process_relay_message;
    use crate::api::e2ee::{build_known_peers, dispatch_clear_message};
    use crate::crypto::envelope::ClearMessage;
    use crate::crypto::identity::NodeIdentity;
    use crate::infrastructure::AppState;
    use crate::infrastructure::nonce_store::SqliteNonceStore;
    use crate::models::peer;
    use crate::services::crypto_service::{CryptoService, PeerInfo};
    use crate::services::hub_catalog_readers;

    const UUID_P: &str = "a5a1150e-d93d-4e0c-a488-6d867d3f8e39";

    struct Fixture {
        db: DatabaseConnection,
        state: AppState,
        ours: Arc<CryptoService<SqliteNonceStore>>,
        our_x25519: x25519_dalek::PublicKey,
        theirs: CryptoService<SqliteNonceStore>,
        their_ed: String,
        peer_id: i32,
    }

    async fn fixture() -> Fixture {
        let db = crate::db::init_db("sqlite::memory:")
            .await
            .expect("init db");
        let our_identity = NodeIdentity::generate();
        let our_x25519 = our_identity.x25519_public_key();
        let their_identity = NodeIdentity::generate();
        let their_ed = hex::encode(their_identity.verifying_key().to_bytes());
        let their_x = hex::encode(their_identity.x25519_public_key().as_bytes());
        let now = chrono::Utc::now().to_rfc3339();
        let peer_id = peer::ActiveModel {
            name: Set("Peer".to_string()),
            url: Set("relay://peer".to_string()),
            library_uuid: Set(Some(UUID_P.to_string())),
            public_key: Set(Some(their_ed.clone())),
            x25519_public_key: Set(Some(their_x)),
            key_exchange_done: Set(true),
            auto_approve: Set(true),
            connection_status: Set("accepted".to_string()),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert peer")
        .id;
        Fixture {
            state: AppState::new(db.clone()),
            ours: Arc::new(CryptoService::new(
                our_identity,
                SqliteNonceStore::new(db.clone()),
            )),
            our_x25519,
            theirs: CryptoService::new(their_identity, SqliteNonceStore::new(db.clone())),
            their_ed,
            peer_id,
            db,
        }
    }

    fn message(message_type: &str, payload: serde_json::Value) -> ClearMessage {
        ClearMessage {
            message_type: message_type.to_string(),
            payload,
            timestamp: chrono::Utc::now().timestamp(),
            message_id: uuid::Uuid::new_v4().to_string(),
            correlation_id: None,
            reply_to_mailbox: None,
            reply_to_write_token: None,
        }
    }

    async fn known(db: &DatabaseConnection) -> (Vec<PeerInfo>, Vec<peer::Model>) {
        build_known_peers(&peer::Entity::find().all(db).await.expect("peers"))
    }

    /// A response carrying a library name renames the sender's row: what
    /// tells a dropped message from a handled one.
    async fn deliver_rename(f: &Fixture) -> String {
        deliver_name(f, "Renamed").await
    }

    async fn deliver_name(f: &Fixture, name: &str) -> String {
        let envelope = f
            .theirs
            .seal(
                &f.our_x25519,
                &message(
                    "library_manifest_response",
                    serde_json::json!({ "library_name": name }),
                ),
            )
            .expect("seal");
        let (known_peers, models) = known(&f.db).await;
        process_relay_message(
            &f.state,
            "https://hub.bibliogenius.org",
            &f.ours,
            &envelope,
            &known_peers,
            &models,
        )
        .await
        .expect("processed");
        peer::Entity::find_by_id(f.peer_id)
            .one(&f.db)
            .await
            .expect("find")
            .expect("exists")
            .name
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_relay_handles_a_message_from_a_peer() {
        let f = fixture().await;

        assert_eq!(deliver_rename(&f).await, "Renamed");
    }

    /// Peers on a version that still answers the manifest from the legacy
    /// `libraries` table send its hardcoded seed, not their name.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_relay_ignores_the_legacy_placeholder_name() {
        let f = fixture().await;

        assert_eq!(deliver_name(&f, "My Library").await, "Peer");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_relay_drops_a_message_from_an_ex_peer() {
        let f = fixture().await;
        hub_catalog_readers::record_pairing_end(&f.db, Some(UUID_P), Some(&f.their_ed))
            .await
            .unwrap();

        assert_eq!(deliver_rename(&f).await, "Peer");
    }

    async fn dispatch(f: &Fixture, message_type: &str) -> StatusCode {
        let (known_peers, models) = known(&f.db).await;
        dispatch_clear_message(
            &f.state,
            &f.ours,
            &message(message_type, serde_json::json!({})),
            &known_peers,
            0,
            &models[0],
            None,
        )
        .await
        .status()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_dispatch_refuses_an_ex_peer_and_serves_a_peer() {
        let f = fixture().await;
        assert_ne!(
            dispatch(&f, "library_manifest_request").await,
            StatusCode::FORBIDDEN
        );

        hub_catalog_readers::record_pairing_end(&f.db, Some(UUID_P), Some(&f.their_ed))
            .await
            .unwrap();

        assert_eq!(
            dispatch(&f, "library_manifest_request").await,
            StatusCode::FORBIDDEN
        );
    }
}
