//! Peer catalog synchronization and operation push/pull.

use super::*;
use crate::models::{operation_log, peer, peer_book, peer_gamification_stats};
use axum::{
    extract::{Json, Path, State},
    http::StatusCode,
    response::IntoResponse,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    Set,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Upsert peer books cache: stores `added_at` from the owner peer so the
/// "new" badge is consistent across all viewers (no longer derived from
/// the local cache observation time). Returns the number of books in the
/// fresh list.
///
/// `is_full_snapshot` controls the delete-absent pass: when `true` the batch
/// is the peer's complete catalog and rows missing from it are deleted (the
/// owner removed those books). When `false` the batch is only a subset (a
/// single paginated page, or a relay page loop cut short by a timeout), so the
/// upsert is purely additive — deleting absent rows would drain the cache and
/// leave the viewer staring at "no books".
pub(crate) async fn upsert_peer_books_cache(
    db: &DatabaseConnection,
    peer_id: i32,
    node_id: Option<&str>,
    books: Vec<crate::models::Book>,
    is_full_snapshot: bool,
) -> usize {
    let now = chrono::Utc::now().to_rfc3339();
    let count = books.len();

    tracing::info!(
        "upsert_peer_books_cache: peer_id={}, incoming={} books",
        peer_id,
        count,
    );

    // 1. Load existing cached books for this peer
    let mut existing = peer_book::Entity::find()
        .filter(peer_book::Column::PeerId.eq(peer_id))
        .all(db)
        .await
        .unwrap_or_default();

    // Migration: a previous bug in Book.toJson() omitted the id field, causing
    // all cached entries to have remote_book_id=0. When incoming books now carry
    // real IDs, purge the corrupted rows so the fresh upsert replaces them.
    let zero_id_count = existing
        .iter()
        .filter(|e| e.remote_book_id.is_empty())
        .count();
    let incoming_have_real_ids = books
        .iter()
        .any(|b| matches!(&b.id, Some(id) if !id.is_empty()));
    if zero_id_count > 1 && incoming_have_real_ids {
        tracing::info!(
            "upsert_peer_books_cache: peer_id={} - purging {} corrupted entries \
             (remote_book_id=0) from previous toJson bug",
            peer_id,
            zero_id_count,
        );
        let _ = peer_book::Entity::delete_many()
            .filter(peer_book::Column::PeerId.eq(peer_id))
            .filter(peer_book::Column::RemoteBookId.eq(""))
            .exec(db)
            .await;
        existing.retain(|e| !e.remote_book_id.is_empty());
    }

    let existing_map: std::collections::HashMap<String, peer_book::Model> = existing
        .into_iter()
        .map(|e| (e.remote_book_id.clone(), e))
        .collect();

    let mut fresh_ids = std::collections::HashSet::new();

    // Guard: if incoming list is empty but we have cached books, this would
    // wipe the entire cache. Log a warning to help diagnose relay truncation.
    if count == 0 && !existing_map.is_empty() {
        tracing::warn!(
            "upsert_peer_books_cache: peer_id={} - incoming=0 but {} cached books exist, \
             skipping destructive sync (possible relay truncation)",
            peer_id,
            existing_map.len(),
        );
        return 0;
    }

    // 2. Upsert each book
    for mut book in books {
        let remote_id = book.id.unwrap_or_default();
        fresh_ids.insert(remote_id.clone());

        // Store the ISBN punctuation-free. Peers send whatever their own
        // catalogue holds, and a hyphenated value made every equality lookup
        // on this cache miss it: the wishlist join and the "has this book"
        // annotation both compare against plain forms.
        book.isbn = book.isbn.map(|i| crate::utils::isbn::plain(&i));

        if let Some(existing_entry) = existing_map.get(&remote_id) {
            // UPDATE: refresh metadata. `added_at` from the peer overrides any
            // stale local value (the owner is the source of truth).
            let mut active: peer_book::ActiveModel = existing_entry.clone().into();
            active.title = Set(book.title);
            active.isbn = Set(book.isbn);
            active.author = Set(book.author);
            active.cover_url = Set(book.cover_url);
            active.summary = Set(book.summary);
            active.synced_at = Set(now.clone());
            if let Some(nid) = node_id {
                active.node_id = Set(Some(nid.to_string()));
            }
            if book.added_at.is_some() {
                active.added_at = Set(book.added_at);
            }
            // Loan status: owner is authoritative. Missing `owned` means a
            // pre-073 peer or a DTO with the field stripped — fall back to
            // `true` so legacy books stay visible.
            active.owned = Set(book.owned.unwrap_or(true));
            active.available_copies = Set(book.available_copies);
            // Always overwrite: a wish the peer withdrew (or fulfilled)
            // arrives as an absent field and must clear the stale flag.
            active.wanted = Set(book.wanted);
            // notified_at stays unchanged
            let _ = active.update(db).await;
        } else {
            // INSERT: new book (notified_at = NULL - not yet notified)
            let cache = peer_book::ActiveModel {
                peer_id: Set(peer_id),
                remote_book_id: Set(remote_id),
                title: Set(book.title),
                isbn: Set(book.isbn),
                author: Set(book.author),
                cover_url: Set(book.cover_url),
                summary: Set(book.summary),
                synced_at: Set(now.clone()),
                node_id: Set(node_id.map(|s| s.to_string())),
                first_seen_at: Set(None),
                added_at: Set(book.added_at),
                notified_at: Set(None),
                owned: Set(book.owned.unwrap_or(true)),
                available_copies: Set(book.available_copies),
                wanted: Set(book.wanted),
                ..Default::default()
            };
            let _ = peer_book::Entity::insert(cache).exec(db).await;
        }
    }

    // 3. Delete books no longer in the fresh list — ONLY when this batch is a
    // complete snapshot. A partial fetch lists a subset, so pruning everything
    // absent from it would wipe books the peer still owns (cache drain).
    if is_full_snapshot {
        for (remote_id, entry) in &existing_map {
            if !fresh_ids.contains(remote_id) {
                let _ = peer_book::Entity::delete_by_id(entry.id).exec(db).await;
            }
        }
    }

    // 4. Check un-notified books against wishlist + emit "wishlist_match"
    // notification. Uses notified_at IS NULL instead of tracking inserts in
    // memory, so that notification dedup survives notification pruning (TTL/cap).
    // Only books the peer actually owns qualify: a non-owned entry (the peer's
    // own wishlist, or a copy the peer borrowed) is not borrowable, so it stays
    // un-notified and becomes eligible if the peer acquires it later.
    let unnotified = peer_book::Entity::find()
        .filter(peer_book::Column::PeerId.eq(peer_id))
        .filter(peer_book::Column::Owned.eq(true))
        .filter(peer_book::Column::NotifiedAt.is_null())
        .all(db)
        .await
        .unwrap_or_default();

    if !unnotified.is_empty() {
        let new_isbns: Vec<(String, String)> = unnotified
            .iter()
            .filter_map(|pb| {
                pb.isbn
                    .as_ref()
                    .map(|isbn| (isbn.clone(), pb.title.clone()))
            })
            .collect();

        let peer_name = peer::Entity::find_by_id(peer_id)
            .one(db)
            .await
            .ok()
            .flatten()
            .map(|p| p.name)
            .unwrap_or_default();
        let ref_id = peer_id.to_string();

        // Wishlist matches
        if !new_isbns.is_empty() {
            crate::services::notification_service::check_wishlist_matches(
                db, &new_isbns, &peer_name, "peer", &ref_id,
            )
            .await;
        }

        // Mark all un-notified books as notified so they won't trigger again
        for pb in unnotified {
            let mut active: peer_book::ActiveModel = pb.into();
            active.notified_at = Set(Some(now.clone()));
            let _ = active.update(db).await;
        }
    }

    count
}

/// How long the sync that follows a pairing waits for a relayed answer.
/// The peer just answered `/api/config` at its address, so the encrypted
/// request normally goes there directly; the relay is only reached when
/// that direct send is refused, and the plain read below must not wait the
/// full interactive timeout behind it.
const POST_PAIRING_RELAY_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// What a peer answered to an encrypted `book_sync_request`.
pub(crate) struct BookSyncAnswer {
    /// The peer's whole peer-visible catalogue; empty when `unchanged`.
    pub(crate) books: Vec<crate::models::Book>,
    /// The peer's catalogue hash matches the one sent: nothing to store.
    pub(crate) unchanged: bool,
    pub(crate) catalog_hash: Option<String>,
    /// The peer's avatar, as the JSON text stored on the peer row.
    pub(crate) avatar_config: Option<String>,
    pub(crate) library_name: Option<String>,
}

impl BookSyncAnswer {
    pub(crate) fn from_payload(payload: &serde_json::Value) -> Self {
        let unchanged = payload.get("status").and_then(|v| v.as_str()) == Some("unchanged");
        let books = if unchanged {
            Vec::new()
        } else {
            serde_json::from_value(payload.get("books").cloned().unwrap_or(json!([])))
                .unwrap_or_default()
        };
        Self {
            books,
            unchanged,
            catalog_hash: payload
                .get("catalog_hash")
                .and_then(|v| v.as_str().map(|s| s.to_string())),
            avatar_config: payload
                .get("avatar_config")
                .and_then(|v| serde_json::to_string(v).ok())
                .filter(|s| s != "null" && !s.is_empty()),
            library_name: payload
                .get("library_name")
                .and_then(|v| v.as_str().map(|s| s.to_string())),
        }
    }
}

/// The catalogue hash to send with a `book_sync_request`, so the peer can
/// answer the short "unchanged" instead of its whole catalogue.
///
/// The hash stays on the peer row when the cache is emptied (the peer
/// turned library caching off, the stale-cache cleanup ran). Sending it
/// then would get "unchanged" back and leave the cache empty for as long as
/// the peer's catalogue does not move, so it is only sent while the cache
/// holds books for this peer.
pub(crate) async fn catalog_hash_to_send(
    db: &DatabaseConnection,
    peer: &peer::Model,
) -> Option<String> {
    let hash = peer.catalog_hash.clone()?;
    let cached = peer_book::Entity::find()
        .filter(peer_book::Column::PeerId.eq(peer.id))
        .count(db)
        .await
        .unwrap_or(0);
    (cached > 0).then_some(hash)
}

/// Internal sync function for background sync after connect
pub(crate) async fn sync_peer_internal(
    state: &crate::infrastructure::AppState,
    peer_id: i32,
    peer_url: &str,
) -> Result<usize, String> {
    let db = state.db();
    // Validate URL
    validate_url(peer_url).map_err(|e| format!("Invalid peer URL: {}", e))?;

    let client = get_safe_client();

    // First, check peer's config for privacy consent flags
    let config_url = format!("{}/api/config", peer_url);
    let fetched = match client.get(&config_url).send().await {
        Ok(res) if res.status().is_success() => {
            res.json::<crate::api::setup::ConfigResponse>().await.ok()
        }
        _ => None,
    };

    // Another library may answer at this address (ADR-072 rule g): nothing
    // it says is written on the peer row, and no catalog is pulled from the
    // address unless this very sync got a config that concords with the row.
    let Ok(Some(stored_peer)) = peer::Entity::find_by_id(peer_id).one(db).await else {
        return Err("Peer not found".to_string());
    };
    let peer_config = match gate_peer_config(&stored_peer, fetched, ConfigSource::StoredAddress) {
        GatedConfig::Peer(config) => Some(*config),
        GatedConfig::Silent => {
            return Err("Peer did not answer as itself, no plaintext fallback".to_string());
        }
        GatedConfig::OtherLibrary { .. } => {
            return Err("Another library answers at the peer address".to_string());
        }
    };

    // Distinguish "peer explicitly disallows caching" from "peer unreachable"
    let peer_reachable = peer_config.is_some();
    let allows_caching = peer_config
        .as_ref()
        .map(|c| c.allow_library_caching)
        .unwrap_or(true); // assume caching OK when unreachable - preserve cache
    let shares_gamification = peer_config.as_ref().map(|c| c.share_gamification_stats);
    let peer_has_memory_game = peer_config
        .as_ref()
        .map(|c| c.enabled_modules.contains(&"memory_game".to_string()));
    let peer_has_sliding_puzzle = peer_config
        .as_ref()
        .map(|c| c.enabled_modules.contains(&"sliding_puzzle".to_string()));

    // Extract updated name and avatar from peer config
    let peer_library_name = peer_config.as_ref().map(|c| c.library_name.clone());
    let (updated_name, updated_avatar) = if let Some(config) = &peer_config {
        if let Ok(Some(p)) = peer::Entity::find_by_id(peer_id).one(db).await {
            let name = if p.name != config.library_name {
                Some(config.library_name.clone())
            } else {
                None
            };
            let avatar_json = config
                .avatar_config
                .as_ref()
                .map(|v| serde_json::to_string(v).unwrap_or_default());
            let avatar = if avatar_json != p.avatar_config {
                avatar_json
            } else {
                None
            };
            (name, avatar)
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    // Resolve peer display name for memory score upsert
    let display_name = peer_library_name.as_deref().unwrap_or(peer_url);

    if peer_reachable && !allows_caching {
        tracing::info!(
            "Peer {} explicitly disallows library caching, clearing cache",
            peer_url
        );
        // Peer is reachable and explicitly disallows caching - clear cache
        let _ = peer_book::Entity::delete_many()
            .filter(peer_book::Column::PeerId.eq(peer_id))
            .exec(db)
            .await;
        // Still sync gamification stats if available
        sync_peer_gamification_stats(db, peer_id, peer_url, &client, shares_gamification).await;
        // Still sync memory game scores
        crate::modules::memory_game::handlers::sync_peer_memory_scores(
            db,
            peer_id,
            peer_url,
            display_name,
            &client,
            peer_has_memory_game,
        )
        .await;
        // Still sync sliding puzzle scores
        crate::modules::sliding_puzzle::handlers::sync_peer_puzzle_scores(
            db,
            peer_id,
            peer_url,
            display_name,
            &client,
            peer_has_sliding_puzzle,
        )
        .await;
        // Still update last_seen (and name if changed)
        if let Ok(Some(peer)) = crate::models::peer::Entity::find_by_id(peer_id)
            .one(db)
            .await
        {
            let mut active_peer: peer::ActiveModel = peer.into();
            if let Some(ref new_name) = updated_name {
                active_peer.name = Set(new_name.clone());
                tracing::info!("Updated peer {} name to '{}'", peer_id, new_name);
            }
            if let Some(ref avatar) = updated_avatar {
                active_peer.avatar_config = Set(Some(avatar.clone()));
            }
            active_peer.last_seen = Set(Some(chrono::Utc::now().to_rfc3339()));
            active_peer.updated_at = Set(chrono::Utc::now().to_rfc3339());
            let _ = active_peer.update(db).await;
        }
        return Ok(0); // Return 0 books cached
    }

    // The catalogue travels end-to-end encrypted when the peer answers on
    // that lane, as in `sync_peer_by_url`: both sides hold each other's keys
    // as soon as the pairing is done. The peer's public `GET /api/books` is
    // only read when the encrypted lane gave no catalogue (no keys on the
    // row, crypto not ready, a peer that has not registered us yet).
    let request_payload = match catalog_hash_to_send(db, &stored_peer).await {
        Some(hash) => json!({ "catalog_hash": hash }),
        None => json!({}),
    };
    let encrypted = match super::messaging::try_send_e2ee_with_timeout(
        state,
        &stored_peer,
        "book_sync_request",
        request_payload,
        POST_PAIRING_RELAY_WAIT,
    )
    .await
    {
        Ok(Some(Some(response))) => Some(BookSyncAnswer::from_payload(&response.payload)),
        Ok(Some(None)) | Ok(None) => None,
        Err(e) => {
            tracing::info!("Background sync: encrypted lane unavailable for peer {peer_id}: {e}");
            None
        }
    };

    let mut new_catalog_hash: Option<String> = None;
    let count = match encrypted {
        Some(answer) if answer.unchanged => {
            // The cache already holds this catalogue: an upsert of the empty
            // list the answer carries would drain it.
            new_catalog_hash = answer.catalog_hash;
            peer_book::Entity::find()
                .filter(peer_book::Column::PeerId.eq(peer_id))
                .count(db)
                .await
                .unwrap_or(0) as usize
        }
        Some(answer) => {
            new_catalog_hash = answer.catalog_hash;
            // The answer carries the peer's whole catalogue: a full snapshot.
            upsert_peer_books_cache(db, peer_id, None, answer.books, true).await
        }
        None => {
            // Fetch the full peer-visible catalog, wishlist entries included.
            // The E2EE book_sync lane already delivers `owned = false` rows,
            // and pruning them here on every plaintext full snapshot would
            // make the peer's wishlist (the `wanted` flag behind the inverse
            // wishlist marker) flicker in and out of the cache depending on
            // which lane synced last. Non-owned, non-wanted rows (books the
            // peer merely borrowed) are inert: the carousel hides
            // `owned = false` and both wishlist joins ignore them.
            let url = format!("{}/api/books", peer_url);

            let response = client
                .get(&url)
                .send()
                .await
                .map_err(|e| format!("Failed to contact peer: {}", e))?;

            if !response.status().is_success() {
                return Err("Peer returned error".to_string());
            }

            // Parse response
            #[derive(Deserialize)]
            struct BooksResponse {
                books: Vec<crate::models::Book>,
            }

            let data: BooksResponse = response
                .json()
                .await
                .map_err(|_| "Invalid response format".to_string())?;

            // Upsert books cache (preserves first_seen_at for existing
            // entries). `/api/books` returns the peer's full peer-visible
            // catalog, so this is a complete snapshot: prune books the peer
            // no longer lists.
            upsert_peer_books_cache(db, peer_id, None, data.books, true).await
        }
    };

    // Sync gamification stats if both sides have the module enabled
    sync_peer_gamification_stats(db, peer_id, peer_url, &client, shares_gamification).await;

    // Sync memory game scores
    crate::modules::memory_game::handlers::sync_peer_memory_scores(
        db,
        peer_id,
        peer_url,
        display_name,
        &client,
        peer_has_memory_game,
    )
    .await;

    // Sync sliding puzzle scores
    crate::modules::sliding_puzzle::handlers::sync_peer_puzzle_scores(
        db,
        peer_id,
        peer_url,
        display_name,
        &client,
        peer_has_sliding_puzzle,
    )
    .await;

    // Update peer's last_seen (and name if changed)
    if let Ok(Some(peer)) = crate::models::peer::Entity::find_by_id(peer_id)
        .one(db)
        .await
    {
        let mut active_peer: peer::ActiveModel = peer.into();
        if let Some(ref new_name) = updated_name {
            active_peer.name = Set(new_name.clone());
            tracing::info!("Updated peer {} name to '{}'", peer_id, new_name);
        }
        if let Some(ref avatar) = updated_avatar {
            active_peer.avatar_config = Set(Some(avatar.clone()));
        }
        // Same rule as `sync_peer_by_url`: keep the hash the responder sent
        // so its next answer can be the short "unchanged" one.
        if let Some(ref hash) = new_catalog_hash {
            active_peer.catalog_hash = Set(Some(hash.clone()));
            active_peer.last_catalog_sync = Set(Some(chrono::Utc::now().to_rfc3339()));
        }
        active_peer.last_seen = Set(Some(chrono::Utc::now().to_rfc3339()));
        active_peer.updated_at = Set(chrono::Utc::now().to_rfc3339());
        let _ = active_peer.update(db).await;
    }

    tracing::info!(
        "✅ Background sync completed: {} books cached for peer {}",
        count,
        peer_id
    );
    Ok(count)
}

/// Sync gamification stats from a peer.
/// `peer_shares_stats`:
///   - `Some(true)`:  peer confirmed it shares → fetch fresh stats
///   - `Some(false)`: peer confirmed it does NOT share → delete cached stats
///   - `None`:        peer was unreachable (config unknown) → preserve cache, skip sync
pub(crate) async fn sync_peer_gamification_stats(
    db: &DatabaseConnection,
    peer_id: i32,
    peer_url: &str,
    client: &reqwest::Client,
    peer_shares_stats: Option<bool>,
) {
    use crate::models::installation_profile;

    // Check if network_gamification is enabled locally
    let local_enabled = match installation_profile::Entity::find_by_id(1).one(db).await {
        Ok(Some(p)) => {
            let modules: Vec<String> = serde_json::from_str(&p.enabled_modules).unwrap_or_default();
            modules.contains(&"network_gamification".to_string())
        }
        _ => false,
    };

    if !local_enabled {
        return;
    }

    match peer_shares_stats {
        None => {
            // Peer unreachable — preserve cached data
            tracing::debug!(
                "Peer {} config unknown, preserving cached gamification stats",
                peer_url
            );
            return;
        }
        Some(false) => {
            // Peer explicitly does NOT share stats — clean up cache
            let _ = peer_gamification_stats::Entity::delete_many()
                .filter(peer_gamification_stats::Column::PeerId.eq(peer_id))
                .exec(db)
                .await;
            return;
        }
        Some(true) => {} // Peer shares — continue to fetch
    }

    // Fetch peer's public gamification stats
    let stats_url = format!("{}/api/gamification/public-stats", peer_url);
    let stats = match client.get(&stats_url).send().await {
        Ok(res) if res.status().is_success() => {
            match res
                .json::<crate::api::gamification::PublicGamificationStats>()
                .await
            {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("Failed to parse gamification stats from peer: {}", e);
                    return;
                }
            }
        }
        _ => {
            tracing::warn!("Failed to fetch gamification stats from peer {}", peer_url);
            return;
        }
    };

    // The leaderboard shows the stored peer name, never the one in this
    // plain HTTP answer: any library answering at the peer's address could
    // announce another (ADR-072 rule g). The row name itself is refreshed
    // only by answers that pass the identity gate, or by the relay.
    let peer_name = match peer::Entity::find_by_id(peer_id).one(db).await {
        Ok(Some(p)) => p.name,
        _ => return,
    };

    // Upsert: delete old + insert new (same pattern as peer_books)
    let _ = peer_gamification_stats::Entity::delete_many()
        .filter(peer_gamification_stats::Column::PeerId.eq(peer_id))
        .exec(db)
        .await;

    let entry = peer_gamification_stats::ActiveModel {
        peer_id: Set(peer_id),
        library_name: Set(peer_name),
        collector_level: Set(stats.collector.level),
        collector_current: Set(stats.collector.current as i32),
        reader_level: Set(stats.reader.level),
        reader_current: Set(stats.reader.current as i32),
        lender_level: Set(stats.lender.level),
        lender_current: Set(stats.lender.current as i32),
        cataloguer_level: Set(stats.cataloguer.level),
        cataloguer_current: Set(stats.cataloguer.current as i32),
        synced_at: Set(chrono::Utc::now().to_rfc3339()),
        ..Default::default()
    };

    if let Err(e) = peer_gamification_stats::Entity::insert(entry)
        .exec(db)
        .await
    {
        tracing::warn!("Failed to save peer gamification stats: {}", e);
    } else {
        tracing::info!("Gamification stats synced for peer {}", peer_id);
    }
}

#[derive(Deserialize)]
pub struct PushRequest {
    operations: Vec<OperationDto>,
}

#[derive(Serialize, Deserialize)]
pub struct OperationDto {
    entity_type: String,
    entity_id: String,
    operation: String,
    payload: Option<String>,
    created_at: String,
}

pub async fn push_operations(
    State(db): State<DatabaseConnection>,
    Json(payload): Json<PushRequest>,
) -> impl IntoResponse {
    // Simplified: just log them for now, in real app we'd apply them
    for op in payload.operations {
        let log = operation_log::ActiveModel {
            entity_type: Set(op.entity_type),
            entity_id: Set(op.entity_id),
            operation: Set(op.operation),
            payload: Set(op.payload),
            created_at: Set(op.created_at),
            ..Default::default()
        };
        let _ = operation_log::Entity::insert(log).exec(&db).await;
    }
    (
        StatusCode::OK,
        Json(json!({ "message": "Operations received" })),
    )
        .into_response()
}

pub async fn pull_operations(State(db): State<DatabaseConnection>) -> impl IntoResponse {
    let ops = operation_log::Entity::find()
        .all(&db)
        .await
        .unwrap_or(vec![]);
    (StatusCode::OK, Json(ops)).into_response()
}

pub async fn sync_peer(
    State(db): State<DatabaseConnection>,
    Path(peer_id): Path<i32>,
) -> impl IntoResponse {
    // 1. Find peer
    let peer = match peer::Entity::find_by_id(peer_id).one(&db).await {
        Ok(Some(p)) => p,
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Peer not found" })),
            )
                .into_response();
        }
    };

    // Check if peer is approved
    if !is_peer_approved(&db, &peer).await {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Peer connection pending approval" })),
        )
            .into_response();
    }

    // 2. Validate URL and fetch remote books
    if let Err(e) = validate_url(&peer.url) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Invalid peer URL: {}", e) })),
        )
            .into_response();
    }

    let client = get_safe_client();

    // Check peer config for gamification sharing
    let config_url = format!("{}/api/config", peer.url);
    let fetched = match client.get(&config_url).send().await {
        Ok(res) if res.status().is_success() => {
            res.json::<crate::api::setup::ConfigResponse>().await.ok()
        }
        _ => None,
    };
    // Another library may answer at this address (ADR-072 rule g): nothing
    // it says is written on the peer row, and no catalog is pulled from the
    // address unless this very sync got a config that concords with the row.
    let peer_config = match gate_peer_config(&peer, fetched, ConfigSource::StoredAddress) {
        GatedConfig::Peer(config) => Some(*config),
        GatedConfig::Silent => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": "Peer did not answer as itself, no plaintext fallback" })),
            )
                .into_response();
        }
        GatedConfig::OtherLibrary { .. } => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": "Another library answers at the peer address" })),
            )
                .into_response();
        }
    };
    let shares_gamification = peer_config.as_ref().map(|c| c.share_gamification_stats);
    let peer_has_memory_game = peer_config
        .as_ref()
        .map(|c| c.enabled_modules.contains(&"memory_game".to_string()));
    let peer_has_sliding_puzzle = peer_config
        .as_ref()
        .map(|c| c.enabled_modules.contains(&"sliding_puzzle".to_string()));
    let peer_display_name = peer_config
        .as_ref()
        .map(|c| c.library_name.clone())
        .unwrap_or_else(|| peer.name.clone());

    // Backfill a missing library_uuid, only from an answer declaring the
    // row's own ed25519 key. The uuid is what the identity check falls back
    // on for a row without a key, so a plain HTTP answer must not be able to
    // set it there. A uuid the row already has never changes from this
    // answer: a new one arrives through the signed manifest (ADR-030).
    // Validates UUID format to prevent a peer from injecting arbitrary strings.
    let key_concords = peer_config.as_ref().is_some_and(|c| {
        matches!(
            (peer.public_key.as_deref(), c.ed25519_public_key.as_deref()),
            (Some(stored), Some(answered)) if stored.eq_ignore_ascii_case(answered)
        )
    });
    if peer.library_uuid.is_none()
        && key_concords
        && let Some(remote_uuid) = peer_config.as_ref().and_then(|c| c.library_uuid.clone())
    {
        if uuid::Uuid::parse_str(&remote_uuid).is_ok() {
            // Only while still missing: the row was read before the network
            // call, and a uuid set meanwhile by the signed manifest wins.
            let backfill = peer::Entity::update_many()
                .col_expr(
                    peer::Column::LibraryUuid,
                    sea_orm::sea_query::Expr::value(remote_uuid),
                )
                .filter(peer::Column::Id.eq(peer_id))
                .filter(peer::Column::LibraryUuid.is_null())
                .exec(&db)
                .await;
            match backfill {
                Ok(res) if res.rows_affected > 0 => {
                    tracing::info!("Backfilled library_uuid for peer {}", peer_id)
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!("Failed to update library_uuid for peer {}: {}", peer_id, e)
                }
            }
        } else {
            tracing::warn!("Peer {} sent invalid library_uuid, ignoring", peer_id);
        }
    }

    // Full peer-visible catalog, wishlist entries included (see
    // `sync_peer_internal` for why `owned_only` must NOT be passed here).
    let url = format!("{}/api/books", peer.url);

    let res = client.get(&url).send().await;

    match res {
        Ok(response) => {
            if response.status().is_success() {
                // Parse response: { "books": [...] }
                #[derive(Deserialize)]
                struct BooksResponse {
                    books: Vec<crate::models::Book>,
                }

                match response.json::<BooksResponse>().await {
                    Ok(data) => {
                        // Upsert books cache (preserves first_seen_at).
                        // Full `/api/books` catalog → snapshot.
                        let count =
                            upsert_peer_books_cache(&db, peer.id, None, data.books, true).await;

                        // Sync gamification stats
                        sync_peer_gamification_stats(
                            &db,
                            peer.id,
                            &peer.url,
                            &client,
                            shares_gamification,
                        )
                        .await;

                        // Sync memory game scores
                        crate::modules::memory_game::handlers::sync_peer_memory_scores(
                            &db,
                            peer.id,
                            &peer.url,
                            &peer_display_name,
                            &client,
                            peer_has_memory_game,
                        )
                        .await;

                        // Sync sliding puzzle scores
                        crate::modules::sliding_puzzle::handlers::sync_peer_puzzle_scores(
                            &db,
                            peer.id,
                            &peer.url,
                            &peer_display_name,
                            &client,
                            peer_has_sliding_puzzle,
                        )
                        .await;

                        (
                            StatusCode::OK,
                            Json(json!({ "message": "Sync successful", "count": count })),
                        )
                            .into_response()
                    }
                    _ => (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "error": "Invalid response format" })),
                    )
                        .into_response(),
                }
            } else {
                (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": "Peer returned error" })),
                )
                    .into_response()
            }
        }
        Err(_) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "Failed to contact peer" })),
        )
            .into_response(),
    }
}

