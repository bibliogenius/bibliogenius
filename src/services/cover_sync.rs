//! File-backed custom-cover transport for account sync (ADR-046).
//!
//! cr-sqlite replicates the `books` row, including the normalized `cover_url`,
//! but not the cover file itself. A custom cover (a photo the user took, stored
//! as `<uuid>.jpg` in the `covers/` directory) only exists on the device that
//! captured it, so a secondary device shows a placeholder until the bytes arrive.
//!
//! This module is the production [`CoverSource`]/[`CoverSink`] pair wired into the
//! account-sync cycle: the source reads this device's local covers and re-encodes
//! each to fit a lane blob; the sink writes a received cover under the book's uuid
//! so the existing resolver finds it once the already-replicated `cover_url` row
//! lands. The covers directory is injected by the caller (the FFI entrypoint),
//! keeping this service free of any dependency on the `api` layer.

use std::path::PathBuf;

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QuerySelect};

use crate::infrastructure::cover_sync_state;
use crate::models::book;
use crate::services::account_lan_service::{CoverBatch, LanCovers};
use crate::services::account_sync_engine::{
    COVER_ENTITY_TYPE, CoverSink, CoverSource, OutboundCover, SyncError, cover_beats,
};
use crate::utils::cover_image;
use crate::utils::cover_url;
use async_trait::async_trait;

/// True when `uuid` is safe to use as a single path component: no separators, no
/// `..`, non-empty. A cover lane is authored by one of the user's own authorized
/// devices, but the sink writes to disk from network-delivered data, so we never
/// let the uuid escape the covers directory (defense in depth).
fn is_safe_uuid(uuid: &str) -> bool {
    !uuid.is_empty()
        && uuid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Held while a received cover is noted and put in place, and while the covers this device
/// authored are told apart from the received ones. Between the note and the rename the old
/// file matches no note and reads as the user's own: a peer served at that moment, without
/// the session lock (ADR-075, phase 2), would get it back as this device's, or have it
/// redated as such.
static COVER_ORIGIN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Reads this device's local custom covers and re-encodes them for transport.
pub struct DbCoverSource {
    db: DatabaseConnection,
    covers_dir: PathBuf,
}

impl DbCoverSource {
    pub fn new(db: DatabaseConnection, covers_dir: PathBuf) -> Self {
        Self { db, covers_dir }
    }

    /// Record that the given `(book_uuid, file_mtime)` covers pushed successfully,
    /// so a later [`Self::pending_covers`] skips re-encoding and re-uploading them
    /// while unchanged (ADR-046 dedup). The caller invokes this only after the
    /// whole sync cycle succeeds (mirroring the row-push watermark): a failed push
    /// leaves the covers un-recorded so they are retried next cycle.
    pub async fn mark_pushed(&self, pushed: &[(String, i64)]) -> Result<(), SyncError> {
        cover_sync_state::mark_synced_many(&self.db, pushed)
            .await
            .map_err(|e| SyncError::State(format!("record {} pushed covers: {e}", pushed.len())))
    }
}

/// One custom cover file of a book of this library, as found on disk.
struct LocalCover {
    uuid: String,
    path: PathBuf,
    /// The file's mtime in epoch seconds: the cover's freshness clock (its lane HLC).
    mtime: i64,
}

/// Every book with a cover value, as `(uuid, cover_url)`. Cheap: the identity and the
/// cover column only.
async fn cover_rows(db: &DatabaseConnection) -> Result<Vec<(String, Option<String>)>, SyncError> {
    book::Entity::find()
        .select_only()
        .column(book::Column::Id)
        .column(book::Column::CoverUrl)
        .filter(book::Column::CoverUrl.is_not_null())
        .into_tuple()
        .all(db)
        .await
        .map_err(|e| SyncError::State(format!("scan covers: {e}")))
}

/// The device-local covers among `rows` (a bare `<uuid>.jpg`, not an http or `/api`
/// value) whose file exists. Blocking: it stats every file.
fn local_covers(
    rows: Vec<(String, Option<String>)>,
    covers_dir: &std::path::Path,
) -> Vec<LocalCover> {
    let mut out = Vec::new();
    for (uuid, cover_url_val) in rows {
        let Some(stored) = cover_url_val else {
            continue;
        };
        if !cover_url::is_local_cover(&stored) || !is_safe_uuid(&uuid) {
            continue;
        }
        let path = covers_dir.join(cover_url::local_cover_filename(&uuid));
        // cover_url says local but the file may be absent (e.g. not yet received
        // from the originating device): nothing to push.
        let Some(mtime) = file_mtime(&path) else {
            continue;
        };
        out.push(LocalCover { uuid, path, mtime });
    }
    out
}

/// The cover file's mtime in epoch seconds, `None` when it cannot be read. Freshness
/// clock: it advances when the user replaces the photo, so the receiver rewrites only
/// on a real change.
fn file_mtime(path: &std::path::Path) -> Option<i64> {
    let meta = std::fs::metadata(path).ok()?;
    Some(
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    )
}

/// Read a cover file and re-encode it to fit a lane blob, or say why not.
fn encode_cover(cover: &LocalCover) -> Option<Vec<u8>> {
    let raw = match std::fs::read(&cover.path) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(book = %cover.uuid, error = %e, "failed to read custom cover");
            return None;
        }
    };
    match cover_image::resize_to_jpeg_thumbnail_for_sync(&raw) {
        Ok(Some(bytes)) => Some(bytes),
        Ok(None) => {
            tracing::warn!(
                book = %cover.uuid,
                "custom cover too large to fit a sync lane after re-encode; peer keeps a placeholder"
            );
            None
        }
        Err(e) => {
            tracing::warn!(book = %cover.uuid, error = %e, "failed to re-encode custom cover for sync");
            None
        }
    }
}

