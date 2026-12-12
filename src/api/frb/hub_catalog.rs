// Hub catalog push/sync/fetch and the directory catalog cache.
// Included by api/frb.rs (include!, not a module): items must stay in
// crate::api::frb so the generated bindings keep their names, and file order
// mirrors the include! order because the generated Dart facade follows
// declaration order. Shared imports live in frb.rs.

/// Reads all owned books from the local database, collects title, author,
/// and cover data, and pushes the enriched catalog to the hub in clear.
/// Every entry carries its local `book_id` so the hub-side cover GC
/// (ADR-033) can diff the catalog against the `covers/{node}/{id}.jpg`
/// files on disk. Books without ISBN are still included; the entry is
/// keyed by `book_id` alone in that case.
/// Local cover images are resized and uploaded as thumbnails (best-effort).
/// Returns the number of entries pushed.
pub async fn hub_directory_sync_catalog() -> Result<i32, String> {
    beacon_sync_failure(hub_directory_sync_catalog_inner(CatalogPush::Clear).await).await
}

/// Same catalog, pushed as a ciphertext under this library's catalog key
/// (ADR-072): the hub stores what it cannot read, and every reader opens it
/// with the wrap it holds on its follow. The caller decides between this
/// and the clear push (D8); see `HubDirectoryService::sync_catalog` for
/// the key, the covers and the wraps. Returns the number of entries pushed,
/// or an error when the ciphertext went out but the wraps did not.
///
/// `encrypt_covers` says whether the cover photos of this push go out
/// encrypted too (ADR-077). The caller decides it push by push (D5): every
/// follower and every paired peer must run a build that opens an encrypted
/// cover, and the hub must accept the format, which one that predates it
/// refuses. With `false` they are sent as JPEGs, as under a clear catalog.
pub async fn hub_directory_sync_catalog_encrypted(encrypt_covers: bool) -> Result<i32, String> {
    let push = CatalogPush::Encrypted { encrypt_covers };
    beacon_sync_failure(hub_directory_sync_catalog_inner(push).await).await
}

/// Best-effort diagnostic beacon: a sync that fails before/at the push is
/// otherwise invisible server-side (the POST never lands). Report the
/// failure into the hub's hub_events table so it surfaces in DB backups
/// without needing the device log. Never alters the returned result.
async fn beacon_sync_failure(result: Result<i32, String>) -> Result<i32, String> {
    if let Err(ref e) = result
        && let Ok(db) = hub_db()
    {
        hub_directory_svc()
            .report_sync_diag(db, "sync_catalog", false, e)
            .await;
    }
    result
}

/// What one push sends: the three states of ADR-077 D5. Covers are never
/// encrypted under a clear catalog, which this type cannot express.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CatalogPush {
    Clear,
    Encrypted { encrypt_covers: bool },
}

/// Inner worker for the two sync entry points: builds the enriched catalog
/// here (the covers directory and the identity are process-wide in FFI
/// mode) and hands the push to the service. Kept separate so the public
/// entry points can beacon any failure for diagnosis without changing the
/// FFI contract.
///
/// An encrypted push resolves its key (creation or rotation) before the
/// catalog is built, because building uploads the covers (ADR-077): they
/// go out under the key of the catalog that follows them.
async fn hub_directory_sync_catalog_inner(push: CatalogPush) -> Result<i32, String> {
    use crate::crypto::cover_blob::CoverKey;
    use crate::services::hub_cover_send::CoverSendMode;

    let db = hub_db()?;
    let svc = hub_directory_svc();
    let encrypt_covers = match push {
        CatalogPush::Clear => {
            let built = build_hub_catalog(db, &CoverSendMode::Clear).await?;
            return svc
                .sync_catalog(db, &built, CatalogSyncMode::Clear)
                .await
                .map(|(count, _)| count);
        }
        CatalogPush::Encrypted { encrypt_covers } => encrypt_covers,
    };

    let library_uuid = identity_library_uuid()?;
    let key = svc
        .catalog_key_for_encrypted_push(db, catalog_key_store(), &library_uuid)
        .await
        .map_err(|e| e.to_string())?;
    let cover_key;
    let covers = if encrypt_covers {
        cover_key = CoverKey::derive(&key).map_err(|e| format!("cover key: {e}"))?;
        CoverSendMode::Encrypted(&cover_key)
    } else {
        CoverSendMode::Clear
    };
    let built = build_hub_catalog(db, &covers).await?;
    svc.sync_catalog(db, &built, CatalogSyncMode::Encrypted { key: &key })
        .await
        .map(|(count, _)| count)
}