/// Keeps the peer's relay credentials current at each sync, so that a
/// mailbox it recreated is known before a relayed message fails on it.
/// `config` is what the peer just answered at `address`: an older version
/// still serves its credentials there, the others are asked over the
/// encrypted endpoint.
pub(crate) async fn refresh_relay_credentials_at_sync(
    state: &crate::infrastructure::AppState,
    peer: &peer::Model,
    config: &crate::api::setup::ConfigResponse,
    address: &str,
) {
    let db = state.db();
    let served = (
        config.relay_url.clone(),
        config.mailbox_id.clone(),
        config.relay_write_token.clone(),
    );
    let asked = match (&served, state.crypto_service()) {
        ((Some(_), Some(_), Some(_)), _) | (_, None) => None,
        (_, Some(crypto_service)) => {
            super::messaging::request_relay_credentials(crypto_service, peer, address).await
        }
    };
    let new_relay = match &asked {
        Some((relay_url, mailbox_id, write_token)) => (
            Some(relay_url.as_str()),
            Some(mailbox_id.as_str()),
            Some(write_token.as_str()),
        ),
        None => (
            served.0.as_deref(),
            served.1.as_deref(),
            served.2.as_deref(),
        ),
    };
    let old_relay = (
        peer.relay_url.as_deref(),
        peer.mailbox_id.as_deref(),
        peer.relay_write_token.as_deref(),
    );
    if new_relay != old_relay
        && let (Some(r_url), Some(m_id), Some(w_tok)) = new_relay
        && !r_url.is_empty()
        && !m_id.is_empty()
        && !w_tok.is_empty()
        && let Ok(Some(existing)) = peer::Entity::find_by_id(peer.id).one(db).await
    {
        let mut active: peer::ActiveModel = existing.into();
        active.relay_url = Set(Some(r_url.to_string()));
        active.mailbox_id = Set(Some(m_id.to_string()));
        active.relay_write_token = Set(Some(w_tok.to_string()));
        // ADR-032: fresh credentials from the peer clear any stale-token
        // gate.
        active.relay_write_token_invalid_at = Set(None);
        active.updated_at = Set(chrono::Utc::now().to_rfc3339());
        match active.update(db).await {
            Ok(_) => tracing::info!(
                "Sync: Updated relay credentials for peer {} (mailbox: {})",
                peer.name,
                m_id
            ),
            Err(e) => tracing::warn!(
                "Sync: could not update relay credentials of peer {}: {e}",
                peer.id
            ),
        }
    }
}