#[async_trait]
impl CoverSource for DbCoverSource {
    async fn pending_covers(&self) -> Result<Vec<OutboundCover>, SyncError> {
        // Pull just the identity + cover_url of every book with a cover, then keep
        // the device-local ones.
        let rows = cover_rows(&self.db).await?;

        // Dedup state: the last mtime we already pushed (or received) per book. A
        // cover whose file mtime is unchanged is skipped BEFORE the costly re-read
        // and re-encode, so the periodic auto-sync does not churn every cover each
        // cycle (ADR-046). Loaded once here on the async side, then moved into the
        // blocking scan.
        let synced = cover_sync_state::synced_mtimes(&self.db)
            .await
            .map_err(|e| SyncError::State(format!("load cover dedup state: {e}")))?;

        let covers_dir = self.covers_dir.clone();
        // File reads + JPEG re-encodes are blocking and CPU-bound; keep them off the
        // async runtime (the account-sync build runs a single-connection pool).
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            for cover in local_covers(rows, &covers_dir) {
                // Already synced at this exact mtime: skip the re-read/re-encode.
                if synced.get(&cover.uuid) == Some(&cover.mtime) {
                    continue;
                }
                if let Some(bytes) = encode_cover(&cover) {
                    out.push(OutboundCover {
                        book_uuid: cover.uuid,
                        bytes,
                        hlc: cover.mtime,
                    });
                }
            }
            out
        })
        .await
        .map_err(|e| SyncError::State(format!("cover scan task: {e}")))
    }

    async fn received_cover_books(&self) -> Result<Vec<String>, SyncError> {
        let rows = cover_rows(&self.db).await?;
        let received = cover_sync_state::received_mtimes(&self.db)
            .await
            .map_err(|e| SyncError::State(format!("load received covers: {e}")))?;
        let covers_dir = self.covers_dir.clone();
        let files = tokio::task::spawn_blocking(move || local_covers(rows, &covers_dir))
            .await
            .map_err(|e| SyncError::State(format!("cover scan task: {e}")))?;
        // Received, and untouched since: a file replaced here is the user's own.
        Ok(files
            .into_iter()
            .filter(|c| received.get(&c.uuid) == Some(&c.mtime))
            .map(|c| c.uuid)
            .collect())
    }

    async fn received_cover(&self, book_uuid: &str) -> Result<Option<Vec<u8>>, SyncError> {
        let Some(cover) = self.cover_file(book_uuid) else {
            return Ok(None);
        };
        // A received file holds the bytes of the lane it came from, already fit for a
        // lane: they are passed on untouched, so every device ends with the same file
        // whichever lane brought it. They must still be a whole image: a file cut
        // short by a stop would be written as is by its receivers, which never ask
        // for it again. The decoder alone does not tell, it reads a JPEG cut anywhere
        // after its headers, hence the end marker. Anything else goes through the
        // encoder, which gives up on what it cannot read.
        const JPEG_END: [u8; 2] = [0xFF, 0xD9];
        tokio::task::spawn_blocking(move || match std::fs::read(&cover.path) {
            Ok(bytes)
                if bytes.len() <= cover_image::COVER_SYNC_CAP_BYTES
                    && bytes.ends_with(&JPEG_END)
                    && image::load_from_memory(&bytes).is_ok() =>
            {
                Some(bytes)
            }
            _ => encode_cover(&cover),
        })
        .await
        .map_err(|e| SyncError::State(format!("cover read task: {e}")))
    }
}

impl DbCoverSource {
    /// The cover file of `book_uuid` as found on disk, whatever its origin.
    fn cover_file(&self, book_uuid: &str) -> Option<LocalCover> {
        if !is_safe_uuid(book_uuid) {
            return None;
        }
        let path = self
            .covers_dir
            .join(cover_url::local_cover_filename(book_uuid));
        let mtime = file_mtime(&path)?;
        Some(LocalCover {
            uuid: book_uuid.to_string(),
            path,
            mtime,
        })
    }
}

/// The covers this device serves to the other devices of its account over the local
/// network (ADR-075, "Before PR 2", point 3): the ones it authored, never a cover it
/// received (serving those echoes them back to their author, who would rewrite the
/// file with a thumbnail compressed twice).
pub struct DbLanCovers {
    db: DatabaseConnection,
    covers_dir: PathBuf,
}

impl DbLanCovers {
    pub fn new(db: DatabaseConnection, covers_dir: PathBuf) -> Self {
        Self { db, covers_dir }
    }

    /// The local covers `serves` lets through. Rows with no recorded origin read as
    /// authored here: [`resolve_cover_origins`] settles them when the account opens.
    async fn authored_files(&self) -> Result<Vec<LocalCover>, SyncError> {
        let rows = cover_rows(&self.db).await?;
        let received = cover_sync_state::received_mtimes(&self.db)
            .await
            .map_err(|e| SyncError::State(format!("load received covers: {e}")))?;
        let covers_dir = self.covers_dir.clone();
        let files = tokio::task::spawn_blocking(move || local_covers(rows, &covers_dir))
            .await
            .map_err(|e| SyncError::State(format!("cover scan task: {e}")))?;
        Ok(files
            .into_iter()
            .filter(|c| cover_sync_state::serves(&received, &c.uuid, c.mtime))
            .collect())
    }
}

#[async_trait]
impl LanCovers for DbLanCovers {
    async fn authored(&self) -> Result<Vec<(String, i64)>, SyncError> {
        let _origins = COVER_ORIGIN.lock().await;
        let mut list: Vec<(String, i64)> = self
            .authored_files()
            .await?
            .into_iter()
            .map(|c| (c.uuid, c.mtime))
            .collect();
        list.sort();
        Ok(list)
    }

