//! Bulk metadata gap-fill orchestration (ADR-041) — "Compléter ma bibliothèque".
//!
//! A single background run iterates owned, incomplete books that have an ISBN,
//! calls [`lookup_service::lookup_metadata_by_isbn_unhurried`] per book, and
//! applies the result `None`-only via [`MetadataFillRepository::apply_fill`],
//! recording every written field in the undo journal.
//!
//! The run is:
//! - **throttled & polite**: concurrency 1, a base inter-book delay with jitter,
//!   and an adaptive backoff that widens the delay after consecutive empty/error
//!   lookups (OpenLibrary / Inventaire answer 403/429 when hammered, ADR-040).
//! - **cancellable**: a shared flag checked every iteration.
//! - **resumable**: the work-list is self-draining (a filled book stops being
//!   incomplete), and a persisted cursor avoids re-hitting books already tried
//!   this run, so a kill/restart continues where it left off.
//!
//! Layering: this service depends only on the repository trait and the lookup
//! service; the concrete repo and the run manager are injected via `AppState`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sea_orm::DatabaseConnection;

use crate::domain::metadata_fill::{
    CompletenessStats, FillRun, FilledField, GapValues, IncompleteBook, IncompleteBookDetail,
    MetadataFillRepository, RecentFilledBook, UndoOutcome,
};
use crate::infrastructure::AppState;
use crate::openlibrary::BookMetadata;
use crate::utils::year::parse_year;

/// Page size for the incomplete-book work-list query.
const PAGE: u64 = 50;
/// Base polite delay between per-book lookups.
const BASE_DELAY_MS: u64 = 1000;
/// Hard cap for the adaptive backoff delay.
const MAX_DELAY_MS: u64 = 30_000;
/// Consecutive empty/error lookups tolerated before the delay starts widening.
const BACKOFF_AFTER: u32 = 3;

/// In-memory guard ensuring a single bulk run at a time and carrying the
/// cancellation flag for the active run. Progress itself lives in the run table
/// (single source of truth, survives restart) — this only tracks liveness.
#[derive(Default)]
pub struct MetadataFillManager {
    inner: std::sync::Mutex<ManagerInner>,
    single_fills: SingleFillTurns,
}

#[derive(Default)]
struct ManagerInner {
    active_batch: Option<String>,
    cancel: Option<Arc<AtomicBool>>,
}

/// Single-book fills take turns among themselves: one of their lookups at a
/// time, [`BASE_DELAY_MS`] apart. Twenty books saved by one batch scan would
/// otherwise ask the sources twenty times at once, which is what their rate
/// limiters look for. A bulk run keeps its own pace and may overlap with them.
#[derive(Default)]
struct SingleFillTurns {
    /// When the previous single-book lookup ended.
    last_lookup_ended: tokio::sync::Mutex<Option<tokio::time::Instant>>,
}

impl SingleFillTurns {
    /// Wait for the turn, then for the pause after the previous lookup. The
    /// caller holds the returned guard for the length of its own lookup and
    /// leaves the time it ended in it.
    async fn take(&self) -> tokio::sync::MutexGuard<'_, Option<tokio::time::Instant>> {
        let turn = self.last_lookup_ended.lock().await;
        if let Some(ended) = *turn {
            tokio::time::sleep_until(ended + Duration::from_millis(BASE_DELAY_MS)).await;
        }
        turn
    }
}

impl MetadataFillManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Claim the manager for `batch_id`. Returns the cancellation flag, or `None`
    /// if a run is already in progress.
    fn try_begin(&self, batch_id: String) -> Option<Arc<AtomicBool>> {
        let mut g = self.inner.lock().unwrap();
        if g.active_batch.is_some() {
            return None;
        }
        let flag = Arc::new(AtomicBool::new(false));
        g.active_batch = Some(batch_id);
        g.cancel = Some(flag.clone());
        Some(flag)
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().unwrap().active_batch.is_some()
    }

    pub fn active_batch(&self) -> Option<String> {
        self.inner.lock().unwrap().active_batch.clone()
    }

    /// Request cancellation of the active run (no-op if nothing is running).
    pub fn request_cancel(&self) {
        if let Some(flag) = &self.inner.lock().unwrap().cancel {
            flag.store(true, Ordering::SeqCst);
        }
    }

    fn finish(&self) {
        let mut g = self.inner.lock().unwrap();
        g.active_batch = None;
        g.cancel = None;
    }
}