/// Collects the catalog entries and uploads the local covers, as `covers`
/// says: in clear, or encrypted under the cover key of the push (ADR-077).
async fn build_hub_catalog(
    db: &sea_orm::DatabaseConnection,
    covers: &crate::services::hub_cover_send::CoverSendMode<'_>,
) -> Result<HubCatalogToPush, String> {
    use crate::models::book::Entity as BookEntity;
    use crate::services::hub_directory_service::public_catalog_condition;
    use sea_orm::{EntityTrait, QueryFilter};

    // Verify the library is registered before doing any work.
    let _cfg = crate::services::hub_directory_service::HubDirectoryService::get_config(db)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Not registered in directory".to_string())?;

    // Collect the books the catalog exposes with their authors (no ISBN
    // filter): owned, not private, and carrying at least an ISBN or a title.
    // The rule lives in `public_catalog_condition` so the pushed catalog and
    // the profile's public book_count are computed from the same predicate.
    let books_with_authors: Vec<(
        crate::models::book::Model,
        Vec<crate::models::author::Model>,
    )> = BookEntity::find()
        .filter(public_catalog_condition())
        .find_with_related(crate::models::author::Entity)
        .all(db)
        .await
        .map_err(|e| format!("DB error: {e}"))?;

    let svc = hub_directory_svc();

    let mut entries: Vec<CatalogEntry> = Vec::new();
    // Map book_id -> entry index for updating cover URLs after upload
    let mut id_to_index: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    // (book_id, local_cover_path, updated_at) - updated_at is needed at
    // upload-completion time to append the ?v=tag cache-buster so peers
    // refetch immediately after a re-upload.
    let mut local_covers: Vec<(String, String, String)> = Vec::new();

    for (book, authors) in books_with_authors {
        let isbn = book
            .isbn
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();
        let book_id_val = book.id;
        let book_updated_at = book.updated_at.clone();
        // Always include book_id: the hub's cover GC (ADR-033) uses it to
        // diff catalog entries against `covers/{node}/{book_id}.jpg` files
        // on disk. Omitting it on ISBN-bearing entries silently disables GC
        // and leaks orphan covers (see `skipped_empty_catalog` warnings).
        let book_id = Some(book_id_val.clone());

        let author = if authors.is_empty() {
            None
        } else {
            Some(
                authors
                    .into_iter()
                    .map(|a| a.name)
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        };

        // S5: only HTTP/HTTPS cover URLs go to the hub catalog directly.
        // Local file paths are collected for thumbnail upload.
        let cover_url_raw = book.cover_url.unwrap_or_default();
        let cover_url = if crate::utils::cover_url::is_servable_remotely(&cover_url_raw) {
            Some(cover_url_raw)
        } else if !cover_url_raw.is_empty() {
            // Local file path: schedule for thumbnail upload
            local_covers.push((book_id_val.clone(), cover_url_raw, book_updated_at));
            None // Will be updated after upload
        } else {
            None
        };

        let idx = entries.len();
        // book.created_at is the owner's authoritative "added to library"
        // timestamp. Carrying it on the catalog entry lets every follower
        // agree on whether a book is recent (source of truth for the
        // "NEW" badge on the viewer side), instead of relying on the
        // per-device first_seen_at heuristic.
        entries.push(CatalogEntry {
            isbn,
            book_id,
            title: book.title,
            author,
            cover_url,
            added_at: Some(book.created_at),
        });
        id_to_index.insert(book_id_val, idx);
    }

    // Upload local cover thumbnails to the hub. An entry carries the hub
    // address of its cover whenever the file is on this device, whether or
    // not this run's upload went through (ADR-077): a reader then keeps the
    // image it cached, or gets the hub's 404 and shows a placeholder, where
    // a missing address used to take the cover away until a later push.
    // The next sync re-iterates all owned books and re-attempts the upload.
    // A failure is logged at ERROR and stays shown on the book.
    // `path` is the raw `books.cover_url` value; the upload resolves it
    // against the current covers directory rather than opening it directly,
    // the same way the peer-facing endpoint does. On iOS the absolute prefix
    // stored in the column dies with the next data-container UUID change, and
    // a raw read would then fail with ENOENT on a file that is still on disk,
    // pinning a "cover not synced" badge on a book whose cover renders fine.
    let covers_dir = crate::api::frb::covers_dir().map(|d| d.as_path());
    // Every book with a local cover, uploaded this run or not: the hub keeps
    // a cover as long as its book is still catalogued, exactly as it reads
    // the entries of a clear catalog. Listing only the successful uploads
    // would have a transient failure delete the cover the hub already holds.
    let cover_book_ids: Vec<String> = local_covers.iter().map(|(bid, _, _)| bid.clone()).collect();
    for (bid, path, updated_at) in &local_covers {
        if let Some(hub_url) = svc
            .local_cover_for_catalog(db, bid, covers_dir, path, covers)
            .await
            .catalog_address()
            && let Some(&idx) = id_to_index.get(bid)
        {
            // Append the canonical ?v=tag so peers bust their
            // CachedNetworkImage cache when the owner re-uploads.
            let versioned =
                crate::models::Book::append_cover_version_tag(hub_url, Some(updated_at.as_str()));
            entries[idx].cover_url = Some(versioned);
        }
    }

    let count = entries.len() as i32;
    // Hub-profile book_count matches what followers actually see. Using
    // `entries.len()` (the rows `public_catalog_condition` selected) instead
    // of a raw `books` row count avoids inflating the public number with
    // wishlist rows or entries that carry neither ISBN nor title. The profile
    // upsert derives the same number from the same predicate, so whichever of
    // the two writers reaches the hub last, the announced count holds.
    let book_count = count as i64;

    Ok(HubCatalogToPush {
        entries,
        book_count,
        cover_book_ids,
    })
}

/// Browses the hub public directory.
///
/// ADR-035 Phase 2: `city_id` filters by GeoNames id (combinable with
/// `country` and `search`). Pass `None` to return all listed libraries.
pub async fn hub_directory_list(
    limit: i64,
    offset: i64,
    country: Option<String>,
    search: Option<String>,
    city_id: Option<i64>,
) -> Result<Vec<FrbHubProfile>, String> {
    hub_directory_svc()
        .list_directory(
            limit,
            offset,
            country.as_deref(),
            search.as_deref(),
            city_id,
        )
        .await
        .map(|v| v.into_iter().map(FrbHubProfile::from).collect())
        .map_err(|e| e.to_string())
}

/// Gets a specific library profile from the hub directory.
pub async fn hub_directory_get_profile(node_id: String) -> Result<FrbHubProfile, String> {
    let db = hub_db()?;
    hub_directory_svc()
        .get_profile(db, &node_id)
        .await
        .map(FrbHubProfile::from)
        .map_err(|e| e.to_string())
}

/// Detailed outcome of a hub catalog fetch, so the UI can distinguish an
/// empty catalog from a denied, expired, or unreachable one instead of
/// rendering every failure as "no books".
pub struct FrbHubCatalogResult {
    pub entries: Vec<FrbCatalogEntry>,
    /// "hub" when entries come from a live hub response, "cache" when the
    /// hub fetch failed and entries are the local offline cache.
    pub source: String,
    /// Machine-readable failure reason, set only when `source == "cache"`:
    /// - "follow_required": the library gates its catalog behind an
    ///   approved follow (hub 403 with code)
    /// - "catalog_unavailable": access is fine but the hub holds no
    ///   catalog (expired TTL or never pushed)
    /// - "not_found": no hub profile for this node id
    /// - "catalog_key_unavailable": the catalog is encrypted (ADR-072) and
    ///   this library holds no usable wrap of its key: none yet, or one for
    ///   a key the owner has since rotated
    /// - "catalog_invalid": the encrypted catalog could not be opened or
    ///   trusted (tampered, bound to another library, or older than one
    ///   already seen)
    /// - "http_<status>": other hub error without a machine code
    /// - "network": transport failure or local config issue
    pub error_code: Option<String>,
}

/// Maps a hub directory error to the machine-readable codes documented on
/// [FrbHubCatalogResult::error_code]. Prefers the `code` field the hub
/// attaches to error bodies; falls back to the HTTP status for older hubs.
fn hub_catalog_error_code(e: &HubDirectoryError) -> String {
    match e {
        HubDirectoryError::Hub(status, body) => serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v.get("code").and_then(|c| c.as_str()).map(str::to_string))
            .unwrap_or_else(|| format!("http_{status}")),
        HubDirectoryError::CatalogKeyUnavailable(_) => "catalog_key_unavailable".to_string(),
        HubDirectoryError::CatalogInvalid(_) => "catalog_invalid".to_string(),
        _ => "network".to_string(),
    }
}