    async fn read(&self, book_uuids: &[String], max_bytes: usize) -> Result<CoverBatch, SyncError> {
        // Held until the bytes are read: they must be those of the file judged authored.
        let _origins = COVER_ORIGIN.lock().await;
        let mut by_uuid: std::collections::HashMap<String, LocalCover> = self
            .authored_files()
            .await?
            .into_iter()
            .map(|c| (c.uuid.clone(), c))
            .collect();
        let wanted = book_uuids.to_vec();
        // Re-encoding is CPU-bound and reads files: off the async runtime.
        tokio::task::spawn_blocking(move || {
            let mut covers = Vec::new();
            let mut deferred = Vec::new();
            let mut total = 0usize;
            for (i, uuid) in wanted.iter().enumerate() {
                // The page is closed once it reaches the cap; the cover that crosses it
                // stays, so one large cover still goes through alone.
                if total >= max_bytes {
                    deferred.extend(wanted[i..].iter().cloned());
                    break;
                }
                // A cover this device does not serve (not its own, not on disk) is
                // dropped, not deferred: asking again would get the same answer.
                let Some(cover) = by_uuid.remove(uuid) else {
                    continue;
                };
                if let Some(bytes) = encode_cover(&cover) {
                    total += bytes.len();
                    covers.push(OutboundCover {
                        book_uuid: cover.uuid,
                        bytes,
                        hlc: cover.mtime,
                    });
                }
            }
            CoverBatch { covers, deferred }
        })
        .await
        .map_err(|e| SyncError::State(format!("cover read task: {e}")))
    }
}

/// Writes a custom cover received from another device under the book's uuid.
pub struct FsCoverSink {
    db: DatabaseConnection,
    covers_dir: PathBuf,
}

impl FsCoverSink {
    pub fn new(db: DatabaseConnection, covers_dir: PathBuf) -> Self {
        Self { db, covers_dir }
    }
}

#[async_trait]
impl CoverSink for FsCoverSink {
    async fn write_cover(&self, book_uuid: &str, bytes: &[u8], _hlc: i64) -> Result<(), SyncError> {
        if !is_safe_uuid(book_uuid) {
            // Never let a malformed uuid from a lane escape the covers directory.
            tracing::warn!(book = %book_uuid, "skipping cover with an unsafe uuid");
            return Ok(());
        }
        let dir = self.covers_dir.clone();
        let uuid = book_uuid.to_string();
        let bytes = bytes.to_vec();
        // The file is written under a temp name first, so a reader never observes a
        // half-written cover, and renamed over the target last.
        //
        // The row that records it as received is written BETWEEN the two, with the time of
        // the temp file: a rename keeps a file's time, so this is the time the cover will
        // have, the receiver's write time and not the sender's, which is what the next
        // `pending_covers` scan reads (so the cover is not bounced back to its sender, the
        // A->B->A echo). Recording it after the rename left a window where a stop made a
        // received cover read as the user's own, dated by its reception, and it would then
        // beat any genuinely more recent cover of another device. In this order a stop
        // leaves, at worst, a row with no file at that time, which reads as nothing.
        let (tmp_path, final_path, written_mtime) = tokio::task::spawn_blocking(
            move || -> std::io::Result<(std::path::PathBuf, std::path::PathBuf, i64)> {
                std::fs::create_dir_all(&dir)?;
                let final_path = dir.join(cover_url::local_cover_filename(&uuid));
                let tmp_path = dir.join(format!("{uuid}.jpg.tmp"));
                std::fs::write(&tmp_path, &bytes)?;
                let mtime = file_mtime(&tmp_path).ok_or_else(|| {
                    std::io::Error::other("the cover just written cannot be read back")
                })?;
                Ok((tmp_path, final_path, mtime))
            },
        )
        .await
        .map_err(|e| SyncError::State(format!("cover write task: {e}")))?
        .map_err(|e| SyncError::State(format!("write cover {book_uuid}: {e}")))?;
        let _origins = COVER_ORIGIN.lock().await;
        let before = cover_sync_state::row_of(&self.db, book_uuid)
            .await
            .map_err(|e| SyncError::State(format!("read the cover note {book_uuid}: {e}")))?;
        cover_sync_state::mark_received(&self.db, book_uuid, written_mtime)
            .await
            .map_err(|e| SyncError::State(format!("record received cover {book_uuid}: {e}")))?;
        let cleanup = tmp_path.clone();
        let placed = tokio::task::spawn_blocking(move || {
            std::fs::rename(&tmp_path, &final_path).inspect_err(|_| {
                let _ = std::fs::remove_file(&cleanup);
            })
        })
        .await
        .map_err(|e| SyncError::State(format!("cover write task: {e}")))?;
        if let Err(e) = placed {
            // The file still on disk is not the one the note describes: without this it
            // would read as a photo the user put there.
            if let Err(undo) = cover_sync_state::restore_row(&self.db, book_uuid, before).await {
                tracing::warn!(book = %book_uuid, error = %undo, "could not undo the note of a cover that was not put in place");
            }
            return Err(SyncError::State(format!("write cover {book_uuid}: {e}")));
        }
        Ok(())
    }

    /// The file time of the cover this device holds when the device put it there
    /// itself: the same test that decides which covers it serves to its peers. A
    /// received cover, untouched since it was written, has none: its date is its
    /// lane's.
    async fn local_cover_hlc(&self, book_uuid: &str) -> Result<Option<i64>, SyncError> {
        if !is_safe_uuid(book_uuid) {
            return Ok(None);
        }
        let path = self
            .covers_dir
            .join(cover_url::local_cover_filename(book_uuid));
        let Some(mtime) = tokio::task::spawn_blocking(move || file_mtime(&path))
            .await
            .map_err(|e| SyncError::State(format!("cover stat task: {e}")))?
        else {
            return Ok(None);
        };
        let received = cover_sync_state::received_mtime(&self.db, book_uuid)
            .await
            .map_err(|e| SyncError::State(format!("load received cover {book_uuid}: {e}")))?;
        // Received at this very mtime and untouched since: not its own.
        Ok((received != Some(mtime)).then_some(mtime))
    }
}