/// Where a `/api/config` answer came from, for [`config_may_refresh_peer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConfigSource {
    /// The address stored on the peer row.
    StoredAddress,
    /// Another port on the same host, found by `peer_discovery`.
    PortDiscovery,
}

/// Whether the `/api/config` answer declares the identity the row describes,
/// so the answer may refresh the row (address, relay credentials, name,
/// avatar) and be synced from.
///
/// This compares public values, it does not authenticate the answerer: a
/// host serving a peer's published keys passes. What it rules out is the
/// accidental case, another library answering where a peer is expected.
/// A trusted row is never rewritten from an answer whose identity does not
/// concord with it: the ed25519 key decides when both sides have one, the
/// library uuid otherwise. Two libraries can
/// answer on one host (two apps on one phone, an address reassigned by DHCP),
/// and port discovery once copied the relay mailbox of the wrong one onto a
/// trusted peer, so every relayed message to that peer went to a mailbox it
/// could not read. A row without any identity (a pairing older than the key
/// exchange) has nothing to compare: its stored address keeps working, but
/// a discovered address cannot prove it hosts that peer, so the row is not
/// moved onto it.
pub(crate) fn config_may_refresh_peer(
    peer: &peer::Model,
    config: &crate::api::setup::ConfigResponse,
    source: ConfigSource,
) -> bool {
    // Hex in either case is the same value.
    let compare = |stored: &Option<String>, answered: &Option<String>| match (stored, answered) {
        (Some(a), Some(b)) => Some(a.eq_ignore_ascii_case(b)),
        _ => None,
    };
    let uuid = compare(&peer.library_uuid, &config.library_uuid);
    let key = compare(&peer.public_key, &config.ed25519_public_key);
    // The ed25519 key is the trust anchor when both sides have one: a reset
    // that kept its keys shows a new uuid, which reaches the row only
    // through the signed manifest (ADR-030), never from this answer.
    if let Some(same_key) = key {
        return same_key;
    }
    if let Some(same_uuid) = uuid {
        return same_uuid;
    }
    let row_has_identity = peer.library_uuid.is_some() || peer.public_key.is_some();
    !row_has_identity && source == ConfigSource::StoredAddress
}

/// Whether the answer claims to be the peer under new keys: same library
/// uuid, another ed25519 key (a reinstall that lost its keys). The gate
/// refuses it like any other library. Any LAN host can claim a uuid, so
/// this is only a reason to ask the hub ([`hub_confirms_new_keys`]) before
/// telling the owner to pair again.
///
/// [`hub_confirms_new_keys`]: super::messaging::hub_confirms_new_keys
pub(crate) fn peer_keys_changed(
    peer: &peer::Model,
    config: &crate::api::setup::ConfigResponse,
) -> bool {
    let same_uuid = matches!(
        (peer.library_uuid.as_deref(), config.library_uuid.as_deref()),
        (Some(a), Some(b)) if a.eq_ignore_ascii_case(b)
    );
    let other_key = matches!(
        (peer.public_key.as_deref(), config.ed25519_public_key.as_deref()),
        (Some(a), Some(b)) if !a.eq_ignore_ascii_case(b)
    );
    same_uuid && other_key
}

/// The 502 body of a sync with a peer the hub confirmed has new keys: the
/// app tells the owner to pair it again.
pub(crate) fn peer_keys_changed_error() -> serde_json::Value {
    json!({
        "error": "The peer has new keys, pair it again",
        "code": "peer_keys_changed",
    })
}

/// Outcome of [`gate_peer_config`].
enum GatedConfig {
    /// The peer answered: its config may be applied.
    Peer(Box<crate::api::setup::ConfigResponse>),
    /// Nothing answered.
    Silent,
    /// Another library answered at that address: nothing it says is the
    /// peer's, and no plaintext catalog may be pulled from it either.
    /// `keys_changed` when it is the peer under new keys.
    OtherLibrary { keys_changed: bool },
}

/// Applies [`config_may_refresh_peer`] to a fetched answer, with a warning
/// when another library answered.
fn gate_peer_config(
    peer: &peer::Model,
    config: Option<crate::api::setup::ConfigResponse>,
    source: ConfigSource,
) -> GatedConfig {
    let Some(config) = config else {
        return GatedConfig::Silent;
    };
    if config_may_refresh_peer(peer, &config, source) {
        return GatedConfig::Peer(Box::new(config));
    }
    let keys_changed = peer_keys_changed(peer, &config);
    tracing::warn!(
        "Sync: another library answered for peer {} ({:?}, new keys: {}), ignoring its config",
        peer.id,
        source,
        keys_changed
    );
    GatedConfig::OtherLibrary { keys_changed }
}