/// Gets the catalog of a library (public or approved follow).
/// Fetches from hub, upserts into local cache, and returns entries with added_at.
/// If the hub fetch fails, returns the cached entries (offline-first) along
/// with an honest error code describing why the hub could not serve.
pub async fn hub_directory_get_catalog_detailed(
    node_id: String,
) -> Result<FrbHubCatalogResult, String> {
    use crate::models::peer_book;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let db = hub_db()?;

    // Try to fetch fresh catalog from hub. An encrypted catalog (ADR-072)
    // is opened with the local identity's X25519 secret, when loaded.
    let hub_result = hub_directory_svc()
        .get_catalog(db, &node_id, identity_x25519_secret())
        .await;

    match hub_result {
        Ok(entries) => {
            tracing::debug!(
                "hub_directory_get_catalog: fetched {} entries, upserting cache",
                entries.len()
            );
            // Upsert into local cache and return with owner-side added_at
            let result = upsert_directory_catalog_cache(db, &node_id, &entries).await;
            Ok(FrbHubCatalogResult {
                entries: result,
                source: "hub".to_string(),
                error_code: None,
            })
        }
        Err(ref e) => {
            let error_code = hub_catalog_error_code(e);
            tracing::warn!(
                "hub_directory_get_catalog: hub fetch failed ({}, code={}), using cache",
                e,
                error_code
            );
            // Offline fallback: return cached entries
            let cached = peer_book::Entity::find()
                .filter(peer_book::Column::NodeId.eq(&node_id))
                .filter(peer_book::Column::PeerId.eq(0))
                .all(db)
                .await
                .unwrap_or_default();

            Ok(FrbHubCatalogResult {
                entries: cached
                    .into_iter()
                    .filter_map(|pb| {
                        pb.isbn.map(|isbn| FrbCatalogEntry {
                            isbn,
                            title: pb.title,
                            author: pb.author,
                            cover_url: pb.cover_url,
                            // Offline: trust the last `added_at` we received from the
                            // owner. Legacy cached rows (pre-added_at push) have None
                            // here, which correctly suppresses the "NEW" badge.
                            added_at: pb.added_at,
                        })
                    })
                    .collect(),
                source: "cache".to_string(),
                error_code: Some(error_code),
            })
        }
    }
}