/// Settle the origin of the covers recorded before the `received` column existed
/// (ADR-075, "Before PR 2", point 3). Returns how many rows were settled.
///
/// A row counts as received when this device already holds a floor for that cover
/// under another device: the floor is only written when a lane of that cover was
/// applied. Counting it as authored instead would let the device serve a received
/// cover as its own, and the author's original would be replaced by a thumbnail
/// compressed twice. A row with no such floor is this device's own.
///
/// It needs the trousseau because the key of a cover lane is an HMAC under the
/// account key; run it once the account is open, before anything is served. Joining
/// an account clears the floors, so a row still unresolved after a join reads as
/// authored: the origin is only recoverable while the floors are still there.
pub async fn resolve_cover_origins(
    db: &DatabaseConnection,
    bundle: &crate::crypto::account_keys::AccountKeyBundle,
    account_id: &str,
    own_device_id: &str,
) -> Result<usize, SyncError> {
    use sea_orm::{ConnectionTrait, Statement};

    let unresolved = cover_sync_state::unresolved_origins(db)
        .await
        .map_err(|e| SyncError::State(format!("read unresolved cover origins: {e}")))?;
    if unresolved.is_empty() {
        return Ok(0);
    }
    let rows = db
        .query_all(Statement::from_sql_and_values(
            db.get_database_backend(),
            "SELECT DISTINCT opaque_id FROM account_lane_hlc \
             WHERE account_id = ? AND device_id <> ?",
            [account_id.into(), own_device_id.into()],
        ))
        .await
        .map_err(|e| SyncError::State(format!("read lane floors: {e}")))?;
    let floors: std::collections::HashSet<String> = rows
        .iter()
        .map(|r| r.try_get("", "opaque_id"))
        .collect::<Result<_, _>>()
        .map_err(|e| SyncError::State(format!("read lane floors: {e}")))?;

    let origins: Vec<(String, bool)> = unresolved
        .into_iter()
        .map(|uuid| {
            let held = floors.contains(&bundle.opaque_id_b64(COVER_ENTITY_TYPE, &uuid));
            (uuid, held)
        })
        .collect();
    cover_sync_state::set_origins(db, &origins)
        .await
        .map_err(|e| SyncError::State(format!("settle cover origins: {e}")))?;
    Ok(origins.len())
}

/// The last second (end of year 9999) a cover may be dated at. A date from a peer past it
/// is a broken clock: following it would overflow a file time.
const MAX_DATE_SECS: i64 = 253_402_300_799;