// Sync peer by URL (solves ID mismatch between Hub and Backend)
pub async fn sync_peer_by_url(
    State(state): State<crate::infrastructure::AppState>,
    Json(payload): Json<serde_json::Value>,
) -> impl IntoResponse {
    let db = state.db().clone();

    // Extract URL from payload
    let peer_url = match payload.get("url").and_then(|v| v.as_str()) {
        Some(url) => url,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Missing 'url' field" })),
            )
                .into_response();
        }
    };

    // Translate localhost URL to Docker service name if needed
    let docker_url = translate_url_for_docker(peer_url);

    // 1. Find peer by URL
    let peer = match peer::Entity::find()
        .filter(peer::Column::Url.eq(&docker_url))
        .one(&db)
        .await
    {
        Ok(Some(p)) => p,
        _ => {
            // Unknown here: nothing is looked up elsewhere. The hub once
            // listed peers by URL; that route is gone and a local sync must
            // not contact a server (ADR-073).
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("Peer not found with URL: {}", docker_url) })),
            )
                .into_response();
        }
    };

    // 2. Check if peer is approved
    if !is_peer_approved(&db, &peer).await {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Peer connection pending approval" })),
        )
            .into_response();
    }

    // 3. Validate URL
    if let Err(e) = validate_url(&peer.url) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Invalid peer URL: {}", e) })),
        )
            .into_response();
    }

    let client = get_safe_client();

    // 4. Check peer's config for privacy consent flags.
    // Skip the network fetch + port scan if the peer is cached as unreachable --
    // avoids burning 5-10s on timeouts we already know will fail.
    let peer_cached_unreachable = state.is_peer_direct_unreachable(peer.id);

    // The hub confirmed new keys on an earlier sync and nothing has answered
    // as this peer since: if the hub still says so, answer at once rather
    // than wait on the relay. A peer back on its old keys loses the mark.
    if peer_cached_unreachable && state.peer_keys_changed(peer.id) {
        if super::messaging::hub_confirms_new_keys(&db, &peer).await {
            return (StatusCode::BAD_GATEWAY, Json(peer_keys_changed_error())).into_response();
        }
        state.clear_peer_keys_changed(peer.id);
    }

    // Set when another library answers where this peer is expected: the
    // direct lane and the plaintext fallback are then off for this sync.
    let mut address_is_another_library = false;
    // Set when that library claims to be this peer under new keys.
    let mut claims_new_keys = false;
    let mut peer_config = if peer_cached_unreachable {
        tracing::debug!(
            "Sync: Skipping config fetch for peer {} (cached unreachable)",
            peer.name,
        );
        None
    } else {
        let config_url = format!("{}/api/config", peer.url);
        let fetched = match client.get(&config_url).send().await {
            Ok(res) if res.status().is_success() => {
                res.json::<crate::api::setup::ConfigResponse>().await.ok()
            }
            _ => None,
        };
        match gate_peer_config(&peer, fetched, ConfigSource::StoredAddress) {
            GatedConfig::Peer(config) => {
                state.clear_peer_keys_changed(peer.id);
                Some(*config)
            }
            GatedConfig::Silent => None,
            GatedConfig::OtherLibrary { keys_changed } => {
                address_is_another_library = true;
                claims_new_keys = keys_changed;
                None
            }
        }
    };

    // 4b. If config fetch failed, the peer may have restarted on a different port.
    // Try scanning ports 8000-8010 on the same host.
    // (Skip when peer is cached unreachable -- port scan would also timeout.)
    // A discovered address is only adopted when the library answering there
    // is this peer; another library on the same host is ignored entirely.
    // Skipped when the stored address already answered under this peer's
    // uuid with other keys: the scan would only delay the answer.
    let effective_url = if peer_config.is_none() && !peer_cached_unreachable && !claims_new_keys {
        match crate::utils::peer_discovery::try_discover_peer_port(&peer.url, &client).await {
            Some(new_url) => {
                // Retry config fetch with discovered URL
                let retry_url = format!("{}/api/config", new_url);
                let fetched = match client.get(&retry_url).send().await {
                    Ok(res) if res.status().is_success() => {
                        res.json::<crate::api::setup::ConfigResponse>().await.ok()
                    }
                    _ => None,
                };
                match gate_peer_config(&peer, fetched, ConfigSource::PortDiscovery) {
                    GatedConfig::Peer(config) => {
                        state.clear_peer_keys_changed(peer.id);
                        peer_config = Some(*config);
                        new_url
                    }
                    GatedConfig::Silent => peer.url.clone(),
                    GatedConfig::OtherLibrary { keys_changed } => {
                        claims_new_keys |= keys_changed;
                        peer.url.clone()
                    }
                }
            }
            None => peer.url.clone(),
        }
    } else {
        peer.url.clone()
    };

    if address_is_another_library {
        // The stored address is not this peer's for now: the direct lane
        // would hand the envelope to the wrong library, so only the relay
        // is tried, and the plaintext fallback below stays off.
        state.mark_peer_direct_failed(peer.id);
    }

    // A library claiming to be this peer under new keys: when the hub, which
    // only the peer can update when its mailbox is on our hub (see
    // `hub_confirms_new_keys`), publishes new keys too, the pairing is dead
    // (the relay would encrypt for keys the peer no longer holds) and the
    // owner must pair again. Otherwise the claim alone changes nothing.
    if claims_new_keys && super::messaging::hub_confirms_new_keys(&db, &peer).await {
        tracing::warn!(
            "Sync: the hub confirms peer {} has new keys, it must be paired again",
            peer.id
        );
        if let Some(pinned) = peer.x25519_public_key.as_deref() {
            state.mark_peer_keys_changed(peer.id, pinned);
        }
        return (StatusCode::BAD_GATEWAY, Json(peer_keys_changed_error())).into_response();
    }

    // Distinguish "peer explicitly disallows caching" from "peer unreachable"
    // When peer_config is None (unreachable on 5G), preserve cache and try E2EE/relay
    let peer_reachable = peer_config.is_some();
    let allows_caching = peer_config
        .as_ref()
        .map(|c| c.allow_library_caching)
        .unwrap_or(true); // assume caching OK when unreachable - preserve cache
    let shares_gamification = peer_config.as_ref().map(|c| c.share_gamification_stats);
    let peer_has_memory_game_url = peer_config
        .as_ref()
        .map(|c| c.enabled_modules.contains(&"memory_game".to_string()));
    let peer_has_sliding_puzzle_url = peer_config
        .as_ref()
        .map(|c| c.enabled_modules.contains(&"sliding_puzzle".to_string()));
    let peer_display_name_url = peer_config
        .as_ref()
        .map(|c| c.library_name.clone())
        .unwrap_or_else(|| peer.name.clone());

    // Extract updated name from peer config (if changed)
    let updated_name = peer_config
        .as_ref()
        .filter(|c| c.library_name != peer.name)
        .map(|c| c.library_name.clone());

    // Extract updated avatar config from peer config (if changed)
    let updated_avatar = peer_config.as_ref().and_then(|c| {
        let new_json = c
            .avatar_config
            .as_ref()
            .map(|v| serde_json::to_string(v).unwrap_or_default());
        tracing::info!(
            "Sync avatar check for peer {}: remote={:?}, stored={:?}",
            peer.name,
            new_json.as_deref().map(|s| &s[..s.len().min(50)]),
            peer.avatar_config.as_deref().map(|s| &s[..s.len().min(50)]),
        );
        if new_json != peer.avatar_config {
            new_json
        } else {
            None
        }
    });

    // Refresh relay credentials if they changed
    if let Some(ref config) = peer_config {
        let served_in_config = config.relay_url.is_some()
            && config.mailbox_id.is_some()
            && config.relay_write_token.is_some();
        if served_in_config {
            refresh_relay_credentials_at_sync(&state, &peer, config, &effective_url).await;
        } else {
            // The peer has to be asked: not on the path of this sync, whose
            // answer the app awaits and which does not need the result.
            let (state, peer, config, address) = (
                state.clone(),
                peer.clone(),
                config.clone(),
                effective_url.clone(),
            );
            tokio::spawn(async move {
                refresh_relay_credentials_at_sync(&state, &peer, &config, &address).await;
            });
        }
    }

    if peer_reachable && !allows_caching {
        // Peer is reachable and explicitly disallows caching - clear cache
        let _ = peer_book::Entity::delete_many()
            .filter(peer_book::Column::PeerId.eq(peer.id))
            .exec(&db)
            .await;
        // Peer doesn't allow caching - still sync gamification stats
        sync_peer_gamification_stats(&db, peer.id, &effective_url, &client, shares_gamification)
            .await;
        // Still sync memory game scores
        crate::modules::memory_game::handlers::sync_peer_memory_scores(
            &db,
            peer.id,
            &effective_url,
            &peer_display_name_url,
            &client,
            peer_has_memory_game_url,
        )
        .await;
        // Still sync sliding puzzle scores
        crate::modules::sliding_puzzle::handlers::sync_peer_puzzle_scores(
            &db,
            peer.id,
            &effective_url,
            &peer_display_name_url,
            &client,
            peer_has_sliding_puzzle_url,
        )
        .await;

        let peer_id = peer.id;
        let url_changed = effective_url != peer.url;
        // Re-read peer from DB to avoid overwriting concurrent changes
        if let Ok(Some(fresh_peer)) = peer::Entity::find_by_id(peer_id).one(&db).await {
            let mut active_peer: peer::ActiveModel = fresh_peer.into();
            if url_changed {
                active_peer.url = Set(effective_url);
                tracing::info!("Port discovery: persisted new URL for peer {}", peer_id);
            }
            if let Some(ref new_name) = updated_name {
                active_peer.name = Set(new_name.clone());
                tracing::info!("Updated peer {} name to '{}'", peer_id, new_name);
            }
            if let Some(ref avatar) = updated_avatar {
                active_peer.avatar_config = Set(Some(avatar.clone()));
            }
            active_peer.last_seen = Set(Some(chrono::Utc::now().to_rfc3339()));
            active_peer.updated_at = Set(chrono::Utc::now().to_rfc3339());
            if let Err(e) = active_peer.update(&db).await {
                tracing::warn!("Sync: could not update peer {}: {e}", peer_id);
            }
        }

        return (
            StatusCode::OK,
            Json(json!({
                "message": "Peer does not allow library caching",
                "count": 0,
                "peer_id": peer_id,
                "caching_allowed": false
            })),
        )
            .into_response();
    }

    // 4. Fetch remote books — try E2EE first, then plaintext fallback
    // When the peer is unreachable via direct HTTP (e.g. on 5G), avatar_config and
    // library_name are also piggy-backed on the E2EE response as a fallback.
    //
    // Diff-based: send the catalog_hash we cached on the peer row last time.
    // The responder (handle_book_sync_request) returns a tiny "unchanged"
    // payload when its current hash matches, saving the ~95 KB book list on
    // every uneventful poll.
    let mut e2ee_avatar: Option<String> = None;
    let mut e2ee_library_name: Option<String> = None;
    let mut sync_unchanged: bool = false;
    let mut new_catalog_hash: Option<String> = None;
    let cached_catalog_hash = catalog_hash_to_send(&db, &peer).await;
    let request_payload = match cached_catalog_hash.as_deref() {
        Some(h) => json!({ "catalog_hash": h }),
        None => json!({}),
    };
    let books: Vec<crate::models::Book> =
        match try_send_e2ee(&state, &peer, "book_sync_request", request_payload).await {
            Ok(Some(Some(response_msg))) => {
                if crate::api::e2ee::is_connection_pending(&response_msg) {
                    return crate::api::e2ee::connection_pending_response();
                }
                let answer = BookSyncAnswer::from_payload(&response_msg.payload);
                // Avatar and library name for relay-only sync (5G fallback)
                e2ee_avatar = answer.avatar_config;
                e2ee_library_name = answer.library_name;
                new_catalog_hash = answer.catalog_hash;
                // Catalog unchanged: keep the previous local cache entries
                // intact and skip the (now redundant) upsert.
                sync_unchanged = answer.unchanged;
                answer.books
            }
            Ok(Some(None)) => {
                // E2EE sent but no response body (unexpected for sync)
                vec![]
            }
            Ok(None) | Err(_) if peer_config.is_none() => {
                // No plaintext fallback unless this very sync got a
                // concordant /api/config from the address: another library
                // may answer there (detected now, or detected on the previous
                // sync and hidden behind the direct-unreachable cache).
                let error = if address_is_another_library {
                    "Another library answers at the peer address"
                } else {
                    "Peer did not answer as itself, no plaintext fallback"
                };
                return (StatusCode::BAD_GATEWAY, Json(json!({ "error": error }))).into_response();
            }
            Ok(None) | Err(_) => {
                // Fallback to plaintext. Full peer-visible catalog, wishlist
                // entries included, matching the E2EE branch above (see
                // `sync_peer_internal` for the lane-consistency rationale).
                let url = format!("{}/api/books", effective_url);
                match client.get(&url).send().await {
                    Ok(response) if response.status().is_success() => {
                        #[derive(Deserialize)]
                        struct BooksResponse {
                            books: Vec<crate::models::Book>,
                        }
                        response
                            .json::<BooksResponse>()
                            .await
                            .map(|d| d.books)
                            .unwrap_or_default()
                    }
                    Ok(_) => {
                        return (
                            StatusCode::BAD_GATEWAY,
                            Json(json!({ "error": "Peer returned error" })),
                        )
                            .into_response();
                    }
                    Err(_) => {
                        return (
                            StatusCode::BAD_GATEWAY,
                            Json(json!({ "error": "Failed to contact peer" })),
                        )
                            .into_response();
                    }
                }
            }
        };

    // 5. Upsert books cache (preserves first_seen_at).
    // Skip when the responder reported "unchanged": the cache already has
    // the correct entries from the previous successful sync, and re-running
    // the upsert with an empty `books` would mistakenly delete them.
    let count = if sync_unchanged {
        crate::models::peer_book::Entity::find()
            .filter(crate::models::peer_book::Column::PeerId.eq(peer.id))
            .count(&db)
            .await
            .unwrap_or(0) as usize
    } else {
        // The E2EE book_sync response carries the peer's whole catalog in one
        // payload (or "unchanged", handled above), so this is a full snapshot.
        upsert_peer_books_cache(&db, peer.id, None, books, true).await
    };

    // 6. Sync gamification stats
    sync_peer_gamification_stats(&db, peer.id, &effective_url, &client, shares_gamification).await;

    // 6b. Sync memory game scores
    crate::modules::memory_game::handlers::sync_peer_memory_scores(
        &db,
        peer.id,
        &effective_url,
        &peer_display_name_url,
        &client,
        peer_has_memory_game_url,
    )
    .await;

    // 6c. Sync sliding puzzle scores
    crate::modules::sliding_puzzle::handlers::sync_peer_puzzle_scores(
        &db,
        peer.id,
        &effective_url,
        &peer_display_name_url,
        &client,
        peer_has_sliding_puzzle_url,
    )
    .await;

    // 7. Update peer's last_seen (and name/URL/avatar if changed)
    // Re-read the peer from DB to avoid overwriting concurrent changes
    // (the `peer` variable was loaded at the start of this function and is stale).
    let peer_id = peer.id;
    let url_changed = effective_url != peer.url;
    // Fall back to E2EE-sourced metadata when peer was unreachable via direct HTTP (5G)
    let final_updated_name = updated_name.or_else(|| e2ee_library_name.filter(|n| n != &peer.name));
    let final_updated_avatar = updated_avatar
        .or_else(|| e2ee_avatar.filter(|a| Some(a.as_str()) != peer.avatar_config.as_deref()));
    if let Ok(Some(fresh_peer)) = peer::Entity::find_by_id(peer_id).one(&db).await {
        let mut active_peer: peer::ActiveModel = fresh_peer.into();
        if url_changed {
            active_peer.url = Set(effective_url);
            tracing::info!("Port discovery: persisted new URL for peer {}", peer_id);
        }
        if let Some(ref new_name) = final_updated_name {
            active_peer.name = Set(new_name.clone());
            tracing::info!("Updated peer {} name to '{}'", peer_id, new_name);
        }
        if let Some(ref avatar) = final_updated_avatar {
            active_peer.avatar_config = Set(Some(avatar.clone()));
        }
        // Persist the catalog hash returned by the responder so the next
        // book_sync_request can short-circuit to "unchanged" when the peer
        // catalog is still the same. Only update when we actually got a
        // hash back (avoid clobbering with None on transport errors).
        if let Some(ref hash) = new_catalog_hash {
            active_peer.catalog_hash = Set(Some(hash.clone()));
            active_peer.last_catalog_sync = Set(Some(chrono::Utc::now().to_rfc3339()));
        }
        active_peer.last_seen = Set(Some(chrono::Utc::now().to_rfc3339()));
        active_peer.updated_at = Set(chrono::Utc::now().to_rfc3339());
        if let Err(e) = active_peer.update(&db).await {
            tracing::warn!("Sync: could not update peer {}: {e}", peer_id);
        }
    }

    (
        StatusCode::OK,
        Json(json!({ "message": "Sync successful", "count": count, "peer_id": peer_id })),
    )
        .into_response()
}