/// Compatibility wrapper around [hub_directory_get_catalog_detailed] for
/// callers that only need the entries (directory browsing screens).
pub async fn hub_directory_get_catalog(node_id: String) -> Result<Vec<FrbCatalogEntry>, String> {
    hub_directory_get_catalog_detailed(node_id)
        .await
        .map(|r| r.entries)
}

#[cfg(test)]
mod hub_catalog_error_code_tests {
    use super::*;

    #[test]
    fn prefers_machine_code_from_hub_body() {
        let e = HubDirectoryError::Hub(
            403,
            r#"{"error":"Access requires an active follow relationship.","code":"follow_required"}"#
                .to_string(),
        );
        assert_eq!(hub_catalog_error_code(&e), "follow_required");
    }

    #[test]
    fn falls_back_to_http_status_for_older_hubs() {
        let e = HubDirectoryError::Hub(403, r#"{"error":"Catalog not available."}"#.to_string());
        assert_eq!(hub_catalog_error_code(&e), "http_403");
    }

    #[test]
    fn tolerates_non_json_bodies() {
        let e = HubDirectoryError::Hub(502, "Bad Gateway".to_string());
        assert_eq!(hub_catalog_error_code(&e), "http_502");
    }

    #[test]
    fn maps_transport_failures_to_network() {
        let e = HubDirectoryError::Network("connection refused".to_string());
        assert_eq!(hub_catalog_error_code(&e), "network");
    }

    #[test]
    fn maps_the_encrypted_catalog_failures_to_their_codes() {
        let e = HubDirectoryError::CatalogKeyUnavailable("no wrap".to_string());
        assert_eq!(hub_catalog_error_code(&e), "catalog_key_unavailable");
        let e = HubDirectoryError::CatalogInvalid("rollback".to_string());
        assert_eq!(hub_catalog_error_code(&e), "catalog_invalid");
    }
}

/// Additive merge of an incoming directory-catalog entry over the cached row.
/// An empty/None incoming field never erases cached knowledge: the hub
/// legitimately serves degraded (ISBN-only) entries when the owner runs an
/// older build (see `get_catalog`'s fallback), while a real metadata change
/// always carries a non-empty value. Erasing would be sticky — cache-only
/// loads would keep showing blank teasers even after the hub recovers.
fn merge_directory_entry(
    cached: &crate::models::peer_book::Model,
    entry: &CatalogEntry,
) -> CatalogEntry {
    CatalogEntry {
        isbn: entry.isbn.clone(),
        book_id: entry.book_id.clone(),
        title: if entry.title.is_empty() {
            cached.title.clone()
        } else {
            entry.title.clone()
        },
        author: entry.author.clone().or_else(|| cached.author.clone()),
        cover_url: entry.cover_url.clone().or_else(|| cached.cover_url.clone()),
        added_at: entry.added_at.clone().or_else(|| cached.added_at.clone()),
    }
}

/// Upserts directory catalog entries into peer_books cache (peer_id = 0 sentinel).
/// Returns entries enriched with the authoritative `added_at` from the owner
/// (carried on every CatalogEntry). `first_seen_at` is still populated for
/// legacy reasons (viewer-local timestamp) but is no longer used for the
/// "NEW" badge - `added_at` is the single source of truth now.
async fn upsert_directory_catalog_cache(
    db: &DatabaseConnection,
    node_id: &str,
    entries: &[CatalogEntry],
) -> Vec<FrbCatalogEntry> {
    use crate::models::peer_book;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, Set};