/// Date the covers this device put on a book after the best one it received for that
/// book, when the file's own time falls before it.
///
/// A photo is dated by its file. A device whose clock runs behind replaces a cover it
/// received with one dated before it: every other device refuses the newer photo by the
/// rule, and this one keeps it, so the account shows two covers with no error. The photo
/// the user has just put is the latest for them: its file is dated one second after the
/// one it replaces, the same time that is then offered to the hub and to the local
/// network. It also frees a book whose cover was dated in the future by a clock ahead,
/// which nobody could replace. Returns how many files were redated.
///
/// Run before the covers are read to be pushed or served. Floors under this device's own
/// id are its own push read back, not a cover received.
pub async fn date_covers_after_received(
    db: &DatabaseConnection,
    covers_dir: &std::path::Path,
    bundle: &crate::crypto::account_keys::AccountKeyBundle,
    account_id: &str,
    own_device_id: &str,
) -> Result<usize, SyncError> {
    use sea_orm::{ConnectionTrait, Statement};

    let _origins = COVER_ORIGIN.lock().await;
    let rows = cover_rows(db).await?;
    let received = cover_sync_state::received_mtimes(db)
        .await
        .map_err(|e| SyncError::State(format!("load received covers: {e}")))?;
    let dir = covers_dir.to_path_buf();
    let authored: Vec<LocalCover> = tokio::task::spawn_blocking(move || local_covers(rows, &dir))
        .await
        .map_err(|e| SyncError::State(format!("cover scan task: {e}")))?
        .into_iter()
        .filter(|c| cover_sync_state::serves(&received, &c.uuid, c.mtime))
        .collect();
    if authored.is_empty() {
        return Ok(0);
    }

    // The best floor under another device, per lane: the cover this device holds from the
    // account.
    let floors = db
        .query_all(Statement::from_sql_and_values(
            db.get_database_backend(),
            "SELECT opaque_id, last_hlc, device_id FROM account_lane_hlc \
             WHERE account_id = ? AND device_id <> ?",
            [account_id.into(), own_device_id.into()],
        ))
        .await
        .map_err(|e| SyncError::State(format!("read lane floors: {e}")))?;
    let mut best: std::collections::HashMap<String, (i64, String)> =
        std::collections::HashMap::new();
    for row in &floors {
        let read = |e: sea_orm::DbErr| SyncError::State(format!("read lane floors: {e}"));
        let lane: String = row.try_get("", "opaque_id").map_err(read)?;
        let hlc: i64 = row.try_get("", "last_hlc").map_err(read)?;
        let device: String = row.try_get("", "device_id").map_err(read)?;
        let entry = best.entry(lane).or_insert((hlc, device.clone()));
        if (hlc, device.as_str()) > (entry.0, entry.1.as_str()) {
            *entry = (hlc, device);
        }
    }

    let mut redate = Vec::new();
    for cover in authored {
        let lane = bundle.opaque_id_b64(COVER_ENTITY_TYPE, &cover.uuid);
        if let Some((held_hlc, held_device)) = best.get(&lane)
            && cover_beats(*held_hlc, held_device, cover.mtime, own_device_id)
        {
            if *held_hlc > MAX_DATE_SECS {
                tracing::warn!(book = %cover.uuid, "the cover held is dated past any clock; not dated after it");
                continue;
            }
            redate.push((cover.path, *held_hlc + 1));
        }
    }
    let count = redate.len();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        for (path, secs) in redate {
            let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs.max(0) as u64);
            std::fs::File::options()
                .write(true)
                .open(&path)?
                .set_modified(at)?;
        }
        Ok(())
    })
    .await
    .map_err(|e| SyncError::State(format!("cover redate task: {e}")))?
    .map_err(|e| SyncError::State(format!("redate a cover: {e}")))?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::init_db;

    async fn db() -> DatabaseConnection {
        init_db("sqlite::memory:").await.expect("init db")
    }

    #[test]
    fn rejects_unsafe_uuids() {
        assert!(is_safe_uuid("0190f5a2-1234-7abc-8def-0123456789ab"));
        assert!(is_safe_uuid("book_1"));
        assert!(!is_safe_uuid(""));
        assert!(!is_safe_uuid("../etc/passwd"));
        assert!(!is_safe_uuid("a/b"));
        assert!(!is_safe_uuid("a.b"));
    }

    #[tokio::test]
    async fn sink_writes_cover_under_uuid_filename() {
        let db = db().await;
        let dir = std::env::temp_dir().join(format!("bg_cover_sink_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sink = FsCoverSink::new(db.clone(), dir.clone());

        sink.write_cover("test-uuid-1", b"JPEGDATA", 42)
            .await
            .unwrap();

        let written = std::fs::read(dir.join("test-uuid-1.jpg")).unwrap();
        assert_eq!(written, b"JPEGDATA");
        // No temp file left behind.
        assert!(!dir.join("test-uuid-1.jpg.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sink_records_received_cover_in_dedup_state() {
        // A received cover must be recorded so this device never bounces it back
        // to the sender (the A->B->A echo).
        let db = db().await;
        let dir = std::env::temp_dir().join(format!("bg_cover_echo_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sink = FsCoverSink::new(db.clone(), dir.clone());

        sink.write_cover("book-echo", b"JPEGDATA", 99)
            .await
            .unwrap();

        let synced = cover_sync_state::synced_mtimes(&db).await.unwrap();
        let written_mtime = std::fs::metadata(dir.join("book-echo.jpg"))
            .unwrap()
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap();
        // Recorded under the local write mtime (not the sender's hlc of 99), which
        // is exactly what `pending_covers` will read back and skip on.
        assert_eq!(synced.get("book-echo"), Some(&written_mtime));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sink_skips_unsafe_uuid_without_writing() {
        let db = db().await;
        let dir = std::env::temp_dir().join(format!("bg_cover_sink_unsafe_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sink = FsCoverSink::new(db.clone(), dir.clone());

        // Must not create anything and must not error the sync cycle.
        sink.write_cover("../escape", b"x", 1).await.unwrap();
        assert!(!dir.join("../escape.jpg").exists());
        // And nothing recorded for an unsafe uuid.
        assert!(
            cover_sync_state::synced_mtimes(&db)
                .await
                .unwrap()
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn source_skips_a_cover_already_synced_at_the_same_mtime() {
        let db = db().await;
        let dir = std::env::temp_dir().join(format!("bg_cover_dedup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // A book whose cover is a local custom photo `<uuid>.jpg`.
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};
        let uuid = "book-dedup-1";
        book::ActiveModel {
            id: Set(uuid.to_string()),
            title: Set("T".to_string()),
            reading_status: Set("to_read".to_string()),
            owned: Set(true),
            private: Set(false),
            created_at: Set("2026-06-30T00:00:00Z".to_string()),
            updated_at: Set("2026-06-30T00:00:00Z".to_string()),
            cover_url: Set(Some(format!("{uuid}.jpg"))),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        // A real (decodable) JPEG so the re-encode step keeps it; the dedup logic
        // under test runs only on covers that survive re-encoding.
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            120,
            180,
            image::Rgb([10, 20, 30]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut jpeg),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
        std::fs::write(dir.join(format!("{uuid}.jpg")), &jpeg).unwrap();

        let source = DbCoverSource::new(db.clone(), dir.clone());

        // First scan: the cover is new, so it is produced for push.
        let first = source.pending_covers().await.unwrap();
        assert_eq!(first.len(), 1, "new cover should be pushed");
        let mtime = first[0].hlc;

        // Simulate a successful push recording the dedup state.
        source
            .mark_pushed(&[(uuid.to_string(), mtime)])
            .await
            .unwrap();

        // Second scan, file unchanged: skipped (no re-encode, no push).
        let second = source.pending_covers().await.unwrap();
        assert!(second.is_empty(), "unchanged cover must be skipped");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_sink_records_the_cover_as_received() {
        let db = db().await;
        let dir = std::env::temp_dir().join(format!("bg_cover_origin_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sink = FsCoverSink::new(db.clone(), dir.clone());

        sink.write_cover("book-r", b"JPEGDATA", 42).await.unwrap();

        let received = cover_sync_state::received_mtimes(&db).await.unwrap();
        let mtime = received
            .get("book-r")
            .copied()
            .expect("recorded as received");
        assert_eq!(
            cover_sync_state::synced_mtimes(&db).await.unwrap()["book-r"],
            mtime
        );
        assert!(!cover_sync_state::serves(&received, "book-r", mtime));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_sink_dates_only_a_cover_put_on_the_device_by_its_file() {
        let db = db().await;
        let dir = std::env::temp_dir().join(format!("bg_cover_local_hlc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sink = FsCoverSink::new(db.clone(), dir.clone());
        assert_eq!(
            sink.local_cover_hlc("book-l").await.unwrap(),
            None,
            "no file"
        );

        // Received: the file is as recent as its reception, and says nothing.
        sink.write_cover("book-l", b"JPEGDATA", 42).await.unwrap();
        assert_eq!(sink.local_cover_hlc("book-l").await.unwrap(), None);

        // The user replaces the photo afterwards: the file's time counts.
        let replaced = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(dir.join("book-l.jpg"))
            .unwrap()
            .set_modified(replaced)
            .unwrap();
        let expected = replaced
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert_eq!(
            sink.local_cover_hlc("book-l").await.unwrap(),
            Some(expected)
        );

        // A photo this device never recorded is its own.
        std::fs::write(dir.join("book-own.jpg"), b"x").unwrap();
        assert!(sink.local_cover_hlc("book-own").await.unwrap().is_some());
        // And a uuid that is not a file name is nobody's.
        assert_eq!(sink.local_cover_hlc("../x").await.unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_row_older_than_the_column_is_received_only_with_a_floor_under_another_device() {
        use crate::crypto::account_keys::AccountKeyBundle;
        use crate::services::account_sync_engine::{DbSyncStateStore, SyncStateStore};

        let db = db().await;
        let bundle = AccountKeyBundle::generate();
        let store = DbSyncStateStore::new(db.clone());
        for uuid in ["from-peer", "own", "own-echoed", "other-type", "settled"] {
            sea_orm::ConnectionTrait::execute_unprepared(
                &db,
                &format!(
                    "INSERT INTO cover_sync_state (book_uuid, file_mtime) VALUES ('{uuid}', 10)"
                ),
            )
            .await
            .unwrap();
        }
        cover_sync_state::mark_synced(&db, "settled", 10)
            .await
            .unwrap();
        let oid = |kind: &str, uuid: &str| bundle.opaque_id_b64(kind, uuid);
        // A cover lane applied from another device: this one was received.
        store
            .set_lane_hlc("acct-1", &oid("cover", "from-peer"), "devB", 5)
            .await
            .unwrap();
        // A floor under this device's own id is its own push read back, not a reception.
        store
            .set_lane_hlc("acct-1", &oid("cover", "own-echoed"), "devA", 5)
            .await
            .unwrap();
        // A floor for the book's row, not its cover.
        store
            .set_lane_hlc("acct-1", &oid("book", "other-type"), "devB", 5)
            .await
            .unwrap();
        // Another account's floor does not count.
        store
            .set_lane_hlc("acct-2", &oid("cover", "own"), "devB", 5)
            .await
            .unwrap();

        let settled = resolve_cover_origins(&db, &bundle, "acct-1", "devA")
            .await
            .unwrap();

        assert_eq!(settled, 4, "the row already marked is left alone");
        let received = cover_sync_state::received_mtimes(&db).await.unwrap();
        assert_eq!(received.keys().collect::<Vec<_>>(), vec!["from-peer"]);
        // Nothing left to settle, and a second run does nothing.
        assert!(
            cover_sync_state::unresolved_origins(&db)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            resolve_cover_origins(&db, &bundle, "acct-1", "devA")
                .await
                .unwrap(),
            0
        );
    }

    /// A clock that runs behind dates the photo the user just put before the cover they
    /// received: left so, every other device refuses it and this one alone shows it.
    /// The note "received" is written before the file is put in place, so that a stop in
    /// between never leaves a received cover reading as the user's own. When putting the file
    /// in place fails, the note goes back to what it was: the cover still on disk is not the
    /// one the note describes.
    #[tokio::test]
    async fn a_cover_that_could_not_be_put_in_place_leaves_the_note_as_it_was() {
        let db = db().await;
        let dir = std::env::temp_dir().join(format!("bg_cover_inplace_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sink = FsCoverSink::new(db.clone(), dir.clone());
        // An earlier reception, then something in the way of the file.
        cover_sync_state::mark_received(&db, "book-x", 1234)
            .await
            .unwrap();
        std::fs::create_dir_all(dir.join("book-x.jpg")).unwrap();
        std::fs::write(dir.join("book-x.jpg").join("in-the-way"), b"x").unwrap();
        // A book with no earlier reception.
        std::fs::create_dir_all(dir.join("book-y.jpg")).unwrap();
        std::fs::write(dir.join("book-y.jpg").join("in-the-way"), b"x").unwrap();

        assert!(sink.write_cover("book-x", b"JPEG", 1).await.is_err());
        assert!(sink.write_cover("book-y", b"JPEG", 1).await.is_err());

        assert_eq!(
            cover_sync_state::received_mtime(&db, "book-x")
                .await
                .unwrap(),
            Some(1234),
            "the earlier note is back"
        );
        assert_eq!(
            cover_sync_state::received_mtime(&db, "book-y")
                .await
                .unwrap(),
            None,
            "a cover never received has no note"
        );
        assert!(!dir.join("book-x.jpg.tmp").exists(), "no temp file left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_photo_dated_before_the_cover_received_for_its_book_is_dated_just_after() {
        use crate::crypto::account_keys::AccountKeyBundle;
        use crate::services::account_sync_engine::{DbSyncStateStore, SyncStateStore};

        let db = db().await;
        let dir = std::env::temp_dir().join(format!("bg_cover_redate_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bundle = AccountKeyBundle::generate();
        let store = DbSyncStateStore::new(db.clone());
        let mut own = std::collections::HashMap::new();
        for uuid in [
            "behind", "ahead", "tie-lost", "tie-won", "received", "no-floor", "echo", "extreme",
        ] {
            own.insert(
                uuid,
                add_book(&db, &dir, uuid, &format!("{uuid}.jpg"), true).await,
            );
        }
        let now = own["behind"];
        // A cover received after this one was put, from a device whose clock is ahead.
        let floor = |uuid: &'static str, device: &'static str, hlc: i64| {
            let lane = bundle.opaque_id_b64("cover", uuid);
            let store = &store;
            async move {
                store
                    .set_lane_hlc("acct-1", &lane, device, hlc)
                    .await
                    .unwrap()
            }
        };
        floor("behind", "devB", now + 500).await;
        // The photo is the more recent: it is left as it is.
        floor("ahead", "devB", now - 500).await;
        // The same second: the greater device id wins, and this device's id is smaller.
        floor("tie-lost", "devZ", now).await;
        floor("tie-won", "dev0", now).await;
        // The cover this device holds IS the received one: nothing of its own to date.
        cover_sync_state::mark_received(&db, "received", own["received"])
            .await
            .unwrap();
        floor("received", "devB", now + 500).await;
        // Its own push read back is not a reception.
        floor("echo", "devA", now + 500).await;
        // A date no clock reaches: the lane is read, the file is not dated after it.
        floor("extreme", "devB", i64::MAX).await;

        let redated = date_covers_after_received(&db, &dir, &bundle, "acct-1", "devA")
            .await
            .unwrap();

        let mtime = |uuid: &str| {
            std::fs::metadata(dir.join(format!("{uuid}.jpg")))
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
        };
        assert_eq!(redated, 2);
        assert_eq!(mtime("behind"), now + 501);
        assert_eq!(mtime("tie-lost"), now + 1);
        for kept in [
            "ahead", "tie-won", "received", "no-floor", "echo", "extreme",
        ] {
            assert_eq!(mtime(kept), own[kept], "{kept} is left as it was");
        }
        // And the cover it now offers is the one that beats the one received.
        let lan = DbLanCovers::new(db, dir.clone()).authored().await.unwrap();
        assert!(lan.contains(&("behind".to_string(), now + 501)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn source_hands_a_received_cover_over_byte_for_byte() {
        let db = db().await;
        let dir = std::env::temp_dir().join(format!("bg_cover_handover_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        add_book(&db, &dir, "received", "received.jpg", false).await;
        add_book(&db, &dir, "cut-short", "cut-short.jpg", false).await;
        add_book(&db, &dir, "cut-midway", "cut-midway.jpg", false).await;
        add_book(&db, &dir, "own", "own.jpg", true).await;
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            120,
            180,
            image::Rgb([10, 20, 30]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut jpeg),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
        let sink = FsCoverSink::new(db.clone(), dir.clone());
        sink.write_cover("received", &jpeg, 42).await.unwrap();
        sink.write_cover("cut-short", &jpeg[..20], 42)
            .await
            .unwrap();
        let cut_midway = &jpeg[..jpeg.len() * 3 / 4];
        sink.write_cover("cut-midway", cut_midway, 42)
            .await
            .unwrap();

        let source = DbCoverSource::new(db, dir.clone());
        let mut books = source.received_cover_books().await.unwrap();
        books.sort();
        assert_eq!(
            books,
            vec![
                "cut-midway".to_string(),
                "cut-short".to_string(),
                "received".to_string()
            ],
            "a photo put on this device is not a received cover"
        );
        assert_eq!(
            source.received_cover("received").await.unwrap(),
            Some(jpeg.clone()),
            "the bytes of the lane, not a re-encode of them"
        );
        // The decoder reads a file cut after its headers: such bytes are never passed
        // on as they are. The encoder may still make a whole image of what is left.
        let midway = source.received_cover("cut-midway").await.unwrap();
        assert!(
            midway.is_none_or(|bytes| bytes != cut_midway && bytes.ends_with(&[0xFF, 0xD9])),
            "a file cut midway is not passed on as it is"
        );
        assert_eq!(
            source.received_cover("cut-short").await.unwrap(),
            None,
            "bytes that do not decode are not passed on"
        );
        assert_eq!(source.received_cover("../received").await.unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A book with a cover value, and its file when `file` is true.
    async fn add_book(
        db: &DatabaseConnection,
        dir: &std::path::Path,
        uuid: &str,
        cover_url: &str,
        file: bool,
    ) -> i64 {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};
        book::ActiveModel {
            id: Set(uuid.to_string()),
            title: Set("T".to_string()),
            reading_status: Set("to_read".to_string()),
            owned: Set(true),
            private: Set(false),
            created_at: Set("2026-06-30T00:00:00Z".to_string()),
            updated_at: Set("2026-06-30T00:00:00Z".to_string()),
            cover_url: Set(Some(cover_url.to_string())),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        if !file {
            return 0;
        }
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            120,
            180,
            image::Rgb([10, 20, 30]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut jpeg),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
        let path = dir.join(format!("{uuid}.jpg"));
        std::fs::write(&path, &jpeg).unwrap();
        std::fs::metadata(&path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    /// Own, received, replaced since it was received, remote, and missing from disk.
    async fn lan_library(name: &str) -> (DatabaseConnection, PathBuf, [i64; 3]) {
        let db = db().await;
        let dir = std::env::temp_dir().join(format!("bg_lan_covers_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let own = add_book(&db, &dir, "b-own", "b-own.jpg", true).await;
        let received = add_book(&db, &dir, "b-received", "b-received.jpg", true).await;
        let replaced = add_book(&db, &dir, "b-replaced", "b-replaced.jpg", true).await;
        add_book(&db, &dir, "b-remote", "https://example.org/c.jpg", false).await;
        add_book(&db, &dir, "b-missing", "b-missing.jpg", false).await;
        cover_sync_state::mark_received(&db, "b-received", received)
            .await
            .unwrap();
        // The file was touched after it was received: the user replaced the photo.
        cover_sync_state::mark_received(&db, "b-replaced", replaced - 100)
            .await
            .unwrap();
        (db, dir, [own, received, replaced])
    }

    #[tokio::test]
    async fn a_device_lists_the_covers_it_authored_and_not_the_ones_it_received() {
        let (db, dir, [own, _, replaced]) = lan_library("list").await;
        let covers = DbLanCovers::new(db, dir.clone());

        let listed = covers.authored().await.unwrap();

        assert_eq!(
            listed,
            vec![
                ("b-own".to_string(), own),
                ("b-replaced".to_string(), replaced)
            ],
            "a received cover, a remote one and a missing file are not offered"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_served_cover_is_the_sync_thumbnail_with_its_file_time() {
        let (db, dir, [own, ..]) = lan_library("read").await;
        let covers = DbLanCovers::new(db, dir.clone());

        let batch = covers
            .read(&["b-own".to_string()], usize::MAX)
            .await
            .unwrap();

        assert_eq!(batch.covers.len(), 1);
        assert!(batch.deferred.is_empty());
        let cover = &batch.covers[0];
        assert_eq!((cover.book_uuid.as_str(), cover.hlc), ("b-own", own));
        assert!(cover.bytes.len() <= cover_image::COVER_SYNC_CAP_BYTES);
        assert!(image::load_from_memory(&cover.bytes).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn only_authored_covers_are_read_and_a_full_page_defers_the_rest() {
        let (db, dir, _) = lan_library("page").await;
        let covers = DbLanCovers::new(db, dir.clone());
        let ask = |uuids: &[&str]| uuids.iter().map(|u| u.to_string()).collect::<Vec<_>>();

        // A received cover and an unknown one are dropped, not deferred: asking again
        // would get the same answer.
        let batch = covers
            .read(
                &ask(&["b-received", "nobody", "b-own", "b-own"]),
                usize::MAX,
            )
            .await
            .unwrap();
        assert_eq!(
            batch
                .covers
                .iter()
                .map(|c| c.book_uuid.as_str())
                .collect::<Vec<_>>(),
            ["b-own"],
            "once, however many times it is asked"
        );
        assert!(batch.deferred.is_empty());

        // A page of one byte takes the first cover that is served and defers what follows.
        let batch = covers
            .read(&ask(&["b-received", "b-own", "b-replaced"]), 1)
            .await
            .unwrap();
        assert_eq!(batch.covers.len(), 1);
        assert_eq!(batch.covers[0].book_uuid, "b-own");
        assert_eq!(batch.deferred, ask(&["b-replaced"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A directory holding one book whose cover was received, dated an hour ago.
    async fn received_cover_from_an_hour_ago(tag: &str) -> (DatabaseConnection, PathBuf) {
        let db = db().await;
        let dir = std::env::temp_dir().join(format!("bg_cover_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        add_book(&db, &dir, "received", "received.jpg", true).await;
        age_as_received(&db, &dir).await;
        (db, dir)
    }

    async fn age_as_received(db: &DatabaseConnection, dir: &std::path::Path) {
        let path = dir.join("received.jpg");
        let at = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(at)
            .unwrap();
        cover_sync_state::mark_received(db, "received", file_mtime(&path).unwrap())
            .await
            .unwrap();
    }

    /// Served without the session lock, the covers are listed while a received one is being
    /// put in place. The file it replaces must never read as this device's own.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cover_being_replaced_is_never_listed_as_authored() {
        let (db, dir) = received_cover_from_an_hour_ago("replaced").await;
        let lan = DbLanCovers::new(db.clone(), dir.clone());
        let bytes = std::fs::read(dir.join("received.jpg")).unwrap();

        for _ in 0..200 {
            age_as_received(&db, &dir).await;
            let writing = {
                let sink = FsCoverSink::new(db.clone(), dir.clone());
                let bytes = bytes.clone();
                tokio::spawn(async move { sink.write_cover("received", &bytes, 1).await })
            };
            while !writing.is_finished() {
                assert_eq!(lan.authored().await.unwrap(), Vec::new());
            }
            writing.await.unwrap().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `reading` must not go on while a received cover is being put in place.
    async fn waits_for_the_cover_lock<T>(reading: impl std::future::Future<Output = T>) -> T {
        let placing = COVER_ORIGIN.lock().await;
        tokio::pin!(reading);
        let early = tokio::time::timeout(std::time::Duration::from_millis(200), &mut reading).await;
        assert!(early.is_err(), "went on without the cover lock");
        drop(placing);
        reading.await
    }

    #[tokio::test]
    async fn every_reader_of_the_origin_waits_for_a_cover_being_put_in_place() {
        let (db, dir) = received_cover_from_an_hour_ago("waits").await;
        let lan = DbLanCovers::new(db.clone(), dir.clone());
        let bundle = crate::crypto::account_keys::AccountKeyBundle::generate();

        waits_for_the_cover_lock(lan.authored()).await.unwrap();
        waits_for_the_cover_lock(lan.read(&["received".to_string()], 1024))
            .await
            .unwrap();
        waits_for_the_cover_lock(date_covers_after_received(
            &db, &dir, &bundle, "acct-1", "devA",
        ))
        .await
        .unwrap();
        let sink = FsCoverSink::new(db.clone(), dir.clone());
        waits_for_the_cover_lock(sink.write_cover("received", b"JPEGDATA", 1))
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