#[cfg(test)]
mod added_at_tests {
    use super::*;
    use crate::db;
    use crate::models::{peer, peer_book};
    use sea_orm::Set;

    async fn setup() -> DatabaseConnection {
        db::init_db("sqlite::memory:").await.expect("init db")
    }

    async fn insert_peer(db: &DatabaseConnection) -> i32 {
        let now = chrono::Utc::now().to_rfc3339();
        let p = peer::ActiveModel {
            name: Set("test-peer".to_string()),
            url: Set("http://test-peer.local:8080".to_string()),
            last_seen: Set(Some(now.clone())),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        };
        peer::Entity::insert(p)
            .exec(db)
            .await
            .unwrap()
            .last_insert_id
    }

    async fn insert_peer_book(
        db: &DatabaseConnection,
        peer_id: i32,
        remote_book_id: &str,
        title: &str,
        added_at: Option<&str>,
    ) {
        let now = chrono::Utc::now().to_rfc3339();
        let pb = peer_book::ActiveModel {
            peer_id: Set(peer_id),
            remote_book_id: Set(remote_book_id.to_string()),
            title: Set(title.to_string()),
            isbn: Set(None),
            author: Set(None),
            cover_url: Set(None),
            summary: Set(None),
            synced_at: Set(now),
            node_id: Set(None),
            first_seen_at: Set(None),
            added_at: Set(added_at.map(|s| s.to_string())),
            notified_at: Set(None),
            owned: Set(true),
            available_copies: Set(None),
            ..Default::default()
        };
        peer_book::Entity::insert(pb).exec(db).await.unwrap();
    }

    async fn set_catalog_hash(db: &DatabaseConnection, peer_id: i32, hash: &str) -> peer::Model {
        let row = peer::Entity::find_by_id(peer_id)
            .one(db)
            .await
            .unwrap()
            .expect("peer row");
        let mut active: peer::ActiveModel = row.into();
        active.catalog_hash = Set(Some(hash.to_string()));
        active.update(db).await.unwrap()
    }

    /// A hash kept on the row while the cache was emptied (the peer turned
    /// caching off then on, or the stale-cache cleanup ran) must not be
    /// sent: the peer would answer "unchanged" and the cache would stay
    /// empty for as long as its catalogue does not move.
    #[tokio::test]
    async fn the_catalog_hash_is_not_sent_when_the_cache_is_empty() {
        let db = setup().await;
        let peer_id = insert_peer(&db).await;
        let peer = set_catalog_hash(&db, peer_id, "abc123").await;

        assert_eq!(catalog_hash_to_send(&db, &peer).await, None);
    }

    #[tokio::test]
    async fn the_catalog_hash_is_sent_when_the_cache_holds_books() {
        let db = setup().await;
        let peer_id = insert_peer(&db).await;
        let peer = set_catalog_hash(&db, peer_id, "abc123").await;
        insert_peer_book(&db, peer_id, "42", "Martin Eden", None).await;

        assert_eq!(
            catalog_hash_to_send(&db, &peer).await.as_deref(),
            Some("abc123")
        );
    }

    #[tokio::test]
    async fn no_catalog_hash_is_sent_before_a_first_sync() {
        let db = setup().await;
        let peer_id = insert_peer(&db).await;
        insert_peer_book(&db, peer_id, "42", "Martin Eden", None).await;
        let peer = peer::Entity::find_by_id(peer_id)
            .one(&db)
            .await
            .unwrap()
            .expect("peer row");

        assert_eq!(catalog_hash_to_send(&db, &peer).await, None);
    }

    /// peer_book::Model → Book mapping must put remote_book_id into Book.id
    /// and propagate `added_at` (the owner's `books.created_at`) so cached
    /// and live responses agree on both id space and the "new" badge.
    #[tokio::test]
    async fn from_peer_book_uses_remote_id_and_added_at() {
        let pb = peer_book::Model {
            id: 999, // local row PK — must NOT be exposed as Book.id
            peer_id: 1,
            remote_book_id: "42".to_string(),
            title: "Le Livre".to_string(),
            isbn: Some("978".to_string()),
            author: Some("X".to_string()),
            cover_url: None,
            summary: None,
            synced_at: "2026-04-13T00:00:00Z".to_string(),
            node_id: None,
            first_seen_at: None,
            added_at: Some("2026-04-13T08:00:00Z".to_string()),
            notified_at: None,
            owned: true,
            available_copies: Some(2),
            wanted: None,
        };
        let book: crate::models::Book = pb.into();
        assert_eq!(
            book.id,
            Some("42".to_string()),
            "Book.id must be remote_book_id, not peer_book.id"
        );
        assert_eq!(book.added_at.as_deref(), Some("2026-04-13T08:00:00Z"));
        assert_eq!(book.title, "Le Livre");
        assert_eq!(book.owned, Some(true));
        assert_eq!(book.available_copies, Some(2));
    }

    /// Peers send whatever their own catalogue holds, punctuation included.
    /// The cache stores the plain form, because every equality lookup on it
    /// compares against plain forms: a hyphenated row was invisible to the
    /// wishlist join and to the contact "has this book" annotation, so the
    /// borrow offer simply never appeared and said nothing about why.
    #[tokio::test]
    async fn upsert_peer_books_cache_stores_plain_isbns() {
        let db = setup().await;
        let peer_id = insert_peer(&db).await;

        let books = vec![crate::models::Book {
            id: Some("20".to_string()),
            title: "Rust in Action".to_string(),
            isbn: Some("978-1-61729-455-6".to_string()),
            owned: Some(true),
            ..Default::default()
        }];
        upsert_peer_books_cache(&db, peer_id, None, books, true).await;

        let row = peer_book::Entity::find()
            .filter(peer_book::Column::PeerId.eq(peer_id))
            .one(&db)
            .await
            .unwrap()
            .expect("the book was cached");
        assert_eq!(row.isbn.as_deref(), Some("9781617294556"));
    }