    let now = chrono::Utc::now().to_rfc3339();

    // Load existing cached entries for this directory library
    let existing = peer_book::Entity::find()
        .filter(peer_book::Column::NodeId.eq(node_id))
        .filter(peer_book::Column::PeerId.eq(0))
        .all(db)
        .await
        .unwrap_or_default();

    // Guard: an empty incoming catalog with a non-empty cache would wipe
    // every cached row in the prune pass below. The hub can legitimately
    // serve an empty catalog (a peer re-pushing right after a reinstall,
    // before importing its books), but this cache is the only offline
    // fallback for the library, so the destructive sync is skipped. Mirrors
    // the LAN guard in upsert_peer_books_cache.
    if entries.is_empty() && !existing.is_empty() {
        tracing::warn!(
            "upsert_directory_catalog_cache: node_id={} - incoming catalog empty but {} cached entries exist, skipping destructive prune",
            node_id,
            existing.len(),
        );
        return Vec::new();
    }

    // Index the cache by canonical ISBN key: valid ISBNs compare in their
    // ISBN-13 form (the same edition circulates as ISBN-10 on one side and
    // ISBN-13 on the other, so raw-string comparison would duplicate the
    // entry, miss the metadata update, and let the prune pass delete the row
    // stored under the other form), while unparseable values (empty or
    // malformed) keep their raw form unchanged and only ever match
    // themselves. The historical raw-form matching could cache the same book
    // twice, once per ISBN form; such duplicates collapse onto one key here: the shadowed
    // row's knowledge is folded additively into the kept row and the shadowed
    // row is deleted. The in-memory fold is never lost because every kept row
    // is persisted afterwards, either by the UPDATE branch (book still in the
    // catalog) or by the prune pass (book gone). Unparseable keys keep the
    // historical last-wins overwrite without deleting: two rows under the
    // same malformed ISBN may be different books, folding them would destroy
    // one.
    //
    // ISBN-less rows stay out of the map: they would all share the empty key,
    // so the map would keep one of them and the additive merge would fill
    // every ISBN-less book's missing cover and author from that one row. They
    // have no identity to match on, so they are rebuilt from the catalog on
    // every sync instead (deleted here, re-inserted from the entries below).
    let mut existing_map: std::collections::HashMap<String, peer_book::Model> =
        std::collections::HashMap::new();
    let mut shadowed_duplicate_ids: Vec<i32> = Vec::new();
    let mut isbnless_row_ids: Vec<i32> = Vec::new();
    for row in existing {
        let Some(raw_isbn) = row
            .isbn
            .clone()
            .filter(|isbn| !crate::utils::isbn::plain(isbn).is_empty())
        else {
            isbnless_row_ids.push(row.id);
            continue;
        };
        let canonical = crate::utils::isbn::to_isbn13(&raw_isbn);
        let key = canonical.clone().unwrap_or_else(|| raw_isbn.clone());
        match existing_map.entry(key) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(row);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                if canonical.is_some() {
                    let kept = slot.get_mut();
                    if kept.title.is_empty() {
                        kept.title = row.title.clone();
                    }
                    if kept.author.is_none() {
                        kept.author = row.author.clone();
                    }
                    if kept.cover_url.is_none() {
                        kept.cover_url = row.cover_url.clone();
                    }
                    if kept.added_at.is_none() {
                        kept.added_at = row.added_at.clone();
                    }
                    shadowed_duplicate_ids.push(row.id);
                } else {
                    slot.insert(row);
                }
            }
        }
    }
    let stale_ids: Vec<i32> = shadowed_duplicate_ids
        .into_iter()
        .chain(isbnless_row_ids)
        .collect();
    if !stale_ids.is_empty() {
        let _ = peer_book::Entity::delete_many()
            .filter(peer_book::Column::Id.is_in(stale_ids))
            .exec(db)
            .await;
    }

    let mut fresh_isbns = std::collections::HashSet::new();
    let mut result = Vec::with_capacity(entries.len());
    // New sentinel rows (peer_id = 0) are inserted in a single FK-isolated
    // batch after the loop, not inline, so the foreign_keys=OFF window stays on
    // a dedicated connection (see the batch block below). Tuple holds the
    // per-entry values: (title, isbn, author, cover_url, added_at).
    #[allow(clippy::type_complexity)]
    let mut to_insert: Vec<(
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = Vec::new();

    for entry in entries {
        if crate::utils::isbn::plain(&entry.isbn).is_empty() {
            // Its row was deleted above: insert it back with its own data only.
            to_insert.push((
                entry.title.clone(),
                entry.isbn.clone(),
                entry.author.clone(),
                entry.cover_url.clone(),
                entry.added_at.clone(),
            ));
            result.push(FrbCatalogEntry {
                isbn: entry.isbn.clone(),
                title: entry.title.clone(),
                author: entry.author.clone(),
                cover_url: entry.cover_url.clone(),
                added_at: entry.added_at.clone(),
            });
            continue;
        }
        let canonical = crate::utils::isbn::to_isbn13(&entry.isbn);
        let entry_is_valid_isbn = canonical.is_some();
        let entry_key = canonical.unwrap_or_else(|| entry.isbn.clone());
        // A catalog listing the same book under both ISBN forms would
        // re-create the duplicate the fold above just cleaned, so only its
        // first occurrence is processed. Unparseable keys are exempt: two
        // entries under the same malformed ISBN may be different books.
        if !fresh_isbns.insert(entry_key.clone()) && entry_is_valid_isbn {
            continue;
        }

        if let Some(existing_entry) = existing_map.get(&entry_key) {
            // UPDATE: additive refresh (see `merge_directory_entry`) + owner-side
            // added_at. `first_seen_at` stays untouched for any legacy reader
            // that still consults it.
            let merged = merge_directory_entry(existing_entry, entry);
            let mut active: peer_book::ActiveModel = existing_entry.clone().into();
            active.title = Set(merged.title.clone());
            active.author = Set(merged.author.clone());
            active.cover_url = Set(merged.cover_url.clone());
            active.added_at = Set(merged.added_at.clone());
            active.synced_at = Set(now.clone());
            let _ = active.update(db).await;

            result.push(FrbCatalogEntry {
                isbn: merged.isbn,
                title: merged.title,
                author: merged.author,
                cover_url: merged.cover_url,
                added_at: merged.added_at,
            });
        } else {
            // INSERT: collect for a single FK-isolated batch after the loop
            // (see the dedicated-connection block below). The sentinel row
            // carries peer_id = 0 (no matching peers row), summary = NULL,
            // synced_at = first_seen_at = now, notified_at = NULL (not yet
            // notified); owned/available_copies fall back to the column
            // defaults. added_at is the owner's broadcast timestamp (the "NEW"
            // badge source).
            to_insert.push((
                entry.title.clone(),
                entry.isbn.clone(),
                entry.author.clone(),
                entry.cover_url.clone(),
                entry.added_at.clone(),
            ));

            result.push(FrbCatalogEntry {
                isbn: entry.isbn.clone(),
                title: entry.title.clone(),
                author: entry.author.clone(),
                cover_url: entry.cover_url.clone(),
                added_at: entry.added_at.clone(),
            });
        }
    }

    // Insert the freshly-seen sentinel rows on a dedicated connection so the
    // foreign_keys=OFF window is isolated. Directory entries reference no real
    // peer, so the insert needs FK enforcement off; disabling it on a pooled
    // connection could leak (a later delete reusing that connection would skip
    // its ON DELETE CASCADE and orphan rows, the foreign-key cascade-orphan
    // root cause). A checked-out connection is invisible to concurrent operations
    // and is restored to ON before it returns to the pool.
    if !to_insert.is_empty() {
        match db.get_sqlite_connection_pool().acquire().await {
            Ok(mut conn) => {
                let _ = sqlx::query("PRAGMA foreign_keys = OFF")
                    .execute(&mut *conn)
                    .await;
                for (title, isbn, author, cover_url, added_at) in &to_insert {
                    // An ISBN-less row can match no wish, and it is re-inserted
                    // on every sync: born notified, it skips the wishlist pass
                    // instead of costing it one update per row each time.
                    let notified_at = crate::utils::isbn::plain(isbn)
                        .is_empty()
                        .then_some(now.as_str());
                    // remote_book_id is TEXT: the sentinel id must be written
                    // as text, an integer value in that column breaks every
                    // `String` decode of the row (migration 095).
                    if let Err(e) = sqlx::query(
                        "INSERT INTO peer_books \
                         (peer_id, remote_book_id, title, isbn, author, cover_url, \
                          summary, synced_at, node_id, first_seen_at, added_at, notified_at) \
                         VALUES (0, '0', ?, ?, ?, ?, NULL, ?, ?, ?, ?, ?)",
                    )
                    .bind(title.as_str())
                    .bind(crate::utils::isbn::plain(isbn).as_str())
                    .bind(author.as_deref())
                    .bind(cover_url.as_deref())
                    .bind(now.as_str())
                    .bind(node_id)
                    .bind(now.as_str())
                    .bind(added_at.as_deref())
                    .bind(notified_at)
                    .execute(&mut *conn)
                    .await
                    {
                        tracing::warn!("catalog cache insert failed for {isbn}: {e}");
                    }
                }
                // Restore enforcement before this connection rejoins the pool,
                // so no pooled connection ever lingers with FK disabled.
                let _ = sqlx::query("PRAGMA foreign_keys = ON")
                    .execute(&mut *conn)
                    .await;
            }
            Err(e) => {
                tracing::warn!("catalog cache: failed to acquire dedicated connection: {e}");
            }
        }
    }

    // Delete entries no longer in the catalog. Both sides compare in the
    // canonical key form (`existing_map` keys and `fresh_isbns` alike):
    // pruning on raw forms would delete a row still in the catalog but cached
    // under the other ISBN form.
    for (isbn_key, entry) in &existing_map {
        if !fresh_isbns.contains(isbn_key) {
            let _ = peer_book::Entity::delete_by_id(entry.id).exec(db).await;
        }
    }

    // Check un-notified entries for wishlist matches + emit "wishlist_match"
    // notification. Uses notified_at IS NULL instead of tracking inserts in
    // memory, so that notification dedup survives notification pruning (TTL/cap).
    // Only owned entries qualify (same rule as the peer-sync pass): a non-owned
    // entry is not borrowable and must not trigger a wishlist match.
    let unnotified = peer_book::Entity::find()
        .filter(peer_book::Column::NodeId.eq(node_id))
        .filter(peer_book::Column::PeerId.eq(0))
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

        if !new_isbns.is_empty() {
            // Resolve peer by library_uuid so we use the same ref_id as peer-sync
            // (avoids duplicate wishlist_match notifications from both paths)
            use crate::models::peer;
            let matching_peer = peer::Entity::find()
                .filter(peer::Column::LibraryUuid.eq(node_id))
                .one(db)
                .await
                .ok()
                .flatten();
            let display_name = matching_peer
                .as_ref()
                .map(|p| p.name.clone())
                .unwrap_or_else(|| node_id.to_string());
            let peer_ref_id = matching_peer
                .as_ref()
                .map(|p| p.id.to_string())
                .unwrap_or_else(|| format!("dir:{node_id}"));
            crate::services::notification_service::check_wishlist_matches(
                db,
                &new_isbns,
                &display_name,
                "peer",
                &peer_ref_id,
            )
            .await;
        }

        // Mark all un-notified entries as notified
        for pb in unnotified {
            let mut active: peer_book::ActiveModel = pb.into();
            active.notified_at = Set(Some(now.clone()));
            let _ = active.update(db).await;
        }
    }

    result
}