fn err_to_string<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// Project a lookup result onto the gap-fill candidate fields.
fn gap_values_from(meta: BookMetadata) -> GapValues {
    GapValues {
        // The lookup always returns a title string; an empty one is no
        // candidate at all, and `apply_fill` only writes it when the book has
        // none of its own.
        title: Some(meta.title)
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty()),
        summary: meta.summary,
        publisher: meta.publisher,
        page_count: meta.page_count.and_then(|p| i32::try_from(p).ok()),
        publication_year: meta.publication_year.as_deref().and_then(parse_year),
        cover_url: meta.cover_url,
        // The lookup is keyed on the ISBN: it can only ever return the one it
        // was given. Only a reimport (ADR-071) fills this field.
        isbn: None,
    }
}

/// Adaptive politeness delay: base + jitter, widening once consecutive failures
/// exceed [`BACKOFF_AFTER`].
fn compute_delay_ms(consecutive_fail: u32) -> u64 {
    use rand::Rng;
    let jitter = rand::thread_rng().gen_range(0..200);
    let base = if consecutive_fail <= BACKOFF_AFTER {
        BASE_DELAY_MS
    } else {
        let shift = (consecutive_fail - BACKOFF_AFTER).min(16);
        BASE_DELAY_MS
            .saturating_mul(1u64 << shift)
            .min(MAX_DELAY_MS)
    };
    base + jitter
}

// ── Public API (called from FFI handlers and HTTP handlers) ───────────────

/// Library completeness statistic over owned books.
pub async fn stats(state: &AppState) -> Result<CompletenessStats, String> {
    state
        .metadata_fill_repo
        .completeness_stats()
        .await
        .map_err(err_to_string)
}

/// Owned, incomplete books with no ISBN (not processable; listed for manual fix).
pub async fn books_without_isbn(state: &AppState) -> Result<Vec<IncompleteBook>, String> {
    state
        .metadata_fill_repo
        .list_incomplete_without_isbn()
        .await
        .map_err(err_to_string)
}

/// Default cap for the manual "books to complete" overview.
const INCOMPLETE_LIST_LIMIT: u64 = 300;

/// All owned, incomplete books with their missing fields, closest-to-complete
/// first, for the manual completion overview.
/// `missing_field` / `no_isbn_only` mirror the overview's filters so the cap
/// applies to the filtered set, not to the whole backlog.
pub async fn incomplete_books(
    state: &AppState,
    limit: Option<u64>,
    missing_field: Option<String>,
    no_isbn_only: bool,
) -> Result<Vec<IncompleteBookDetail>, String> {
    let field = validate_scope(missing_field)?;
    state
        .metadata_fill_repo
        .list_incomplete(
            limit.unwrap_or(INCOMPLETE_LIST_LIMIT),
            field.as_deref(),
            no_isbn_only,
        )
        .await
        .map_err(err_to_string)
}

/// How many books a run started right now would process: owned, incomplete and
/// with an ISBN, optionally narrowed to those missing `missing_field` (the run
/// scope offered by the completeness filters). This is the number the start
/// button announces, so it must come from the same predicate as the work-list
/// rather than from the capped overview list.
pub async fn processable_count(
    state: &AppState,
    missing_field: Option<String>,
) -> Result<i64, String> {
    let field = validate_scope(missing_field)?;
    state
        .metadata_fill_repo
        .count_incomplete_with_isbn(field.as_deref())
        .await
        .map_err(err_to_string)
}

/// How many coverless owned books the sources have already been asked about,
/// conclusively, without result. Surfaced under the "cover" filter so a reader
/// staring at a stack of empty covers after a run knows the run is not at
/// fault: the sources simply do not carry one.
pub async fn covers_sources_have_not(state: &AppState) -> Result<i64, String> {
    state
        .metadata_fill_repo
        .count_covers_sources_have_not()
        .await
        .map_err(err_to_string)
}

/// How many owned books carry no author at all. Its own axis, like the "no
/// ISBN" bucket: the fill campaign cannot write an author, so counting these
/// says "here is a gap you have to close by hand" instead of leaving them
/// silently counted as complete.
pub async fn books_without_author(state: &AppState) -> Result<i64, String> {
    state
        .metadata_fill_repo
        .count_books_without_author()
        .await
        .map_err(err_to_string)
}