    /// Loan status from the owner (owned=false, available_copies=Some(0))
    /// must round-trip through the cache so the peer-lib carousel can hide
    /// non-requestable books without re-querying the peer.
    #[tokio::test]
    async fn upsert_peer_books_cache_persists_loan_status() {
        let db = setup().await;
        let peer_id = insert_peer(&db).await;

        let books = vec![
            crate::models::Book {
                id: Some("10".to_string()),
                title: "Borrowed by peer".to_string(),
                owned: Some(false),
                available_copies: Some(1),
                ..Default::default()
            },
            crate::models::Book {
                id: Some("11".to_string()),
                title: "All copies on loan".to_string(),
                owned: Some(true),
                available_copies: Some(0),
                ..Default::default()
            },
            crate::models::Book {
                id: Some("12".to_string()),
                title: "Available".to_string(),
                owned: Some(true),
                available_copies: Some(2),
                ..Default::default()
            },
        ];
        upsert_peer_books_cache(&db, peer_id, None, books, true).await;

        let fetch = |remote_id: String| {
            let db = db.clone();
            async move {
                peer_book::Entity::find()
                    .filter(peer_book::Column::PeerId.eq(peer_id))
                    .filter(peer_book::Column::RemoteBookId.eq(remote_id))
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let borrowed = fetch("10".to_string()).await;
        let fully_lent = fetch("11".to_string()).await;
        let available = fetch("12".to_string()).await;

        assert!(
            !borrowed.owned,
            "peer-borrowed book must persist owned=false"
        );
        assert_eq!(borrowed.available_copies, Some(1));
        assert!(fully_lent.owned);
        assert_eq!(
            fully_lent.available_copies,
            Some(0),
            "available_copies=0 must round-trip so the carousel filter can drop fully-lent books",
        );
        assert!(available.owned);
        assert_eq!(available.available_copies, Some(2));

        // UPDATE path: a later sync marks the available book as fully lent.
        let updated = vec![crate::models::Book {
            id: Some("12".to_string()),
            title: "Available".to_string(),
            owned: Some(true),
            available_copies: Some(0),
            ..Default::default()
        }];
        upsert_peer_books_cache(&db, peer_id, None, updated, true).await;
        let refreshed = fetch("12".to_string()).await;
        assert_eq!(
            refreshed.available_copies,
            Some(0),
            "update must refresh available_copies to reflect the current loan state",
        );
    }

    /// The peer's wishlist flag must round-trip through the cache on
    /// insert, and a later sync WITHOUT the flag (wish withdrawn or
    /// fulfilled, or a build predating the field) must clear it: keeping a
    /// stale `wanted = true` would show a "wanted by" marker for a wish
    /// that no longer exists.
    #[tokio::test]
    async fn upsert_peer_books_cache_persists_and_clears_wanted() {
        let db = setup().await;
        let peer_id = insert_peer(&db).await;

        let books = vec![crate::models::Book {
            id: Some("20".to_string()),
            title: "Wished by peer".to_string(),
            owned: Some(false),
            wanted: Some(true),
            ..Default::default()
        }];
        upsert_peer_books_cache(&db, peer_id, None, books, true).await;

        let row = peer_book::Entity::find()
            .filter(peer_book::Column::PeerId.eq(peer_id))
            .filter(peer_book::Column::RemoteBookId.eq("20"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.wanted, Some(true), "insert must persist the flag");

        // Later sync: same book, no flag (the peer acquired it).
        let updated = vec![crate::models::Book {
            id: Some("20".to_string()),
            title: "Wished by peer".to_string(),
            owned: Some(true),
            ..Default::default()
        }];
        upsert_peer_books_cache(&db, peer_id, None, updated, true).await;
        let refreshed = peer_book::Entity::find()
            .filter(peer_book::Column::PeerId.eq(peer_id))
            .filter(peer_book::Column::RemoteBookId.eq("20"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            refreshed.wanted, None,
            "an absent flag must clear the cached wish"
        );
    }

    /// A PARTIAL fetch (`is_full_snapshot = false`) must be additive: books
    /// already cached but absent from the partial batch MUST survive. This is
    /// the cache-drain bug guard — a paginated first page or a relay loop cut
    /// short by a timeout must never wipe the rest of the catalog.
    #[tokio::test]
    async fn upsert_peer_books_cache_partial_fetch_keeps_absent_books() {
        let db = setup().await;
        let peer_id = insert_peer(&db).await;

        // Cache three books from a previous full sync.
        insert_peer_book(&db, peer_id, "1", "Alpha", None).await;
        insert_peer_book(&db, peer_id, "2", "Beta", None).await;
        insert_peer_book(&db, peer_id, "3", "Gamma", None).await;

        // A partial batch arrives carrying only the first book.
        let partial = vec![crate::models::Book {
            id: Some("1".to_string()),
            title: "Alpha".to_string(),
            ..Default::default()
        }];
        upsert_peer_books_cache(&db, peer_id, None, partial, false).await;

        let remaining = peer_book::Entity::find()
            .filter(peer_book::Column::PeerId.eq(peer_id))
            .count(&db)
            .await
            .unwrap();
        assert_eq!(
            remaining, 3,
            "partial fetch must not delete books absent from the batch",
        );
    }

    /// A FULL snapshot (`is_full_snapshot = true`) IS authoritative: books
    /// the owner removed (absent from the complete batch) must be pruned.
    #[tokio::test]
    async fn upsert_peer_books_cache_full_snapshot_prunes_absent_books() {
        let db = setup().await;
        let peer_id = insert_peer(&db).await;

        insert_peer_book(&db, peer_id, "1", "Alpha", None).await;
        insert_peer_book(&db, peer_id, "2", "Beta", None).await;
        insert_peer_book(&db, peer_id, "3", "Gamma", None).await;

        // Full catalog: the owner now only has books 1 and 3 (book 2 deleted).
        let snapshot = vec![
            crate::models::Book {
                id: Some("1".to_string()),
                title: "Alpha".to_string(),
                ..Default::default()
            },
            crate::models::Book {
                id: Some("3".to_string()),
                title: "Gamma".to_string(),
                ..Default::default()
            },
        ];
        upsert_peer_books_cache(&db, peer_id, None, snapshot, true).await;

        let ids: Vec<String> = peer_book::Entity::find()
            .filter(peer_book::Column::PeerId.eq(peer_id))
            .all(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.remote_book_id)
            .collect();
        assert_eq!(ids.len(), 2, "full snapshot must prune the removed book");
        assert!(
            !ids.contains(&"2".to_string()),
            "book 2 was deleted by the owner"
        );
    }

    /// `redact_for_peer` strips personal fields but MUST keep `added_at`:
    /// it is editorial metadata (the owner's `books.created_at`) that
    /// drives the "new" badge for every viewer.
    #[test]
    fn redact_for_peer_preserves_added_at() {
        let mut book = crate::models::Book {
            id: Some("1".to_string()),
            title: "T".to_string(),
            user_rating: Some(8),
            reading_status: Some("read".to_string()),
            added_at: Some("2026-04-15T10:00:00+00:00".to_string()),
            ..Default::default()
        };
        book.redact_for_peer();
        assert_eq!(book.user_rating, None, "rating must be redacted");
        assert_eq!(book.reading_status, None, "reading status must be redacted");
        assert_eq!(
            book.added_at.as_deref(),
            Some("2026-04-15T10:00:00+00:00"),
            "added_at is editorial metadata, not personal — must NOT be redacted",
        );
    }

    /// Upserting a previously-cached book with a fresh `added_at` from the
    /// owner must overwrite the local value (owner is source of truth).
    #[tokio::test]
    async fn upsert_peer_books_cache_refreshes_added_at() {
        let db = setup().await;
        let peer_id = insert_peer(&db).await;
        insert_peer_book(
            &db,
            peer_id,
            "7",
            "Cached",
            Some("2026-01-01T00:00:00+00:00"),
        )
        .await;

        let books = vec![crate::models::Book {
            id: Some("7".to_string()),
            title: "Cached".to_string(),
            added_at: Some("2026-04-15T12:00:00+00:00".to_string()),
            ..Default::default()
        }];
        upsert_peer_books_cache(&db, peer_id, None, books, true).await;

        let row = peer_book::Entity::find()
            .filter(peer_book::Column::PeerId.eq(peer_id))
            .filter(peer_book::Column::RemoteBookId.eq("7"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.added_at.as_deref(),
            Some("2026-04-15T12:00:00+00:00"),
            "owner's added_at must overwrite the local value on upsert",
        );
    }

    /// Inserting a brand-new book via the cache upsert must persist its
    /// `added_at` as broadcast by the owner (not derived from local time).
    #[tokio::test]
    async fn upsert_peer_books_cache_persists_added_at_on_insert() {
        let db = setup().await;
        let peer_id = insert_peer(&db).await;

        let books = vec![crate::models::Book {
            id: Some("99".to_string()),
            title: "New".to_string(),
            added_at: Some("2026-04-15T09:30:00+00:00".to_string()),
            ..Default::default()
        }];
        upsert_peer_books_cache(&db, peer_id, None, books, true).await;

        let row = peer_book::Entity::find()
            .filter(peer_book::Column::PeerId.eq(peer_id))
            .filter(peer_book::Column::RemoteBookId.eq("99"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.added_at.as_deref(),
            Some("2026-04-15T09:30:00+00:00"),
            "owner's added_at must be persisted on first insert",
        );
    }

    /// wishlist_match must fire only for books the peer actually OWNS.
    /// An entry the peer merely wishes for (owned=false, e.g. delivered by
    /// the delta path, which does not filter non-owned books) is not
    /// borrowable and must not notify. Once the peer acquires the book
    /// (owned flips to true on a later sync), the notification must fire.
    #[tokio::test]
    async fn upsert_peer_books_cache_wishlist_match_requires_owned() {
        let db = setup().await;
        let peer_id = insert_peer(&db).await;

        // Local wishlist entry with a matching ISBN
        let now = chrono::Utc::now().to_rfc3339();
        crate::models::book::ActiveModel {
            title: Set("La Condition humaine".to_string()),
            isbn: Set(Some("9782070360208".to_string())),
            reading_status: Set("wanting".to_string()),
            owned: Set(false),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        let wishlist_matches = |db: DatabaseConnection| async move {
            crate::models::notification::Entity::find()
                .filter(crate::models::notification::Column::EventType.eq("wishlist_match"))
                .all(&db)
                .await
                .unwrap()
        };

        // The peer's sync delivers the same ISBN, but the peer only wishes it too
        let books = vec![crate::models::Book {
            id: Some("20".to_string()),
            title: "La Condition humaine".to_string(),
            isbn: Some("9782070360208".to_string()),
            owned: Some(false),
            ..Default::default()
        }];
        upsert_peer_books_cache(&db, peer_id, None, books, true).await;

        assert!(
            wishlist_matches(db.clone()).await.is_empty(),
            "a book in the peer's own wishlist (owned=false) must not trigger wishlist_match",
        );

        // The non-owned row must stay un-notified so a later acquisition can fire
        let row = peer_book::Entity::find()
            .filter(peer_book::Column::PeerId.eq(peer_id))
            .filter(peer_book::Column::RemoteBookId.eq("20"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(
            row.notified_at.is_none(),
            "non-owned entries must stay un-notified until the peer acquires the book",
        );

        // The peer acquires the book: the next sync flips owned to true
        let books = vec![crate::models::Book {
            id: Some("20".to_string()),
            title: "La Condition humaine".to_string(),
            isbn: Some("9782070360208".to_string()),
            owned: Some(true),
            ..Default::default()
        }];
        upsert_peer_books_cache(&db, peer_id, None, books, true).await;

        assert_eq!(
            wishlist_matches(db.clone()).await.len(),
            1,
            "wishlist_match must fire once the peer actually owns the book",
        );
    }

    /// A wish cached from a full snapshot must survive the delta that
    /// follows: both lanes describe a non-owned book the same way, so the
    /// inverse wishlist marker does not depend on which lane synced last.
    #[tokio::test]
    async fn wish_from_full_snapshot_survives_the_next_delta() {
        use crate::api::books::{BookDeltaOutcome, CoverRewriteMode, build_book_delta_response};
        use crate::models::{book, operation_log};

        // Owner side: a wish, logged as a local insert.
        let state = crate::infrastructure::AppState::new(setup().await);
        let now = chrono::Utc::now().to_rfc3339();
        let wish = book::ActiveModel {
            title: Set("Wished".to_string()),
            isbn: Set(Some("9782070360024".to_string())),
            owned: Set(false),
            private: Set(false),
            reading_status: Set("wanting".to_string()),
            created_at: Set(now.clone()),
            updated_at: Set(now.clone()),
            ..Default::default()
        }
        .insert(state.db())
        .await
        .unwrap();
        operation_log::ActiveModel {
            entity_type: Set("book".to_string()),
            entity_id: Set(wish.id.clone()),
            operation: Set("INSERT".to_string()),
            payload: Set(None),
            source: Set("local".to_string()),
            status: Set("applied".to_string()),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(state.db())
        .await
        .unwrap();

        // Peer side: the full snapshot, as the full-catalog lanes send it.
        let peer_db = setup().await;
        let peer_id = insert_peer(&peer_db).await;
        let mut snapshot_book = state
            .book_repo
            .find_by_id(&wish.id)
            .await
            .unwrap()
            .expect("wish exists");
        snapshot_book.redact_for_peer();
        upsert_peer_books_cache(&peer_db, peer_id, None, vec![snapshot_book], true).await;

        let cached = || async {
            peer_book::Entity::find()
                .filter(peer_book::Column::PeerId.eq(peer_id))
                .filter(peer_book::Column::RemoteBookId.eq(wish.id.clone()))
                .one(&peer_db)
                .await
                .unwrap()
        };
        assert_eq!(cached().await.expect("cached").wanted, Some(true));

        // Then a delta covering the same book, as a peer caller.
        let outcome = build_book_delta_response(&state, Some(0), 500, false, CoverRewriteMode::Lan)
            .await
            .unwrap();
        let BookDeltaOutcome::Delta { operations, .. } = outcome else {
            panic!("expected a delta window");
        };
        assert_eq!(operations.len(), 1, "the wish is part of the delta");
        crate::services::peer_delta_sync::apply_peer_delta_operations(
            &peer_db,
            peer_id,
            &operations,
        )
        .await
        .unwrap();

        let row = cached().await.expect("the delta must not erase the wish");
        assert!(!row.owned);
        assert_eq!(row.wanted, Some(true));
    }
}

#[cfg(test)]
mod config_identity_gate_tests {
    //! Rule: a trusted peer row is only refreshed from a `/api/config` answer
    //! whose identity (library uuid, ed25519 key) concords with the row. Seen
    //! on 2026-10-21: port discovery found another library on the same host
    //! and copied its relay mailbox onto a trusted peer, so every relayed
    //! message to that peer went to a mailbox it could not read.
    use super::{
        ConfigSource, config_may_refresh_peer, peer_keys_changed, peer_keys_changed_error,
    };
    use crate::api::setup::ConfigResponse;
    use crate::models::peer;

    const UUID_A: &str = "94df3033-4a30-4307-8b82-1c5941474b99";
    const UUID_B: &str = "a5a1150e-d93d-4e0c-a488-6d867d3f8e39";
    const KEY_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const KEY_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn stored(uuid: Option<&str>, key: Option<&str>) -> peer::Model {
        let now = chrono::Utc::now().to_rfc3339();
        peer::Model {
            id: 42,
            name: "trusted".to_string(),
            display_name: None,
            url: "http://192.168.1.24:8000".to_string(),
            library_uuid: uuid.map(str::to_string),
            public_key: key.map(str::to_string),
            x25519_public_key: key.map(|_| "x".repeat(64)),
            key_exchange_done: key.is_some(),
            mailbox_id: Some("20dae332-mailbox".to_string()),
            relay_url: Some("https://hub.bibliogenius.org".to_string()),
            relay_write_token: Some("stored-token".to_string()),
            relay_write_token_invalid_at: None,
            latitude: None,
            longitude: None,
            auto_approve: true,
            connection_status: "accepted".to_string(),
            last_seen: None,
            catalog_hash: None,
            last_catalog_sync: None,
            avatar_config: None,
            last_delta_cursor: None,
            created_at: now.clone(),
            updated_at: now,
        }
    }

    fn answered(uuid: Option<&str>, key: Option<&str>) -> ConfigResponse {
        ConfigResponse {
            id: 1,
            library_name: "whoever answered".to_string(),
            library_description: None,
            profile_type: "personal".to_string(),
            enabled_modules: vec![],
            theme: "default".to_string(),
            latitude: None,
            longitude: None,
            share_location: false,
            show_borrowed_books: false,
            allow_library_caching: true,
            share_gamification_stats: false,
            library_uuid: uuid.map(str::to_string),
            ed25519_public_key: key.map(str::to_string),
            x25519_public_key: key.map(|_| "y".repeat(64)),
            relay_url: Some("https://hub-dev.bibliogenius.org".to_string()),
            mailbox_id: Some("cedad87b-mailbox".to_string()),
            relay_write_token: Some("other-token".to_string()),
            avatar_config: None,
        }
    }

    #[test]
    fn the_same_library_may_refresh_from_either_source() {
        let peer = stored(Some(UUID_A), Some(KEY_A));
        let config = answered(Some(UUID_A), Some(KEY_A));
        assert!(config_may_refresh_peer(
            &peer,
            &config,
            ConfigSource::StoredAddress
        ));
        assert!(config_may_refresh_peer(
            &peer,
            &config,
            ConfigSource::PortDiscovery
        ));
    }

    #[test]
    fn another_library_on_the_same_host_may_not_refresh() {
        // The 2026-10-21 case: the store app (A) is suspended, the test app
        // (B) answers on another port of the same phone.
        let peer = stored(Some(UUID_A), Some(KEY_A));
        let config = answered(Some(UUID_B), Some(KEY_B));
        assert!(!config_may_refresh_peer(
            &peer,
            &config,
            ConfigSource::PortDiscovery
        ));
        // Same host, same port, another library (an address reassigned by DHCP).
        assert!(!config_may_refresh_peer(
            &peer,
            &config,
            ConfigSource::StoredAddress
        ));
    }

    #[test]
    fn one_matching_identity_field_is_enough_when_nothing_contradicts() {
        let peer = stored(Some(UUID_A), Some(KEY_A));
        assert!(config_may_refresh_peer(
            &peer,
            &answered(None, Some(KEY_A)),
            ConfigSource::PortDiscovery
        ));
        assert!(config_may_refresh_peer(
            &peer,
            &answered(Some(UUID_A), None),
            ConfigSource::PortDiscovery
        ));
        let keyless_row = stored(Some(UUID_A), None);
        assert!(config_may_refresh_peer(
            &keyless_row,
            &answered(Some(UUID_A), Some(KEY_A)),
            ConfigSource::PortDiscovery
        ));
    }

    #[test]
    fn a_contradicting_key_refuses_even_with_a_matching_uuid() {
        let peer = stored(Some(UUID_A), Some(KEY_A));
        let config = answered(Some(UUID_A), Some(KEY_B));
        assert!(!config_may_refresh_peer(
            &peer,
            &config,
            ConfigSource::StoredAddress
        ));
    }

    #[test]
    fn the_same_uuid_with_another_key_is_the_peer_with_new_keys() {
        let peer = stored(Some(UUID_A), Some(KEY_A));
        assert!(peer_keys_changed(
            &peer,
            &answered(Some(UUID_A), Some(KEY_B))
        ));
    }

    #[test]
    fn keys_changed_needs_both_the_uuid_and_a_key_on_each_side() {
        let peer = stored(Some(UUID_A), Some(KEY_A));
        // Another library: re-pairing is not the advice.
        assert!(!peer_keys_changed(
            &peer,
            &answered(Some(UUID_B), Some(KEY_B))
        ));
        // The peer itself.
        assert!(!peer_keys_changed(
            &peer,
            &answered(Some(UUID_A), Some(KEY_A))
        ));
        // Nothing to compare.
        assert!(!peer_keys_changed(&peer, &answered(Some(UUID_A), None)));
        assert!(!peer_keys_changed(&peer, &answered(None, Some(KEY_B))));
        assert!(!peer_keys_changed(
            &stored(Some(UUID_A), None),
            &answered(Some(UUID_A), Some(KEY_B))
        ));
    }

    #[test]
    fn the_new_keys_error_carries_its_code() {
        assert_eq!(peer_keys_changed_error()["code"], "peer_keys_changed");
    }

    #[test]
    fn hex_case_never_tells_two_identities_apart() {
        let peer = stored(Some(UUID_A), Some(KEY_A));
        let shouted = answered(Some(&UUID_A.to_uppercase()), Some(&KEY_A.to_uppercase()));
        assert!(config_may_refresh_peer(
            &peer,
            &shouted,
            ConfigSource::PortDiscovery
        ));
        assert!(!peer_keys_changed(&peer, &shouted));
        assert!(peer_keys_changed(
            &peer,
            &answered(Some(&UUID_A.to_uppercase()), Some(KEY_B))
        ));
    }

    #[test]
    fn the_same_key_with_a_new_uuid_is_the_same_library() {
        // A reset that kept its keys (ADR-030): the key is the trust anchor,
        // the new uuid reaches the row through the signed manifest only.
        let peer = stored(Some(UUID_A), Some(KEY_A));
        let config = answered(Some(UUID_B), Some(KEY_A));
        assert!(config_may_refresh_peer(
            &peer,
            &config,
            ConfigSource::StoredAddress
        ));
        assert!(config_may_refresh_peer(
            &peer,
            &config,
            ConfigSource::PortDiscovery
        ));
    }

    #[test]
    fn without_a_key_to_compare_the_uuid_decides() {
        let keyless_row = stored(Some(UUID_A), None);
        let config = answered(Some(UUID_B), Some(KEY_B));
        assert!(!config_may_refresh_peer(
            &keyless_row,
            &config,
            ConfigSource::StoredAddress
        ));
    }

    #[test]
    fn an_answer_without_identity_cannot_concord_with_a_row_that_has_one() {
        let peer = stored(Some(UUID_A), Some(KEY_A));
        let config = answered(None, None);
        assert!(!config_may_refresh_peer(
            &peer,
            &config,
            ConfigSource::StoredAddress
        ));
        assert!(!config_may_refresh_peer(
            &peer,
            &config,
            ConfigSource::PortDiscovery
        ));
    }

    #[test]
    fn a_row_without_identity_keeps_its_stored_address_but_is_never_moved() {
        // Legacy pairing, no uuid and no keys: nothing to compare. Its stored
        // address keeps working as today; a discovered address cannot prove
        // it hosts this peer, so the row is not moved onto it.
        let peer = stored(None, None);
        let config = answered(Some(UUID_B), Some(KEY_B));
        assert!(config_may_refresh_peer(
            &peer,
            &config,
            ConfigSource::StoredAddress
        ));
        assert!(!config_may_refresh_peer(
            &peer,
            &config,
            ConfigSource::PortDiscovery
        ));
    }
}

#[cfg(all(test, feature = "it-loopback"))]
mod plain_http_identity_gate_tests {
    //! Rule: the background sync after a pairing and the sync by peer id
    //! read `/api/config` over plain HTTP at the stored address, where
    //! another library may answer (two apps on one phone, an address
    //! reassigned by DHCP: ADR-072 rule g). Nothing such an answer says may
    //! reach the peer row or its cached catalog.
    //!
    //! These tests need a local mock server, which the SSRF guard only lets
    //! through under the `it-loopback` feature:
    //! `cargo test --features it-loopback --lib plain_http_identity_gate`.
    use super::*;
    use crate::db;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const PEER_KEY: &str = "aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11";
    const OTHER_KEY: &str = "bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22";
    const PEER_UUID: &str = "3f0c1c52-6c6e-4d0f-9a55-0d2f4f3f7a10";
    const OTHER_UUID: &str = "9b7e2a41-1d3c-4e8a-8f60-5c4b3a2d1e0f";

    async fn setup() -> DatabaseConnection {
        db::init_db("sqlite::memory:").await.expect("init db")
    }

    async fn insert_peer(
        db: &DatabaseConnection,
        url: &str,
        public_key: Option<&str>,
        library_uuid: Option<&str>,
    ) -> peer::Model {
        let now = chrono::Utc::now().to_rfc3339();
        peer::ActiveModel {
            name: Set("Trusted Peer".to_string()),
            url: Set(url.to_string()),
            public_key: Set(public_key.map(str::to_string)),
            library_uuid: Set(library_uuid.map(str::to_string)),
            connection_status: Set("accepted".to_string()),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert peer")
    }

    async fn cache_book(db: &DatabaseConnection, peer_id: i32, title: &str) {
        peer_book::ActiveModel {
            peer_id: Set(peer_id),
            remote_book_id: Set(format!("cached-{title}")),
            title: Set(title.to_string()),
            synced_at: Set(chrono::Utc::now().to_rfc3339()),
            owned: Set(true),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("cache book");
    }

    async fn cached_titles(db: &DatabaseConnection, peer_id: i32) -> Vec<String> {
        let mut titles: Vec<String> = peer_book::Entity::find()
            .filter(peer_book::Column::PeerId.eq(peer_id))
            .all(db)
            .await
            .unwrap()
            .into_iter()
            .map(|b| b.title)
            .collect();
        titles.sort();
        titles
    }

    async fn reload(db: &DatabaseConnection, peer_id: i32) -> peer::Model {
        peer::Entity::find_by_id(peer_id)
            .one(db)
            .await
            .unwrap()
            .expect("peer row")
    }

    fn config_answer(
        library_name: &str,
        ed25519_key: Option<&str>,
        library_uuid: Option<&str>,
        allow_library_caching: bool,
    ) -> serde_json::Value {
        json!({
            "id": 1,
            "library_name": library_name,
            "library_description": null,
            "profile_type": "individual",
            "enabled_modules": [],
            "theme": "default",
            "latitude": null,
            "longitude": null,
            "share_location": false,
            "show_borrowed_books": false,
            "allow_library_caching": allow_library_caching,
            "share_gamification_stats": false,
            "ed25519_public_key": ed25519_key,
            "x25519_public_key": null,
            "library_uuid": library_uuid,
            "relay_url": null,
            "mailbox_id": null,
            "relay_write_token": null,
            "avatar_config": { "style": "answered" },
        })
    }

    async fn mount(server: &MockServer, route: &str, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    async fn mount_books(server: &MockServer, title: &str) {
        mount(
            server,
            "/api/books",
            json!({ "books": [{ "id": "remote-1", "title": title, "owned": true }] }),
        )
        .await;
    }

    async fn requested_paths(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect()
    }

    async fn sync_by_id(db: &DatabaseConnection, peer_id: i32) -> StatusCode {
        sync_peer(State(db.clone()), Path(peer_id))
            .await
            .into_response()
            .status()
    }

    #[tokio::test]
    async fn background_sync_ignores_another_library_that_forbids_caching() {
        let db = setup().await;
        let server = MockServer::start().await;
        mount(
            &server,
            "/api/config",
            config_answer("Other Library", Some(OTHER_KEY), Some(OTHER_UUID), false),
        )
        .await;
        let peer = insert_peer(&db, &server.uri(), Some(PEER_KEY), Some(PEER_UUID)).await;
        cache_book(&db, peer.id, "Kept").await;

        let result = sync_peer_internal(
            &crate::infrastructure::AppState::new(db.clone()),
            peer.id,
            &server.uri(),
        )
        .await;

        assert!(result.is_err(), "another library is not a successful sync");
        let row = reload(&db, peer.id).await;
        assert_eq!(row.name, "Trusted Peer");
        assert_eq!(row.avatar_config, None);
        assert_eq!(row.last_seen, None, "the peer itself was not seen");
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Kept"]);
        assert_eq!(requested_paths(&server).await, vec!["/api/config"]);
    }

    #[tokio::test]
    async fn background_sync_pulls_no_catalog_from_another_library() {
        let db = setup().await;
        let server = MockServer::start().await;
        mount(
            &server,
            "/api/config",
            config_answer("Other Library", Some(OTHER_KEY), Some(OTHER_UUID), true),
        )
        .await;
        mount_books(&server, "Foreign Book").await;
        let peer = insert_peer(&db, &server.uri(), Some(PEER_KEY), Some(PEER_UUID)).await;
        cache_book(&db, peer.id, "Kept").await;

        let result = sync_peer_internal(
            &crate::infrastructure::AppState::new(db.clone()),
            peer.id,
            &server.uri(),
        )
        .await;

        assert!(result.is_err(), "another library is not a successful sync");
        let row = reload(&db, peer.id).await;
        assert_eq!(row.name, "Trusted Peer");
        assert_eq!(row.avatar_config, None);
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Kept"]);
        assert_eq!(requested_paths(&server).await, vec!["/api/config"]);
    }

    #[tokio::test]
    async fn background_sync_follows_the_peer_itself() {
        let db = setup().await;
        let server = MockServer::start().await;
        mount(
            &server,
            "/api/config",
            config_answer("Renamed Peer", Some(PEER_KEY), Some(PEER_UUID), true),
        )
        .await;
        mount_books(&server, "Peer Book").await;
        let peer = insert_peer(&db, &server.uri(), Some(PEER_KEY), Some(PEER_UUID)).await;
        cache_book(&db, peer.id, "Gone From The Peer").await;

        let result = sync_peer_internal(
            &crate::infrastructure::AppState::new(db.clone()),
            peer.id,
            &server.uri(),
        )
        .await;

        assert_eq!(result, Ok(1));
        let row = reload(&db, peer.id).await;
        assert_eq!(row.name, "Renamed Peer");
        assert_eq!(
            row.avatar_config.as_deref(),
            Some(r#"{"style":"answered"}"#)
        );
        assert!(row.last_seen.is_some());
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Peer Book"]);
    }

    #[tokio::test]
    async fn sync_by_id_ignores_another_library() {
        let db = setup().await;
        let server = MockServer::start().await;
        mount(
            &server,
            "/api/config",
            config_answer("Other Library", Some(OTHER_KEY), Some(OTHER_UUID), true),
        )
        .await;
        mount_books(&server, "Foreign Book").await;
        let peer = insert_peer(&db, &server.uri(), Some(PEER_KEY), Some(PEER_UUID)).await;
        cache_book(&db, peer.id, "Kept").await;

        let status = sync_by_id(&db, peer.id).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let row = reload(&db, peer.id).await;
        assert_eq!(row.library_uuid.as_deref(), Some(PEER_UUID));
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Kept"]);
        assert_eq!(requested_paths(&server).await, vec!["/api/config"]);
    }

    /// The uuid decides when the row has no key: an answer under another
    /// uuid must not replace it, or that library would pass the identity
    /// check from then on.
    #[tokio::test]
    async fn sync_by_id_keeps_the_uuid_of_a_keyless_row() {
        let db = setup().await;
        let server = MockServer::start().await;
        let other_library = config_answer("Other Library", Some(OTHER_KEY), Some(OTHER_UUID), true);
        mount(&server, "/api/config", other_library.clone()).await;
        mount_books(&server, "Foreign Book").await;
        let peer = insert_peer(&db, &server.uri(), None, Some(PEER_UUID)).await;
        cache_book(&db, peer.id, "Kept").await;

        let status = sync_by_id(&db, peer.id).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let row = reload(&db, peer.id).await;
        assert_eq!(row.library_uuid.as_deref(), Some(PEER_UUID));
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Kept"]);
        let answer: crate::api::setup::ConfigResponse =
            serde_json::from_value(other_library).unwrap();
        assert!(
            !config_may_refresh_peer(&row, &answer, ConfigSource::StoredAddress),
            "the other library is still refused after the sync"
        );
    }

    /// A reset that kept its keys shows a new uuid: it reaches the row only
    /// through the signed manifest (ADR-030), never from this answer.
    #[tokio::test]
    async fn sync_by_id_keeps_the_uuid_when_the_key_matches_under_another_uuid() {
        let db = setup().await;
        let server = MockServer::start().await;
        mount(
            &server,
            "/api/config",
            config_answer("Trusted Peer", Some(PEER_KEY), Some(OTHER_UUID), true),
        )
        .await;
        mount_books(&server, "Peer Book").await;
        let peer = insert_peer(&db, &server.uri(), Some(PEER_KEY), Some(PEER_UUID)).await;

        let status = sync_by_id(&db, peer.id).await;

        assert_eq!(status, StatusCode::OK);
        let row = reload(&db, peer.id).await;
        assert_eq!(row.library_uuid.as_deref(), Some(PEER_UUID));
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Peer Book"]);
    }

    /// A pairing older than the key exchange has nothing to compare: its
    /// stored address keeps working, but the answer there cannot give the
    /// row an identity.
    #[tokio::test]
    async fn sync_by_id_syncs_a_row_without_identity_but_gives_it_no_uuid() {
        let db = setup().await;
        let server = MockServer::start().await;
        mount(
            &server,
            "/api/config",
            config_answer("Whoever", Some(OTHER_KEY), Some(OTHER_UUID), true),
        )
        .await;
        mount_books(&server, "Peer Book").await;
        let peer = insert_peer(&db, &server.uri(), None, None).await;

        let status = sync_by_id(&db, peer.id).await;

        assert_eq!(status, StatusCode::OK);
        let row = reload(&db, peer.id).await;
        assert_eq!(row.library_uuid, None);
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Peer Book"]);
    }

    #[tokio::test]
    async fn background_sync_follows_a_row_without_identity() {
        let db = setup().await;
        let server = MockServer::start().await;
        mount(
            &server,
            "/api/config",
            config_answer("Renamed Peer", Some(OTHER_KEY), Some(OTHER_UUID), true),
        )
        .await;
        mount_books(&server, "Peer Book").await;
        let peer = insert_peer(&db, &server.uri(), None, None).await;

        let result = sync_peer_internal(
            &crate::infrastructure::AppState::new(db.clone()),
            peer.id,
            &server.uri(),
        )
        .await;

        assert_eq!(result, Ok(1));
        assert_eq!(reload(&db, peer.id).await.name, "Renamed Peer");
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Peer Book"]);
    }

    /// An address that serves neither a config nor a catalog is not another
    /// library: the sync fails and the cache is kept.
    #[tokio::test]
    async fn background_sync_keeps_the_cache_when_the_address_serves_nothing() {
        let db = setup().await;
        let server = MockServer::start().await;
        let peer = insert_peer(&db, &server.uri(), Some(PEER_KEY), Some(PEER_UUID)).await;
        cache_book(&db, peer.id, "Kept").await;

        let result = sync_peer_internal(
            &crate::infrastructure::AppState::new(db.clone()),
            peer.id,
            &server.uri(),
        )
        .await;

        assert!(result.is_err());
        let row = reload(&db, peer.id).await;
        assert_eq!(row.name, "Trusted Peer");
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Kept"]);
    }

    async fn mount_broken_config(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/api/config"))
            .respond_with(ResponseTemplate::new(500))
            .mount(server)
            .await;
    }

    /// Without a config that concords with the row, nothing tells whose
    /// catalog the address serves: it is not pulled.
    #[tokio::test]
    async fn background_sync_pulls_no_catalog_without_a_config() {
        let db = setup().await;
        let server = MockServer::start().await;
        mount_broken_config(&server).await;
        mount_books(&server, "Foreign Book").await;
        let peer = insert_peer(&db, &server.uri(), Some(PEER_KEY), Some(PEER_UUID)).await;
        cache_book(&db, peer.id, "Kept").await;

        let result = sync_peer_internal(
            &crate::infrastructure::AppState::new(db.clone()),
            peer.id,
            &server.uri(),
        )
        .await;

        assert!(result.is_err());
        assert_eq!(reload(&db, peer.id).await.last_seen, None);
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Kept"]);
        assert_eq!(requested_paths(&server).await, vec!["/api/config"]);
    }

    #[tokio::test]
    async fn sync_by_id_pulls_no_catalog_without_a_config() {
        let db = setup().await;
        let server = MockServer::start().await;
        mount_broken_config(&server).await;
        mount_books(&server, "Foreign Book").await;
        let peer = insert_peer(&db, &server.uri(), Some(PEER_KEY), Some(PEER_UUID)).await;
        cache_book(&db, peer.id, "Kept").await;

        let status = sync_by_id(&db, peer.id).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Kept"]);
        assert_eq!(requested_paths(&server).await, vec!["/api/config"]);
    }

    /// A reinstall that lost its keys answers under the peer's uuid with
    /// another key: the key decides, and the owner pairs it again.
    #[tokio::test]
    async fn background_sync_ignores_the_peer_uuid_under_another_key() {
        let db = setup().await;
        let server = MockServer::start().await;
        mount(
            &server,
            "/api/config",
            config_answer("Renamed", Some(OTHER_KEY), Some(PEER_UUID), true),
        )
        .await;
        mount_books(&server, "Foreign Book").await;
        let peer = insert_peer(&db, &server.uri(), Some(PEER_KEY), Some(PEER_UUID)).await;
        cache_book(&db, peer.id, "Kept").await;

        let result = sync_peer_internal(
            &crate::infrastructure::AppState::new(db.clone()),
            peer.id,
            &server.uri(),
        )
        .await;

        assert!(result.is_err());
        assert_eq!(reload(&db, peer.id).await.name, "Trusted Peer");
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Kept"]);
        assert_eq!(requested_paths(&server).await, vec!["/api/config"]);
    }

    #[tokio::test]
    async fn sync_by_id_ignores_the_peer_uuid_under_another_key() {
        let db = setup().await;
        let server = MockServer::start().await;
        mount(
            &server,
            "/api/config",
            config_answer("Renamed", Some(OTHER_KEY), Some(PEER_UUID), true),
        )
        .await;
        mount_books(&server, "Foreign Book").await;
        let peer = insert_peer(&db, &server.uri(), Some(PEER_KEY), Some(PEER_UUID)).await;
        cache_book(&db, peer.id, "Kept").await;

        let status = sync_by_id(&db, peer.id).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Kept"]);
        assert_eq!(requested_paths(&server).await, vec!["/api/config"]);
    }

    /// A row that knows the library uuid but no key is matched on the uuid.
    #[tokio::test]
    async fn sync_by_id_follows_a_keyless_row_under_its_own_uuid() {
        let db = setup().await;
        let server = MockServer::start().await;
        mount(
            &server,
            "/api/config",
            config_answer("Trusted Peer", Some(OTHER_KEY), Some(PEER_UUID), true),
        )
        .await;
        mount_books(&server, "Peer Book").await;
        let peer = insert_peer(&db, &server.uri(), None, Some(PEER_UUID)).await;

        let status = sync_by_id(&db, peer.id).await;

        assert_eq!(status, StatusCode::OK);
        let row = reload(&db, peer.id).await;
        assert_eq!(row.library_uuid.as_deref(), Some(PEER_UUID));
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Peer Book"]);
    }

    #[tokio::test]
    async fn sync_by_id_follows_the_peer_itself_and_completes_its_uuid() {
        let db = setup().await;
        let server = MockServer::start().await;
        mount(
            &server,
            "/api/config",
            config_answer("Trusted Peer", Some(PEER_KEY), Some(PEER_UUID), true),
        )
        .await;
        mount_books(&server, "Peer Book").await;
        let peer = insert_peer(&db, &server.uri(), Some(PEER_KEY), None).await;
        cache_book(&db, peer.id, "Gone From The Peer").await;

        let status = sync_by_id(&db, peer.id).await;

        assert_eq!(status, StatusCode::OK);
        let row = reload(&db, peer.id).await;
        assert_eq!(row.library_uuid.as_deref(), Some(PEER_UUID));
        assert_eq!(cached_titles(&db, peer.id).await, vec!["Peer Book"]);
    }
}