/// Reject a scope that is not a gap-fill field before it reaches SQL, and treat
/// a blank one as "no scope".
fn validate_scope(missing_field: Option<String>) -> Result<Option<String>, String> {
    match missing_field
        .map(|f| f.trim().to_string())
        .filter(|f| !f.is_empty())
    {
        Some(f) if !crate::domain::metadata_fill::is_fill_field(&f) => {
            Err(format!("unknown gap-fill field: {f}"))
        }
        other => Ok(other),
    }
}

/// Current/last run state of any status (drives the live progress, the resume
/// offer, and the post-run summary). A `running` row with no live in-memory job
/// is reported (and persisted) as `interrupted` so the UI can offer to resume.
pub async fn progress(state: &AppState) -> Result<Option<FillRun>, String> {
    let repo = &state.metadata_fill_repo;
    let mut run = repo.last_run().await.map_err(err_to_string)?;
    if let Some(r) = &mut run
        && r.status == "running"
        && !state.metadata_fill.is_running()
    {
        r.status = "interrupted".to_string();
        let _ = repo.set_run_status(&r.batch_id, "interrupted").await;
    }
    Ok(run)
}

/// Recently completed books with the still-active fields this feature added.
pub async fn recent(state: &AppState, limit: u64) -> Result<Vec<RecentFilledBook>, String> {
    state
        .metadata_fill_repo
        .recent_filled(limit)
        .await
        .map_err(err_to_string)
}

/// Start (or resume) a bulk fill run. Idempotent while a run is live: returns
/// the in-flight batch id instead of starting a second run. `languages` is the
/// user's reading-language config (comma-joined), forwarded to the lookup for
/// summary-language coherence (ADR-040).
///
/// `lot_limit` bounds how many books this invocation processes before pausing
/// the run as `interrupted` (resumable via "Resume"); `None` runs the whole
/// backlog to completion. It is a per-invocation quota, not persisted: the run's
/// `total` stays the full backlog and the cursor advances across lots, so
/// successive "Resume" calls walk the backlog instead of re-attempting the
/// same books. This is the "small batches" nudge (no migration, ADR-041).
///
/// `missing_field` scopes a *fresh* run to the owned books missing that one
/// field, mirroring the completeness screen's filter pills. Scoping selects the
/// books, not the values written: a scoped run still fills every gap it finds on
/// the books it visits, since the ISBN lookup that answers for one field answers
/// for all six. Unlike `lot_limit` the scope IS persisted with the run, because
/// the resume cursor is only meaningful against the work-list it was built
/// from; a resume therefore reuses the stored scope and ignores this argument.
pub async fn start(
    state: &AppState,
    languages: Option<String>,
    lot_limit: Option<u64>,
    missing_field: Option<String>,
) -> Result<String, String> {
    let missing_field = validate_scope(missing_field)?;
    let repo = state.metadata_fill_repo.clone();
    let manager = state.metadata_fill.clone();

    if let Some(active) = manager.active_batch() {
        return Ok(active);
    }

    // Resume an interrupted/leftover run, else open a fresh one. A resume keeps
    // the scope the run was created with: its cursor only means anything against
    // that work-list.
    let (batch_id, start_cursor, scope) =
        match repo.get_active_run().await.map_err(err_to_string)? {
            Some(run) => {
                repo.set_run_status(&run.batch_id, "running")
                    .await
                    .map_err(err_to_string)?;
                (run.batch_id, run.cursor_book_id, run.missing_field)
            }
            None => {
                let total = repo
                    .count_incomplete_with_isbn(missing_field.as_deref())
                    .await
                    .map_err(err_to_string)?;
                let batch_id = uuid::Uuid::new_v4().to_string();
                repo.create_run(&batch_id, total, missing_field.as_deref())
                    .await
                    .map_err(err_to_string)?;
                // Empty-string sentinel = start of the uuid-ordered work-list.
                (batch_id, String::new(), missing_field)
            }
        };

    let cancel = match manager.try_begin(batch_id.clone()) {
        Some(flag) => flag,
        // Lost the race to another caller — return whatever is now active.
        None => return Ok(manager.active_batch().unwrap_or(batch_id)),
    };

    let db = state.db().clone();
    let batch_for_task = batch_id.clone();
    tokio::spawn(async move {
        run_fill_loop(
            db,
            repo,
            manager,
            batch_for_task,
            languages,
            cancel,
            start_cursor,
            lot_limit,
            scope,
        )
        .await;
    });

    Ok(batch_id)
}

/// Request cancellation. If a run is live the loop stops and marks itself
/// `cancelled`; if only a stale/interrupted run exists, it is marked `cancelled`
/// so it is no longer offered for resume.
pub async fn cancel(state: &AppState) -> Result<(), String> {
    state.metadata_fill.request_cancel();
    if !state.metadata_fill.is_running()
        && let Some(run) = state
            .metadata_fill_repo
            .get_active_run()
            .await
            .map_err(err_to_string)?
    {
        state
            .metadata_fill_repo
            .set_run_status(&run.batch_id, "cancelled")
            .await
            .map_err(err_to_string)?;
    }
    Ok(())
}

/// What a single-book fill wrote. `fields` is empty when there was nothing to
/// add; `batch_id` then names no journal entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookFill {
    /// Journal batch of this fill, to hand back to [`undo_book`].
    pub batch_id: String,
    pub fields: Vec<FilledField>,
}

/// Complete one book that has just been added: ask every source for its ISBN,
/// a slow one included, and write what they answer into the fields still
/// empty, journalled like a bulk run so it can be undone.
///
/// For the screens that save a book before the slow sources have answered: the
/// form waits for the fast catalogs only, and this fills in the rest
/// (ADR-040). It asks nothing when the book is unknown, already complete, or
/// has no ISBN. It opens no run: a bulk run in progress, or waiting to be
/// resumed, is left as it is.
///
/// Meant for books added one at a time. The fills queue up without a bound
/// and cannot be cancelled, each taking up to a lookup's worst case: an
/// import of hundreds of books belongs to the bulk run, not here. Asking
/// twice for the same book only costs a second lookup.
pub async fn fill_book(
    state: &AppState,
    book_id: &str,
    languages: Option<String>,
) -> Result<BookFill, String> {
    let db = state.db().clone();
    fill_book_detached(
        state.metadata_fill_repo.clone(),
        state.metadata_fill.clone(),
        book_id.to_string(),
        move |isbn| async move {
            crate::services::lookup_service::lookup_metadata_by_isbn_unhurried(
                &db,
                &isbn,
                languages.as_deref(),
            )
            .await
        },
    )
    .await
}

/// Run the fill as a task of its own. The answer can take many seconds and
/// several fills may be queued ahead: a caller that stops listening meanwhile
/// (a request that timed out, an app sent to the background) must not take
/// the fill down with it, since nothing would ask for it again.
async fn fill_book_detached<L, Fut>(
    repo: Arc<dyn MetadataFillRepository>,
    manager: Arc<MetadataFillManager>,
    book_id: String,
    lookup: L,
) -> Result<BookFill, String>
where
    L: FnOnce(String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<Option<BookMetadata>, String>> + Send + 'static,
{
    tokio::spawn(async move { fill_book_with(repo.as_ref(), &manager, &book_id, lookup).await })
        .await
        .map_err(|e| format!("book fill task failed: {e}"))?
}

/// [`fill_book`] with the lookup handed in, so its rules run without a network.
async fn fill_book_with<L, Fut>(
    repo: &dyn MetadataFillRepository,
    manager: &MetadataFillManager,
    book_id: &str,
    lookup: L,
) -> Result<BookFill, String>
where
    L: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<Option<BookMetadata>, String>>,
{
    let batch_id = uuid::Uuid::new_v4().to_string();
    let nothing = |batch_id| BookFill {
        batch_id,
        fields: Vec::new(),
    };
    // Checked before queueing, so a book with nothing to fill does not wait
    // behind the others for nothing.
    if repo
        .isbn_if_incomplete(book_id)
        .await
        .map_err(err_to_string)?
        .is_none()
    {
        return Ok(nothing(batch_id));
    }

    let found = {
        let mut turn = manager.single_fills.take().await;
        // Checked again: the wait can be minutes long, and the book may have
        // been completed by hand or deleted meanwhile.
        let Some(isbn) = repo
            .isbn_if_incomplete(book_id)
            .await
            .map_err(err_to_string)?
        else {
            return Ok(nothing(batch_id));
        };
        let found = lookup(isbn).await;
        *turn = Some(tokio::time::Instant::now());
        found
    };
    let Some(meta) = found? else {
        return Ok(nothing(batch_id));
    };

    let fields = repo
        .apply_fill(&batch_id, book_id, gap_values_from(meta))
        .await
        .map_err(err_to_string)?;
    Ok(BookFill { batch_id, fields })
}

pub async fn undo_field(state: &AppState, journal_id: i64) -> Result<UndoOutcome, String> {
    state
        .metadata_fill_repo
        .undo_field(journal_id)
        .await
        .map_err(err_to_string)
}

pub async fn undo_book(state: &AppState, batch_id: &str, book_id: &str) -> Result<usize, String> {
    state
        .metadata_fill_repo
        .undo_book(batch_id, book_id)
        .await
        .map_err(err_to_string)
}

pub async fn undo_run(state: &AppState, batch_id: &str) -> Result<usize, String> {
    state
        .metadata_fill_repo
        .undo_run(batch_id)
        .await
        .map_err(err_to_string)
}

// ── Background loop ────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn run_fill_loop(
    db: DatabaseConnection,
    repo: Arc<dyn MetadataFillRepository>,
    manager: Arc<MetadataFillManager>,
    batch_id: String,
    languages: Option<String>,
    cancel: Arc<AtomicBool>,
    start_cursor: String,
    lot_limit: Option<u64>,
    missing_field: Option<String>,
) {
    // Reload counters so a resumed run keeps accumulating rather than resetting.
    let mut run = match repo.get_run(&batch_id).await {
        Ok(Some(r)) => r,
        _ => {
            manager.finish();
            return;
        }
    };
    let mut cursor = start_cursor;
    let mut consecutive_fail: u32 = 0;
    // Books processed *this invocation* (resets each spawn), bounding the lot.
    let mut processed_this_lot: u64 = 0;

    'outer: loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = repo.set_run_status(&batch_id, "cancelled").await;
            break;
        }
        let batch = match repo
            .list_incomplete_with_isbn(&cursor, PAGE, missing_field.as_deref())
            .await
        {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("metadata_fill: work-list query failed: {e}");
                let _ = repo.set_run_status(&batch_id, "interrupted").await;
                break;
            }
        };
        if batch.is_empty() {
            let _ = repo.set_run_status(&batch_id, "done").await;
            break;
        }

        for book in batch {
            if cancel.load(Ordering::SeqCst) {
                let _ = repo.set_run_status(&batch_id, "cancelled").await;
                break 'outer;
            }
            let Some(isbn) = book.isbn.clone().filter(|s| !s.trim().is_empty()) else {
                cursor = book.id;
                continue;
            };

            run.current_title = Some(book.title.clone());
            let _ = repo.update_run_progress(&run).await;

            tokio::time::sleep(Duration::from_millis(compute_delay_ms(consecutive_fail))).await;

            match crate::services::lookup_service::lookup_metadata_by_isbn_unhurried(
                &db,
                &isbn,
                languages.as_deref(),
            )
            .await
            {
                Ok(Some(meta)) => {
                    consecutive_fail = 0;
                    match repo
                        .apply_fill(&batch_id, &book.id, gap_values_from(meta))
                        .await
                    {
                        Ok(filled) if !filled.is_empty() => run.filled += 1,
                        Ok(_) => run.skipped += 1,
                        Err(e) => {
                            run.errored += 1;
                            tracing::warn!("metadata_fill: apply_fill failed for {}: {e}", book.id);
                        }
                    }
                }
                Ok(None) => {
                    run.skipped += 1;
                    consecutive_fail = consecutive_fail.saturating_add(1);
                }
                Err(e) => {
                    run.errored += 1;
                    consecutive_fail = consecutive_fail.saturating_add(1);
                    tracing::debug!("metadata_fill: lookup failed for {isbn}: {e}");
                }
            }

            run.done += 1;
            cursor = book.id;
            run.cursor_book_id = cursor.clone();
            let _ = repo.update_run_progress(&run).await;

            // Pause once this lot's quota is met: mark the run resumable so the
            // UI can offer "Resume" for the next lot from the advanced cursor.
            processed_this_lot += 1;
            if lot_limit.is_some_and(|n| processed_this_lot >= n) {
                let _ = repo.set_run_status(&batch_id, "interrupted").await;
                break 'outer;
            }
        }
    }

    manager.finish();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gap_values_converts_types() {
        let meta = BookMetadata {
            title: "T".into(),
            authors: vec![],
            publisher: Some("P".into()),
            publication_year: Some("2010-01".into()),
            cover_url: None,
            summary: Some("S".into()),
            page_count: Some(250),
        };
        let g = gap_values_from(meta);
        assert_eq!(g.publisher.as_deref(), Some("P"));
        assert_eq!(g.publication_year, Some(2010));
        assert_eq!(g.page_count, Some(250));
        assert_eq!(g.summary.as_deref(), Some("S"));
        assert_eq!(g.cover_url, None);
    }

    #[test]
    fn delay_backs_off_after_threshold() {
        // Below/at threshold stays near base; well beyond it grows.
        assert!(compute_delay_ms(0) >= BASE_DELAY_MS);
        assert!(compute_delay_ms(BACKOFF_AFTER) < BASE_DELAY_MS * 2 + 200);
        assert!(compute_delay_ms(BACKOFF_AFTER + 3) > BASE_DELAY_MS * 2);
        assert!(compute_delay_ms(50) <= MAX_DELAY_MS + 200);
    }

    #[test]
    fn manager_enforces_single_run() {
        let m = MetadataFillManager::new();
        assert!(!m.is_running());
        let flag = m.try_begin("b1".into()).expect("first begin succeeds");
        assert!(m.is_running());
        assert_eq!(m.active_batch().as_deref(), Some("b1"));
        // second concurrent begin is refused
        assert!(m.try_begin("b2".into()).is_none());
        // cancel flips the flag
        m.request_cancel();
        assert!(flag.load(Ordering::SeqCst));
        m.finish();
        assert!(!m.is_running());
    }

    // ── Single-book fill ──────────────────────────────────────────────────

    use crate::infrastructure::repositories::metadata_fill_repository::{
        SeaOrmMetadataFillRepository,
        tests::{book_field, db, seed_book},
    };

    const ISBN: &str = "9782070212002";

    /// What the sources answer once every one of them has been waited for.
    fn full_answer() -> BookMetadata {
        BookMetadata {
            title: "L'Etranger".into(),
            authors: vec![],
            publisher: Some("Gallimard".into()),
            publication_year: Some("1989".into()),
            cover_url: Some("https://covers.example/1.jpg".into()),
            summary: Some("Le premier roman d'Albert Camus.".into()),
            page_count: Some(171),
        }
    }

    async fn found() -> Result<Option<BookMetadata>, String> {
        Ok(Some(full_answer()))
    }

    fn written(fill: &BookFill) -> Vec<&str> {
        let mut fields: Vec<&str> = fill.fields.iter().map(|f| f.field.as_str()).collect();
        fields.sort_unstable();
        fields
    }

    /// The book a scan saves while OpenLibrary is still on its way: the fast
    /// catalogs gave a title and a page count, nothing else.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_book_saved_before_the_slow_source_answered_gets_its_empty_fields() {
        let db = db().await;
        let repo = SeaOrmMetadataFillRepository::new(db.clone());
        let manager = MetadataFillManager::new();
        let id = seed_book(
            &db,
            "L'étranger",
            Some(ISBN),
            true,
            None,
            None,
            None,
            None,
            Some(187),
        )
        .await;

        let fill = fill_book_with(&repo, &manager, &id, |isbn| {
            assert_eq!(isbn, ISBN);
            found()
        })
        .await
        .unwrap();

        assert_eq!(
            written(&fill),
            ["cover_url", "publication_year", "publisher", "summary"]
        );
        assert_eq!(
            book_field(&db, &id, "summary").await.as_deref(),
            Some("Le premier roman d'Albert Camus.")
        );
        // What the form saved is the reader's: never replaced.
        assert_eq!(
            book_field(&db, &id, "title").await.as_deref(),
            Some("L'étranger")
        );
        assert_eq!(
            book_field(&db, &id, "page_count").await.as_deref(),
            Some("187")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_a_single_fill_wrote_is_undone_with_the_batch_it_returns() {
        let db = db().await;
        let repo = SeaOrmMetadataFillRepository::new(db.clone());
        let manager = MetadataFillManager::new();
        let id = seed_book(
            &db,
            "L'étranger",
            Some(ISBN),
            true,
            None,
            Some("Folio"),
            Some(1942),
            Some("c"),
            Some(187),
        )
        .await;

        let fill = fill_book_with(&repo, &manager, &id, |_| found())
            .await
            .unwrap();
        assert_eq!(written(&fill), ["summary"]);

        let listed = repo.recent_filled(10).await.unwrap();
        assert_eq!(listed.len(), 1, "it shows among the recent completions");
        assert_eq!(listed[0].fields[0].batch_id, fill.batch_id);

        assert_eq!(repo.undo_book(&fill.batch_id, &id).await.unwrap(), 1);
        assert_eq!(book_field(&db, &id, "summary").await, None);
        assert_eq!(
            book_field(&db, &id, "publisher").await.as_deref(),
            Some("Folio")
        );
    }

    /// A single fill opens no run of its own.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_single_fill_opens_no_run() {
        let db = db().await;
        let repo = SeaOrmMetadataFillRepository::new(db.clone());
        let manager = MetadataFillManager::new();
        let id = seed_book(&db, "T", Some(ISBN), true, None, None, None, None, None).await;

        let fill = fill_book_with(&repo, &manager, &id, |_| found())
            .await
            .unwrap();

        assert!(!fill.fields.is_empty());
        assert!(repo.last_run().await.unwrap().is_none());
        assert!(repo.get_active_run().await.unwrap().is_none());
        assert!(!manager.is_running());
    }

    /// A bulk run waiting to be resumed is found through the run table, as
    /// "the last run": a single fill must leave it there with its cursor, or
    /// it would take over that run's Resume and Undo all. The book here is a
    /// wished one: it is completed like an owned one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_single_fill_leaves_a_bulk_run_waiting_to_be_resumed_as_it_was() {
        let db = db().await;
        let repo = SeaOrmMetadataFillRepository::new(db.clone());
        let manager = MetadataFillManager::new();
        repo.create_run("bulk-1", 5, None).await.unwrap();
        let mut run = repo.get_run("bulk-1").await.unwrap().unwrap();
        run.done = 2;
        run.cursor_book_id = "cursor-book".to_string();
        repo.update_run_progress(&run).await.unwrap();
        repo.set_run_status("bulk-1", "interrupted").await.unwrap();
        let waiting = repo.get_active_run().await.unwrap().unwrap();

        let wished = seed_book(&db, "T", Some(ISBN), false, None, None, None, None, None).await;
        let fill = fill_book_with(&repo, &manager, &wished, |_| found())
            .await
            .unwrap();

        assert!(!fill.fields.is_empty());
        assert_ne!(fill.batch_id, "bulk-1");
        assert_eq!(repo.get_active_run().await.unwrap().unwrap(), waiting);
        assert_eq!(repo.last_run().await.unwrap().unwrap(), waiting);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_sources_are_not_asked_about_a_book_they_cannot_complete() {
        let db = db().await;
        let repo = SeaOrmMetadataFillRepository::new(db.clone());
        let manager = MetadataFillManager::new();
        let complete = seed_book(
            &db,
            "T",
            Some(ISBN),
            true,
            Some("s"),
            Some("p"),
            Some(1942),
            Some("c"),
            Some(171),
        )
        .await;
        let no_isbn = seed_book(&db, "T", None, true, None, None, None, None, None).await;

        for id in [complete.as_str(), no_isbn.as_str(), "no-such-book"] {
            let fill = fill_book_with(&repo, &manager, id, |_| async {
                panic!("no lookup expected for {id}")
            })
            .await
            .unwrap();
            assert!(fill.fields.is_empty(), "{id}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lookup_that_finds_nothing_or_fails_writes_nothing() {
        let db = db().await;
        let repo = SeaOrmMetadataFillRepository::new(db.clone());
        let manager = MetadataFillManager::new();
        let id = seed_book(&db, "T", Some(ISBN), true, None, None, None, None, None).await;

        let fill = fill_book_with(&repo, &manager, &id, |_| async { Ok(None) })
            .await
            .unwrap();
        assert!(fill.fields.is_empty());

        let failed = fill_book_with(&repo, &manager, &id, |_| async {
            Err("sources unreachable".to_string())
        })
        .await;
        assert_eq!(failed.unwrap_err(), "sources unreachable");
        assert_eq!(book_field(&db, &id, "summary").await, None);
        assert!(repo.recent_filled(10).await.unwrap().is_empty());
    }

    /// Two books saved together: their lookups follow one another, a pause
    /// apart, whichever asks first.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_fills_asked_for_together_look_up_one_after_the_other() {
        let db = db().await;
        let repo = SeaOrmMetadataFillRepository::new(db.clone());
        let manager = MetadataFillManager::new();
        let one = seed_book(&db, "One", Some(ISBN), true, None, None, None, None, None).await;
        let two = seed_book(&db, "Two", Some(ISBN), true, None, None, None, None, None).await;

        let spans = std::sync::Mutex::new(Vec::new());
        let timed_lookup = |_isbn: String| async {
            let began = tokio::time::Instant::now();
            tokio::time::sleep(Duration::from_millis(50)).await;
            spans
                .lock()
                .unwrap()
                .push((began, tokio::time::Instant::now()));
            found().await
        };
        let (a, b) = tokio::join!(
            fill_book_with(&repo, &manager, &one, timed_lookup),
            fill_book_with(&repo, &manager, &two, timed_lookup),
        );
        assert!(!a.unwrap().fields.is_empty());
        assert!(!b.unwrap().fields.is_empty());

        let mut spans = spans.into_inner().unwrap();
        spans.sort();
        let (first_ended, second_began) = (spans[0].1, spans[1].0);
        assert!(
            second_began >= first_ended + Duration::from_millis(BASE_DELAY_MS),
            "the second lookup began {:?} after the first ended",
            second_began.saturating_duration_since(first_ended)
        );
    }

    /// The wait for a turn can be minutes long. A book completed by hand
    /// meanwhile must not be looked up when its turn comes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_book_completed_while_it_waited_for_its_turn_is_not_looked_up() {
        let db = db().await;
        let repo = SeaOrmMetadataFillRepository::new(db.clone());
        let manager = MetadataFillManager::new();
        let ahead = seed_book(&db, "Ahead", Some(ISBN), true, None, None, None, None, None).await;
        let waiting = seed_book(
            &db,
            "Waiting",
            Some(ISBN),
            true,
            None,
            None,
            None,
            None,
            None,
        )
        .await;

        let ahead_is_looking_up = tokio::sync::Notify::new();
        let release = tokio::sync::Notify::new();
        let looked_up = AtomicBool::new(false);
        let complete_by_hand = async {
            use sea_orm::{ConnectionTrait, Statement, Value};
            db.execute(Statement::from_sql_and_values(
                db.get_database_backend(),
                "UPDATE books SET summary = 's', publisher = 'p', publication_year = 1942, \
                 cover_url = 'c', page_count = 171 WHERE uuid = ?",
                [Value::from(waiting.clone())],
            ))
            .await
            .unwrap();
        };
        let (_, late) = tokio::join!(
            fill_book_with(&repo, &manager, &ahead, |_| async {
                ahead_is_looking_up.notify_one();
                release.notified().await;
                found().await
            }),
            async {
                // Asked for while the first fill holds the turn, so this one
                // passes its first check and then waits.
                ahead_is_looking_up.notified().await;
                let late = fill_book_with(&repo, &manager, &waiting, |_| async {
                    looked_up.store(true, Ordering::SeqCst);
                    found().await
                });
                let hand_edit = async {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    complete_by_hand.await;
                    release.notify_one();
                };
                tokio::join!(late, hand_edit).0
            },
        );

        assert!(late.unwrap().fields.is_empty());
        assert!(!looked_up.load(Ordering::SeqCst));
    }

    /// The caller of a fill may stop listening long before the sources answer
    /// (a request that timed out, an app sent to the background). The fill
    /// goes on: nothing else would ask for it again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_fill_goes_on_when_its_caller_stops_listening() {
        let db = db().await;
        let repo: Arc<dyn MetadataFillRepository> =
            Arc::new(SeaOrmMetadataFillRepository::new(db.clone()));
        let manager = Arc::new(MetadataFillManager::new());
        let id = seed_book(&db, "T", Some(ISBN), true, None, None, None, None, None).await;

        let release = Arc::new(tokio::sync::Notify::new());
        let answer_later = {
            let release = release.clone();
            move |_isbn: String| async move {
                release.notified().await;
                found().await
            }
        };
        let gave_up = tokio::time::timeout(
            Duration::from_millis(100),
            fill_book_detached(repo, manager, id.clone(), answer_later),
        )
        .await;
        assert!(gave_up.is_err(), "the caller stopped listening first");

        release.notify_one();
        let mut summary = None;
        for _ in 0..100 {
            summary = book_field(&db, &id, "summary").await;
            if summary.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(summary.as_deref(), Some("Le premier roman d'Albert Camus."));
    }

    /// The pause itself, on a paused clock.
    #[tokio::test(start_paused = true)]
    async fn single_fills_take_turns_a_pause_apart() {
        let turns = SingleFillTurns::default();
        let start = tokio::time::Instant::now();
        let lookup = Duration::from_secs(3);

        let one = async {
            let mut turn = turns.take().await;
            let began = start.elapsed();
            tokio::time::sleep(lookup).await;
            *turn = Some(tokio::time::Instant::now());
            began
        };
        let (first, second) = tokio::join!(one, async {
            // Asked for while the first lookup is running.
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _turn = turns.take().await;
            start.elapsed()
        });

        assert_eq!(first, Duration::ZERO, "the first fill does not wait");
        assert_eq!(second, lookup + Duration::from_millis(BASE_DELAY_MS));
    }
}
