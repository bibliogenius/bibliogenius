//! Lookup Service — multi-source ISBN metadata resolution
//!
//! Extracted from `api/lookup.rs` so it can be called from both
//! the HTTP handler and FFI (metadata refresh feature).

use futures::future::Either;
use sea_orm::DatabaseConnection;

use crate::modules::integrations::national_catalogs::{
    CATALOGS as NATIONAL_CATALOGS, NationalCatalog,
};
use crate::openlibrary::BookMetadata;

/// True when `isbn` holds nothing to look up once separators are stripped.
///
/// A book without an ISBN travels as an empty string (hub catalog entries
/// carry a non-optional field). Sent to the sources as is, the empty query
/// can come back with an unrelated book, whose cover, title and author then
/// stand in for the real one.
fn is_blank_isbn(isbn: &str) -> bool {
    crate::utils::isbn::plain(isbn).is_empty()
}

/// Resolve book metadata by ISBN, querying multiple sources in priority order.
///
/// Source priority depends on ISBN origin and user language:
/// - French ISBNs (978-2…): BNF SPARQL → SUDOC → BNF SRU → Inventaire → OpenLibrary → Google
/// - German, Spanish and Swedish ISBNs (978-3, 978-84, 978-91): the national
///   catalogue of the registration group → Inventaire → OpenLibrary → Google
/// - Others: Inventaire → OpenLibrary → BNF (if user lang is French) → Google
///
/// Returns `Ok(None)` when no source has data for this ISBN, and without
/// querying any source when the ISBN is blank (see [`is_blank_isbn`]).
///
/// For a lookup the screen waits for before showing the book (a scan, a book
/// being added): a slow OpenLibrary record is not waited for past
/// [`OPENLIBRARY_BUDGET`] once another source has the book. Lookups that
/// load while the book is already shown use
/// [`lookup_metadata_by_isbn_unhurried`].
pub async fn lookup_metadata_by_isbn(
    db: &DatabaseConnection,
    isbn: &str,
    user_lang: Option<&str>,
) -> Result<Option<BookMetadata>, String> {
    lookup(db, isbn, user_lang, Some(OPENLIBRARY_BUDGET)).await
}

/// Same as [`lookup_metadata_by_isbn`], but waits for every source, OpenLibrary
/// included: for lookups nobody is blocked on, where the fields a slow source
/// adds are worth the wait (the bulk gap-fill, a book refreshed or opened in a
/// peer's catalog, whose details load while the book is shown).
pub async fn lookup_metadata_by_isbn_unhurried(
    db: &DatabaseConnection,
    isbn: &str,
    user_lang: Option<&str>,
) -> Result<Option<BookMetadata>, String> {
    lookup(db, isbn, user_lang, None).await
}

async fn lookup(
    db: &DatabaseConnection,
    isbn: &str,
    user_lang: Option<&str>,
    openlibrary_budget: Option<std::time::Duration>,
) -> Result<Option<BookMetadata>, String> {
    use crate::models::installation_profile::Entity as ProfileEntity;
    use sea_orm::EntityTrait;

    if is_blank_isbn(isbn) {
        return Ok(None);
    }

    // Load profile config to check enabled providers and API keys
    let mut disabled_national_catalogs: Vec<&'static str> = Vec::new();
    let (enable_openlibrary, enable_google, enable_inventaire, enable_bnf, google_api_key) =
        match ProfileEntity::find_by_id(1).one(db).await {
            Ok(Some(profile_model)) => {
                let modules: Vec<String> =
                    serde_json::from_str(&profile_model.enabled_modules).unwrap_or_default();
                disabled_national_catalogs = national_catalogs_turned_off(&modules);
                let api_keys: std::collections::HashMap<String, String> = profile_model
                    .api_keys
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                (
                    !modules.contains(&"disable_fallback:openlibrary".to_string()),
                    modules.contains(&"enable_google_books".to_string()),
                    !modules.contains(&"disable_fallback:inventaire".to_string()),
                    !modules.contains(&"disable_fallback:bnf".to_string()),
                    api_keys.get("google_books").cloned(),
                )
            }
            _ => (true, false, true, true, None),
        };

    let clean_isbn = isbn.replace('-', "");
    let is_french_isbn = clean_isbn.starts_with("9782") || clean_isbn.starts_with("97910");

    // `user_lang` now carries the user's reading languages comma-separated (the
    // Flutter clients send `userLanguages`, mirroring federated search); older
    // callers still pass a single interface code, which parses to a one-item list.
    let user_langs: Vec<String> = user_lang
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let user_lang_is_french = user_langs.iter().any(|l| l.starts_with("fr"));

    let plan = Plan {
        french_catalogs: enable_bnf && is_french_isbn,
        national_catalog: national_catalog_for(&clean_isbn, &disabled_national_catalogs),
        national_catalog_budget: openlibrary_budget.map(|_| NATIONAL_CATALOG_BUDGET),
        bnf_for_french_reader: enable_bnf && user_lang_is_french && !is_french_isbn,
        inventaire: enable_inventaire,
        openlibrary: enable_openlibrary,
        google: enable_google,
        openlibrary_budget,
    };
    let sources = LiveSources { google_api_key };
    let answers = gather_answers(&sources, &plan, isbn, &clean_isbn).await;
    Ok(assemble(answers, isbn, &user_langs))
}

/// The national catalogues the profile turned off, by key: a
/// `disable_fallback:<key>` module, as for the other sources.
fn national_catalogs_turned_off(modules: &[String]) -> Vec<&'static str> {
    NATIONAL_CATALOGS
        .iter()
        .map(|c| c.key)
        .filter(|key| modules.contains(&format!("disable_fallback:{}", key)))
        .collect()
}

/// The national catalogue to ask about this ISBN: the one of its registration
/// group, unless it is turned off.
fn national_catalog_for(
    clean_isbn: &str,
    turned_off: &[&'static str],
) -> Option<&'static NationalCatalog> {
    crate::modules::integrations::national_catalogs::catalog_for_isbn(clean_isbn)
        .filter(|c| !turned_off.contains(&c.key))
}

/// Which sources one lookup may query, from the profile's toggles, the ISBN's
/// registration group and the reader's languages.
struct Plan {
    /// BnF SPARQL, then SUDOC, then BnF SRU: French ISBNs only.
    french_catalogs: bool,
    /// The national catalogue of the ISBN's registration group, outside
    /// France, unless the profile turned it off.
    national_catalog: Option<&'static NationalCatalog>,
    /// How long, from the start, the national catalogue is waited for once
    /// Inventaire or OpenLibrary has the book; `None` waits for it.
    national_catalog_budget: Option<std::time::Duration>,
    /// BnF for a non-French ISBN asked by a French reader, as a last resort
    /// before Google.
    bnf_for_french_reader: bool,
    inventaire: bool,
    openlibrary: bool,
    google: bool,
    /// How long, from the start, the OpenLibrary record is waited for once a
    /// catalog (French or national) or Inventaire has the book; `None` waits
    /// for it.
    openlibrary_budget: Option<std::time::Duration>,
}

/// What each source answered for one ISBN.
#[derive(Default)]
struct Answers {
    /// The catalog record: the first French catalog that has the book, the
    /// national catalogue of another registration group, or BnF for a French
    /// reader's non-French ISBN. Its cover is the one the record carried, if
    /// any (only BnF SPARQL gives one).
    catalog: Option<BookMetadata>,
    inventaire: Option<crate::inventaire_client::InventaireMetadata>,
    openlibrary: Option<BookMetadata>,
    google: Option<BookMetadata>,
    covers: Covers,
}

/// The cover each source has for the ISBN, under either of its ISBN-10/13 forms.
#[derive(Default)]
struct Covers {
    inventaire: Option<String>,
    openlibrary: Option<String>,
    google: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoverSource {
    Inventaire,
    OpenLibrary,
    Google,
}

/// The external sources a lookup reads. A seam so the orchestration (what runs
/// at the same time, what waits for what) is testable without the network.
trait LookupSources {
    async fn bnf_sparql(&self, clean_isbn: &str) -> Option<BookMetadata>;
    async fn sudoc(&self, clean_isbn: &str) -> Option<BookMetadata>;
    async fn bnf_sru(&self, clean_isbn: &str) -> Option<BookMetadata>;
    async fn national_catalog(
        &self,
        catalog: &'static NationalCatalog,
        clean_isbn: &str,
    ) -> Option<BookMetadata>;
    async fn inventaire(&self, isbn: &str) -> Option<crate::inventaire_client::InventaireMetadata>;
    async fn openlibrary(&self, isbn: &str) -> Option<BookMetadata>;
    async fn google(&self, isbn: &str) -> Option<BookMetadata>;
    /// One source's cover for exactly this ISBN form.
    async fn cover(&self, source: CoverSource, isbn: &str) -> Option<String>;
}

/// How long, from the start of a lookup someone waits for, the OpenLibrary
/// record is waited for once a French catalog or Inventaire has the book. See
/// [`gather_answers`].
const OPENLIBRARY_BUDGET: std::time::Duration = std::time::Duration::from_millis(1500);

/// How long, from the start of a lookup someone waits for, a national
/// catalogue is waited for once Inventaire or OpenLibrary has the book. See
/// [`national_catalog_within_budget`].
///
/// The DNB answered in 0.6 to 0.9 s on 30 lookups (2026-12-23), and in 1.6 to
/// 1.8 s on the 6 of them it first refused with a 429 and was asked again a
/// second later: the budget covers that second request, not a third.
const NATIONAL_CATALOG_BUDGET: std::time::Duration = std::time::Duration::from_millis(2500);

/// Wait for a national catalogue's answer, but past `budget` only as long as
/// no other source has the book.
///
/// Without a bound a scan could wait for three requests of five seconds each
/// to a busy catalogue, 17 s with the pauses between them, while Inventaire
/// had answered in the first second. The catalogue is still the one source
/// that has most of its country's books, so when nobody else has the book its
/// answer is waited for to the end.
async fn national_catalog_within_budget<F>(
    lookup: F,
    budget: Option<std::time::Duration>,
    found_elsewhere: &std::sync::atomic::AtomicBool,
    found_signal: &tokio::sync::Notify,
) -> Option<BookMetadata>
where
    F: std::future::Future<Output = Option<BookMetadata>>,
{
    let Some(budget) = budget else {
        return lookup.await;
    };
    tokio::pin!(lookup);
    if let Ok(answer) = tokio::time::timeout(budget, &mut lookup).await {
        return answer;
    }
    if found_elsewhere.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let found = found_signal.notified();
    tokio::pin!(found);
    match futures::future::select(lookup, found).await {
        Either::Left((answer, _)) => answer,
        Either::Right(_) => None,
    }
}

/// Ask every source at once, so a lookup waits for its slowest source rather
/// than for the sum of them all.
///
/// The sources used to be asked one after the other: the French catalogs,
/// then the covers, then the gap-fill round. A scanned French book found by
/// SUDOC (about 0.3 s) then waited for OpenLibrary twice in a row, once for
/// its cover and once for its missing fields (0.7 s to 4 s each), so 2 to 5 s
/// in all. The answers are then read in the historical priority order by
/// [`assemble`], so the result does not depend on which source answered first.
///
/// The OpenLibrary record is the exception to waiting for every answer. Once a
/// French catalog or Inventaire has the book, it is waited for until the
/// plan's budget ([`OPENLIBRARY_BUDGET`]) after the start, then dropped: on 60 books of a real
/// library (2026-11-29) it added no book, no summary and no page count, only a
/// publisher on 4 and a year on 1, and cost 2.2 s per lookup on average (0.4 s
/// without it; its record takes 3 to 8 s on a slow day). When neither has the
/// book, OpenLibrary may be the only source that does, and it is waited for.
/// Its covers come from a separate, fast host and are always waited for.
///
/// Those 60 books were measured on a day OpenLibrary was slow, so they
/// undercount what it adds. Its summary is often the only one there is, also
/// for a French book the catalogs have: BnF and SUDOC had none for a Gallimard
/// edition of "L'Etranger" (9782070212002) while OpenLibrary had one in
/// French, and its full answer took 1.3 to 2.2 s on three lookups of an
/// ordinary day and timed out on a fourth (2026-12-01). The budget therefore
/// already drops some summaries, and a French catalog having the book is no
/// reason to shorten it: 0.5 s was tried and lost that summary every time.
///
/// Requests: each record (Inventaire, OpenLibrary, Google) is now asked once,
/// where a miss used to be asked again by the gap-fill round. The covers are
/// asked on every lookup, also when the primary record turns out to carry one
/// or no source has the book: a few light requests (a HEAD for OpenLibrary)
/// traded for not waiting on them after the primary.
async fn gather_answers<S: LookupSources>(
    sources: &S,
    plan: &Plan,
    isbn: &str,
    clean_isbn: &str,
) -> Answers {
    // Lets the national catalogue's wait end once another source has the book.
    let found_elsewhere = std::sync::atomic::AtomicBool::new(false);
    let found_signal = tokio::sync::Notify::new();
    let tell_found_elsewhere = || {
        found_elsewhere.store(true, std::sync::atomic::Ordering::Relaxed);
        found_signal.notify_waiters();
    };
    let catalog = async {
        if plan.french_catalogs {
            first_french_catalog(sources, clean_isbn).await
        } else if let Some(national) = plan.national_catalog {
            national_catalog_within_budget(
                sources.national_catalog(national, clean_isbn),
                plan.national_catalog_budget,
                &found_elsewhere,
                &found_signal,
            )
            .await
        } else {
            None
        }
    };
    let inventaire = async {
        if plan.inventaire {
            let answer = sources.inventaire(isbn).await;
            if answer.is_some() {
                tell_found_elsewhere();
            }
            answer
        } else {
            None
        }
    };
    let openlibrary = async {
        if plan.openlibrary {
            let answer = sources.openlibrary(isbn).await;
            if answer.is_some() {
                tell_found_elsewhere();
            }
            answer
        } else {
            None
        }
    };
    let google = async {
        if plan.google {
            sources.google(isbn).await
        } else {
            None
        }
    };
    let cover = |enabled: bool, source: CoverSource| async move {
        if enabled {
            cover_with_isbn_fallback(isbn, |i| async move { sources.cover(source, &i).await }).await
        } else {
            None
        }
    };

    let deadline = plan
        .openlibrary_budget
        .map(|budget| tokio::time::Instant::now() + budget);
    let records = async {
        // Pinned with tokio's macro, not the standard library's: the
        // flutter_rust_bridge generator reads every file of the crate and
        // fails on any mention of the latter ("unexpected token"), which
        // blocks every regeneration of the FFI bindings.
        let records = async { tokio::join!(catalog, inventaire) };
        tokio::pin!(records);
        tokio::pin!(openlibrary);
        match futures::future::select(records, openlibrary).await {
            Either::Left(((catalog, inventaire), openlibrary)) => {
                let found_elsewhere = catalog.is_some() || inventaire.is_some();
                let openlibrary = if let Some(deadline) = deadline.filter(|_| found_elsewhere) {
                    tokio::time::timeout_at(deadline, openlibrary)
                        .await
                        .unwrap_or_else(|_| {
                            tracing::debug!(
                                "OpenLibrary over its budget for {}, not waited for",
                                isbn
                            );
                            None
                        })
                } else {
                    openlibrary.await
                };
                (catalog, inventaire, openlibrary)
            }
            Either::Right((openlibrary, records)) => {
                let (catalog, inventaire) = records.await;
                (catalog, inventaire, openlibrary)
            }
        }
    };

    let ((catalog, inventaire, openlibrary), google, inv_cover, ol_cover, gb_cover) = tokio::join!(
        records,
        google,
        cover(plan.inventaire, CoverSource::Inventaire),
        cover(plan.openlibrary, CoverSource::OpenLibrary),
        cover(plan.google, CoverSource::Google),
    );

    let mut answers = Answers {
        catalog,
        inventaire,
        openlibrary,
        google,
        covers: Covers {
            inventaire: inv_cover,
            openlibrary: ol_cover,
            google: gb_cover,
        },
    };
    // Only once Inventaire and OpenLibrary have both missed, as in the
    // sequential chain: a rare path, not worth a request on every lookup.
    if plan.bnf_for_french_reader
        && answers.catalog.is_none()
        && answers.inventaire.is_none()
        && answers.openlibrary.is_none()
    {
        answers.catalog = sources.bnf_sparql(clean_isbn).await;
    }
    answers
}

/// How long the BnF SPARQL service is asked alone. Past it, the next French
/// catalogs are asked alongside: on 2026-12-23 the service accepted requests
/// and never answered, and every French ISBN waited for its ten-second
/// timeout before the Sudoc, which had the book in 0.2 s, was even asked.
const BNF_SPARQL_HEAD_START: std::time::Duration = std::time::Duration::from_millis(1500);

/// The French catalogs in their order of trust, each asked only when the one
/// before has not got the book, or, for the first, has not answered within
/// [`BNF_SPARQL_HEAD_START`]. A slow first catalog keeps its rank if it
/// answers before the others have found the book.
async fn first_french_catalog<S: LookupSources>(
    sources: &S,
    clean_isbn: &str,
) -> Option<BookMetadata> {
    let sparql = sources.bnf_sparql(clean_isbn);
    let next = async {
        if let Some(m) = sources.sudoc(clean_isbn).await {
            return Some(m);
        }
        sources.bnf_sru(clean_isbn).await
    };
    // tokio's macro, see `gather_answers`.
    tokio::pin!(sparql);
    tokio::pin!(next);
    match tokio::time::timeout(BNF_SPARQL_HEAD_START, &mut sparql).await {
        Ok(Some(m)) => Some(m),
        Ok(None) => next.await,
        Err(_) => match futures::future::select(sparql, next).await {
            Either::Left((Some(m), _)) | Either::Right((Some(m), _)) => Some(m),
            Either::Left((None, next)) => next.await,
            Either::Right((None, sparql)) => sparql.await,
        },
    }
}

/// Build the result from the sources' answers, whatever order they came in.
///
/// The primary record is the first present in this order: the catalog record,
/// Inventaire, OpenLibrary, Google. (The BnF record for a French reader's
/// non-French ISBN only exists when Inventaire and OpenLibrary both missed,
/// which puts it after them, see [`gather_answers`].) A primary without a
/// cover takes the first cover found among the sources not yet tried for it.
/// Then the fields it left empty are filled from the other records, see
/// [`fill_empty_fields`], and a primary that names no author takes the
/// authors of the first other record that names some.
fn assemble(answers: Answers, isbn: &str, user_langs: &[String]) -> Option<BookMetadata> {
    let Answers {
        catalog,
        mut inventaire,
        mut openlibrary,
        mut google,
        covers,
    } = answers;

    let mut primary = if let Some(mut m) = catalog {
        m.cover_url = m
            .cover_url
            .or(covers.inventaire)
            .or(covers.openlibrary)
            .or(covers.google);
        m
    } else if let Some(mut inv) = inventaire.take() {
        let cover = inv
            .cover_url
            .take()
            .or(covers.openlibrary)
            .or(covers.google);
        metadata_from_inventaire(inv, cover)
    } else if let Some(mut m) = openlibrary.take() {
        // Inventaire's cover is not tried: Inventaire has just missed this ISBN.
        m.cover_url = m.cover_url.or(covers.google);
        m
    } else {
        google.take()?
    };

    // Single target language for summary coherence (ADR-040 cascade): ISBN
    // registration group → title language → first reading language. Used below to
    // reject a wrong-language summary recovered during gap-fill.
    let target_lang = crate::utils::lang::target_summary_language(isbn, &primary.title, user_langs);

    // A catalogue record may name nobody: a national catalogue gives no
    // author rather than a contributor it cannot tell from the illustrator.
    // Same order as the primary's: Inventaire, OpenLibrary, Google.
    if primary.authors.is_empty() {
        let named_elsewhere = [
            inventaire.as_ref().map(|m| &m.authors),
            openlibrary.as_ref().map(|m| &m.authors),
            google.as_ref().map(|m| &m.authors),
        ]
        .into_iter()
        .flatten()
        .find(|authors| !authors.is_empty());
        if let Some(authors) = named_elsewhere {
            primary.authors = authors.clone();
        }
    }

    // Language gate: reject an OpenLibrary/Google summary that is not in the target
    // language before it can fill the gap (Inventaire carries no summary here).
    let mut ol = openlibrary.map(gap_from_book);
    let mut gb = google.map(gap_from_book);
    enforce_summary_language(&mut ol, target_lang.as_deref());
    enforce_summary_language(&mut gb, target_lang.as_deref());

    // Merge precedence: OpenLibrary → Google → Inventaire. OpenLibrary and Google
    // are the only prose-summary sources; Inventaire contributes year / page count
    // / cover only. Since fill is None-only (first value for a field wins) the order
    // matters solely for fields more than one source provides.
    for gap in [ol, gb, inventaire.map(gap_from_inventaire)]
        .into_iter()
        .flatten()
    {
        fill_empty_fields(&mut primary, gap);
    }
    Some(primary)
}

/// The subset of metadata fields the gap-fill round can recover from a secondary
/// source. Kept separate from `BookMetadata` so secondaries need not reconstruct
/// the authoritative fields (title/authors) that gap-fill never touches.
#[derive(Default)]
struct GapFields {
    summary: Option<String>,
    publisher: Option<String>,
    page_count: Option<u32>,
    publication_year: Option<String>,
    cover_url: Option<String>,
}

fn gap_from_book(m: BookMetadata) -> GapFields {
    GapFields {
        summary: m.summary,
        publisher: m.publisher,
        page_count: m.page_count,
        publication_year: m.publication_year,
        cover_url: m.cover_url,
    }
}

fn gap_from_inventaire(m: crate::inventaire_client::InventaireMetadata) -> GapFields {
    GapFields {
        // Inventaire is deliberately NOT a summary source: its `summary` is the
        // one-line Wikidata *description* (e.g. "roman d'Albert Camus"), not prose.
        // It still contributes publisher / year / page count / cover here (its
        // publisher URI is already resolved to a human-readable label upstream).
        summary: None,
        publisher: m.publisher,
        page_count: m.page_count,
        publication_year: m.publication_year,
        cover_url: m.cover_url,
    }
}

/// Drop a gap candidate's summary when it is reliably detected to be in a language
/// other than the target. When the target is unknown or the text language cannot be
/// reliably detected, the summary is kept (no basis to reject → no regression).
///
/// This is the ADR-040 language-coherence gate: a wrong-language auto-summary is
/// worse than none (the add/scan form opens immediately for manual entry anyway).
fn enforce_summary_language(gap: &mut Option<GapFields>, target: Option<&str>) {
    let (Some(g), Some(target)) = (gap.as_mut(), target) else {
        return;
    };
    let Some(text) = g.summary.as_deref() else {
        return;
    };
    if let Some(detected) = crate::utils::lang::detect_text_lang(text)
        && !crate::utils::lang::lang_matches(&detected, target)
    {
        g.summary = None;
    }
}

/// Fill ONLY the empty fields of `primary` from `gap` (None → Some only).
///
/// This is the gap-fill invariant: the authoritative primary source keeps every
/// field it populated; a secondary can only turn a `None` into a `Some`. Accuracy
/// therefore cannot regress relative to the previous first-wins behaviour.
fn fill_empty_fields(primary: &mut BookMetadata, gap: GapFields) {
    if primary.summary.is_none() {
        primary.summary = gap.summary;
    }
    if primary.publisher.is_none() {
        primary.publisher = gap.publisher;
    }
    if primary.page_count.is_none() {
        primary.page_count = gap.page_count;
    }
    if primary.publication_year.is_none() {
        primary.publication_year = gap.publication_year;
    }
    if primary.cover_url.is_none() {
        primary.cover_url = gap.cover_url;
    }
}

// ─── Internal helpers ───────────────────────────────────────────────

fn make_authors_from_name(name: Option<String>) -> Vec<crate::inventaire_client::AuthorMetadata> {
    name.map(|n| {
        vec![crate::inventaire_client::AuthorMetadata {
            name: n,
            birth_year: None,
            death_year: None,
            image_url: None,
            bio: None,
        }]
    })
    .unwrap_or_default()
}

/// Run a cover sub-lookup with the scanned ISBN, then (on a miss) retry with the
/// alternate ISBN-10/13 form. Returns the first form that yields a cover.
async fn cover_with_isbn_fallback<F, Fut>(isbn: &str, fetch: F) -> Option<String>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Option<String>>,
{
    if let Some(url) = fetch(isbn.to_string()).await {
        return Some(url);
    }
    match crate::utils::isbn::alternate_isbn(isbn) {
        Some(alt) => fetch(alt).await,
        None => None,
    }
}

/// Map a SUDOC record onto the lookup result. The `330 $a` abstract is the
/// summary and the `215 $a` extent the page count: both are catalogued in the
/// language of the edition, which for the French ISBNs SUDOC serves is the
/// reader's target language. The mapping used to drop both, so a scanned French
/// book came back with neither even though the record carried them.
fn metadata_from_sudoc(
    sudoc_book: crate::modules::integrations::sudoc::SudocBook,
    cover_url: Option<String>,
) -> BookMetadata {
    BookMetadata {
        title: sudoc_book.title,
        authors: make_authors_from_name(sudoc_book.author),
        publisher: sudoc_book.publisher,
        publication_year: sudoc_book.publication_year.map(|y| y.to_string()),
        cover_url,
        summary: sudoc_book.summary.filter(|s| !s.trim().is_empty()),
        page_count: sudoc_book.page_count,
    }
}

/// Map a BnF record (SPARQL or SRU) onto the lookup result. Shared by both
/// paths so a field cannot be carried by one and dropped by the other, which
/// is how the page count went missing on both for a while.
fn metadata_from_bnf_book(
    bnf_book: crate::modules::integrations::bnf::BnfBook,
    cover_url: Option<String>,
) -> BookMetadata {
    BookMetadata {
        title: bnf_book.title,
        authors: make_authors_from_name(bnf_book.author),
        publisher: bnf_book.publisher,
        publication_year: bnf_book.publication_year.map(|y| y.to_string()),
        cover_url,
        summary: bnf_book.description,
        page_count: bnf_book.page_count,
    }
}

/// Map a national catalogue record onto the lookup result. These catalogues
/// give no cover: the other sources' covers are used.
fn metadata_from_catalog_book(
    book: crate::modules::integrations::marc21::CatalogBook,
) -> BookMetadata {
    BookMetadata {
        title: book.title,
        authors: make_authors_from_name(book.author),
        publisher: book.publisher,
        publication_year: book.publication_year.map(|y| y.to_string()),
        cover_url: None,
        summary: book.summary.filter(|s| !s.trim().is_empty()),
        page_count: book.page_count,
    }
}

/// Map an Inventaire record onto the lookup result when Inventaire is the
/// primary source.
///
/// Inventaire is deliberately NOT a summary source here either: its `summary`
/// is the one-line Wikidata *description* ("roman d'Albert Camus"), not prose.
/// Storing it filled the field with a non-summary and, the field no longer
/// being empty, kept the gap-fill round from recovering a real one from
/// OpenLibrary or Google. Same rule as `gap_from_inventaire`.
fn metadata_from_inventaire(
    inv_metadata: crate::inventaire_client::InventaireMetadata,
    cover_url: Option<String>,
) -> BookMetadata {
    BookMetadata {
        title: inv_metadata.title,
        authors: inv_metadata.authors,
        publisher: inv_metadata.publisher,
        publication_year: inv_metadata.publication_year,
        cover_url,
        summary: None,
        page_count: inv_metadata.page_count,
    }
}

/// The sources over the network.
struct LiveSources {
    google_api_key: Option<String>,
}

impl LookupSources for LiveSources {
    async fn bnf_sparql(&self, clean_isbn: &str) -> Option<BookMetadata> {
        tracing::debug!("Trying BNF SPARQL for ISBN {}", clean_isbn);
        match crate::modules::integrations::bnf::lookup_bnf_isbn(clean_isbn).await {
            Ok(Some(mut bnf_book)) => {
                tracing::info!("BNF found book for ISBN {}: {}", clean_isbn, bnf_book.title);
                let cover_url = bnf_book.cover_url.take();
                Some(metadata_from_bnf_book(bnf_book, cover_url))
            }
            Ok(None) => {
                tracing::debug!("BNF returned no result for ISBN {}", clean_isbn);
                None
            }
            Err(e) => {
                tracing::warn!("BNF lookup failed for {}: {}", clean_isbn, e);
                None
            }
        }
    }

    async fn sudoc(&self, clean_isbn: &str) -> Option<BookMetadata> {
        tracing::debug!("Trying SUDOC for French ISBN {}", clean_isbn);
        match crate::modules::integrations::sudoc::fetch_by_isbn(clean_isbn).await {
            Ok(sudoc_book) => {
                tracing::info!(
                    "SUDOC found book for ISBN {}: {}",
                    clean_isbn,
                    sudoc_book.title
                );
                Some(metadata_from_sudoc(sudoc_book, None))
            }
            Err(e) => {
                tracing::debug!("SUDOC lookup failed for {}: {}", clean_isbn, e);
                None
            }
        }
    }

    async fn bnf_sru(&self, clean_isbn: &str) -> Option<BookMetadata> {
        tracing::debug!("Trying BNF SRU for French ISBN {}", clean_isbn);
        match crate::modules::integrations::bnf::lookup_bnf_sru(clean_isbn).await {
            Ok(Some(bnf_book)) => {
                tracing::info!(
                    "BNF SRU found book for ISBN {}: {}",
                    clean_isbn,
                    bnf_book.title
                );
                // BNF SRU cover URLs (catalogue.bnf.fr/couverture?...) are speculative:
                // they are generated from the ARK ID but often return a placeholder,
                // not a real cover. Dropped so the other sources' covers are used.
                Some(metadata_from_bnf_book(bnf_book, None))
            }
            Ok(None) => {
                tracing::debug!("BNF SRU returned no result for ISBN {}", clean_isbn);
                None
            }
            Err(e) => {
                tracing::debug!("BNF SRU lookup failed for {}: {}", clean_isbn, e);
                None
            }
        }
    }

    async fn national_catalog(
        &self,
        catalog: &'static NationalCatalog,
        clean_isbn: &str,
    ) -> Option<BookMetadata> {
        tracing::debug!("Trying {} for ISBN {}", catalog.name, clean_isbn);
        match crate::modules::integrations::national_catalogs::lookup_isbn(catalog, clean_isbn)
            .await
        {
            Ok(Some(book)) => {
                tracing::info!(
                    "{} found book for ISBN {}: {}",
                    catalog.name,
                    clean_isbn,
                    book.title
                );
                Some(metadata_from_catalog_book(book))
            }
            Ok(None) => {
                tracing::debug!("{} has no record for ISBN {}", catalog.name, clean_isbn);
                None
            }
            Err(e) => {
                tracing::debug!("{} lookup failed for {}: {}", catalog.name, clean_isbn, e);
                None
            }
        }
    }

    async fn inventaire(&self, isbn: &str) -> Option<crate::inventaire_client::InventaireMetadata> {
        tracing::debug!("Trying Inventaire for ISBN {}", isbn);
        match crate::inventaire_client::fetch_inventaire_metadata(isbn).await {
            Ok(m) => {
                tracing::info!("Inventaire found book for ISBN {}: {}", isbn, m.title);
                Some(m)
            }
            Err(e) => {
                tracing::debug!("Inventaire lookup failed for {}: {}", isbn, e);
                None
            }
        }
    }

    async fn openlibrary(&self, isbn: &str) -> Option<BookMetadata> {
        tracing::debug!("Trying OpenLibrary for ISBN {}", isbn);
        match crate::openlibrary::fetch_book_metadata(isbn).await {
            Ok(m) => {
                tracing::info!("OpenLibrary found book for ISBN {}: {}", isbn, m.title);
                Some(m)
            }
            Err(e) => {
                tracing::debug!("OpenLibrary lookup failed for {}: {}", isbn, e);
                None
            }
        }
    }

    async fn google(&self, isbn: &str) -> Option<BookMetadata> {
        match crate::google_books::fetch_book_metadata(isbn, self.google_api_key.as_deref()).await {
            Ok(m) => Some(m),
            Err(e) => {
                tracing::debug!("Google Books lookup failed for {}: {}", isbn, e);
                None
            }
        }
    }

    async fn cover(&self, source: CoverSource, isbn: &str) -> Option<String> {
        match source {
            CoverSource::Inventaire => crate::inventaire_client::fetch_cover_url(isbn).await,
            CoverSource::OpenLibrary => crate::openlibrary::fetch_cover_url(isbn).await,
            CoverSource::Google => {
                crate::google_books::fetch_cover_url(isbn, self.google_api_key.as_deref()).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blank_isbn_is_not_a_lookup_key() {
        assert!(is_blank_isbn(""));
        assert!(is_blank_isbn("   "));
        assert!(is_blank_isbn(" - - "));
        assert!(!is_blank_isbn("978-2-264-07195-8"));
    }

    /// A book without an ISBN reached the sources with an empty query, and one
    /// of them answered with an unrelated book that was then shown, and added,
    /// in its place. This checks the guard is wired in; it is not hermetic:
    /// without the guard, the failed profile read falls back to the default
    /// providers and the lookup goes to the live sources.
    #[tokio::test]
    async fn a_blank_isbn_resolves_to_nothing_without_querying_any_source() {
        let db = DatabaseConnection::Disconnected;
        assert!(matches!(
            lookup_metadata_by_isbn(&db, "", None).await,
            Ok(None)
        ));
        assert!(matches!(
            lookup_metadata_by_isbn(&db, " - ", None).await,
            Ok(None)
        ));
    }

    fn book(
        summary: Option<&str>,
        page_count: Option<u32>,
        year: Option<&str>,
        cover: Option<&str>,
    ) -> BookMetadata {
        BookMetadata {
            title: "Primary Title".to_string(),
            authors: vec![],
            publisher: Some("Primary Publisher".to_string()),
            publication_year: year.map(str::to_string),
            cover_url: cover.map(str::to_string),
            summary: summary.map(str::to_string),
            page_count,
        }
    }

    fn sudoc_book(
        summary: Option<&str>,
        page_count: Option<u32>,
    ) -> crate::modules::integrations::sudoc::SudocBook {
        crate::modules::integrations::sudoc::SudocBook {
            title: "Martin Eden".to_string(),
            author: Some("Jack London".to_string()),
            publisher: Some("Phébus".to_string()),
            publication_year: Some(2012),
            dewey: None,
            subjects: vec![],
            summary: summary.map(str::to_string),
            page_count,
            ppn: "166408476".to_string(),
            raw_data: None,
        }
    }

    /// The SUDOC mapping used to hard-code both fields to `None`, so a French
    /// book whose record carried a back-cover abstract and an extent came back
    /// with neither.
    #[test]
    fn sudoc_mapping_keeps_the_summary_and_the_page_count() {
        let meta = metadata_from_sudoc(
            sudoc_book(Some("La quatrième de couverture indique : ..."), Some(456)),
            Some("https://covers.example/1.jpg".to_string()),
        );

        assert_eq!(meta.title, "Martin Eden");
        assert_eq!(meta.authors.len(), 1);
        assert_eq!(meta.authors[0].name, "Jack London");
        assert_eq!(meta.publisher.as_deref(), Some("Phébus"));
        assert_eq!(meta.publication_year.as_deref(), Some("2012"));
        assert_eq!(
            meta.cover_url.as_deref(),
            Some("https://covers.example/1.jpg")
        );
        assert_eq!(
            meta.summary.as_deref(),
            Some("La quatrième de couverture indique : ...")
        );
        assert_eq!(meta.page_count, Some(456));
    }

    #[test]
    fn bnf_mapping_carries_every_field_of_the_record() {
        let meta = metadata_from_bnf_book(
            crate::modules::integrations::bnf::BnfBook {
                title: "Martin Eden".to_string(),
                author: Some("Jack London".to_string()),
                publisher: Some("Phébus".to_string()),
                publication_year: Some(2001),
                isbn: Some("9782752905536".to_string()),
                cover_url: None,
                bnf_uri: "https://catalogue.bnf.fr/ark:/12148/cb372207481".to_string(),
                description: Some("Roman.".to_string()),
                page_count: Some(438),
            },
            Some("https://covers.example/2.jpg".to_string()),
        );

        assert_eq!(meta.title, "Martin Eden");
        assert_eq!(meta.authors.len(), 1);
        assert_eq!(meta.authors[0].name, "Jack London");
        assert_eq!(meta.publisher.as_deref(), Some("Phébus"));
        assert_eq!(meta.publication_year.as_deref(), Some("2001"));
        assert_eq!(
            meta.cover_url.as_deref(),
            Some("https://covers.example/2.jpg")
        );
        assert_eq!(meta.summary.as_deref(), Some("Roman."));
        assert_eq!(meta.page_count, Some(438));
    }

    /// A blank abstract must stay `None` so the gap-fill round can still
    /// recover a summary from the secondary sources.
    #[test]
    fn sudoc_mapping_treats_a_blank_summary_as_absent() {
        let meta = metadata_from_sudoc(sudoc_book(Some("   "), None), None);
        assert_eq!(meta.summary, None);
        assert_eq!(meta.page_count, None);
    }

    #[test]
    fn fill_populates_only_empty_fields() {
        let mut primary = book(None, None, None, None);
        fill_empty_fields(
            &mut primary,
            GapFields {
                summary: Some("Recovered summary".to_string()),
                publisher: None,
                page_count: Some(321),
                publication_year: Some("1999".to_string()),
                cover_url: Some("http://cover".to_string()),
            },
        );
        assert_eq!(primary.summary.as_deref(), Some("Recovered summary"));
        assert_eq!(primary.page_count, Some(321));
        assert_eq!(primary.publication_year.as_deref(), Some("1999"));
        assert_eq!(primary.cover_url.as_deref(), Some("http://cover"));
    }

    #[test]
    fn fill_populates_publisher_when_primary_lacks_it() {
        // Primary (e.g. a BNF record) returned no publisher → recover it.
        let mut primary = book(None, None, None, None);
        primary.publisher = None;
        fill_empty_fields(
            &mut primary,
            GapFields {
                publisher: Some("Gallimard".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(primary.publisher.as_deref(), Some("Gallimard"));
    }

    #[test]
    fn fill_never_overwrites_existing_fields() {
        let mut primary = book(
            Some("Authoritative"),
            Some(100),
            Some("2010"),
            Some("http://primary-cover"),
        );
        fill_empty_fields(
            &mut primary,
            GapFields {
                summary: Some("Secondary summary".to_string()),
                publisher: Some("Secondary Publisher".to_string()),
                page_count: Some(999),
                publication_year: Some("1800".to_string()),
                cover_url: Some("http://secondary-cover".to_string()),
            },
        );
        // Every field the primary set must be untouched.
        assert_eq!(primary.summary.as_deref(), Some("Authoritative"));
        assert_eq!(primary.publisher.as_deref(), Some("Primary Publisher"));
        assert_eq!(primary.page_count, Some(100));
        assert_eq!(primary.publication_year.as_deref(), Some("2010"));
        assert_eq!(primary.cover_url.as_deref(), Some("http://primary-cover"));
    }

    #[test]
    fn fill_handles_partial_gaps_independently() {
        // Primary has a summary and a cover but is missing page count and year.
        let mut primary = book(Some("Has summary"), None, None, Some("http://has-cover"));
        fill_empty_fields(
            &mut primary,
            GapFields {
                summary: Some("Should be ignored".to_string()),
                publisher: None,
                page_count: Some(250),
                publication_year: Some("2021".to_string()),
                cover_url: Some("http://ignored".to_string()),
            },
        );
        assert_eq!(primary.summary.as_deref(), Some("Has summary"));
        assert_eq!(primary.cover_url.as_deref(), Some("http://has-cover"));
        assert_eq!(primary.page_count, Some(250));
        assert_eq!(primary.publication_year.as_deref(), Some("2021"));
    }

    #[test]
    fn fill_with_empty_gap_leaves_primary_unchanged() {
        let mut primary = book(None, None, Some("2005"), None);
        fill_empty_fields(&mut primary, GapFields::default());
        assert_eq!(primary.summary, None);
        assert_eq!(primary.page_count, None);
        assert_eq!(primary.publication_year.as_deref(), Some("2005"));
        assert_eq!(primary.cover_url, None);
    }

    #[test]
    fn fill_applied_in_priority_order_first_non_none_wins() {
        // Simulate the round merge order: Inventaire → OpenLibrary → Google.
        let mut primary = book(None, None, None, None);
        // Inventaire fills summary only.
        fill_empty_fields(
            &mut primary,
            GapFields {
                summary: Some("From Inventaire".to_string()),
                ..Default::default()
            },
        );
        // OpenLibrary would also have a summary but must not override; it fills year.
        fill_empty_fields(
            &mut primary,
            GapFields {
                summary: Some("From OpenLibrary".to_string()),
                publication_year: Some("1984".to_string()),
                ..Default::default()
            },
        );
        // Google fills the page count that nobody had yet.
        fill_empty_fields(
            &mut primary,
            GapFields {
                page_count: Some(412),
                ..Default::default()
            },
        );
        assert_eq!(primary.summary.as_deref(), Some("From Inventaire"));
        assert_eq!(primary.publication_year.as_deref(), Some("1984"));
        assert_eq!(primary.page_count, Some(412));
    }

    // ── Summary language coherence (ADR-040) ──────────────────────────

    const FR_SUMMARY: &str = "Ce roman raconte l'histoire d'une famille de mineurs \
         dans le nord de la France, leur misère quotidienne et la grande grève qui \
         embrase le bassin houiller au dix-neuvième siècle.";
    const EN_SUMMARY: &str = "This novel tells the story of a family of coal miners \
         in the north of France, their daily hardship and the great strike that \
         sets the mining district ablaze in the nineteenth century.";

    fn gap_with_summary(summary: &str) -> Option<GapFields> {
        Some(GapFields {
            summary: Some(summary.to_string()),
            ..Default::default()
        })
    }

    #[test]
    fn enforce_drops_wrong_language_summary() {
        // Target French, candidate English → summary rejected.
        let mut gap = gap_with_summary(EN_SUMMARY);
        enforce_summary_language(&mut gap, Some("fr"));
        assert_eq!(gap.unwrap().summary, None);
    }

    #[test]
    fn enforce_keeps_matching_language_summary() {
        let mut gap = gap_with_summary(FR_SUMMARY);
        enforce_summary_language(&mut gap, Some("fr"));
        assert_eq!(gap.unwrap().summary.as_deref(), Some(FR_SUMMARY));
    }

    #[test]
    fn enforce_keeps_summary_when_target_unknown() {
        // No target → no basis to reject (preserves pre-ADR-040 behaviour).
        let mut gap = gap_with_summary(EN_SUMMARY);
        enforce_summary_language(&mut gap, None);
        assert_eq!(gap.unwrap().summary.as_deref(), Some(EN_SUMMARY));
    }

    #[test]
    fn enforce_keeps_undetectable_summary() {
        // Too short for a reliable detection → kept rather than wrongly dropped.
        let mut gap = gap_with_summary("Roman.");
        enforce_summary_language(&mut gap, Some("fr"));
        assert!(gap.unwrap().summary.is_some());
    }

    fn inventaire_record() -> crate::inventaire_client::InventaireMetadata {
        crate::inventaire_client::InventaireMetadata {
            title: "L'Étranger".to_string(),
            authors: vec![crate::inventaire_client::AuthorMetadata {
                name: "Albert Camus".to_string(),
                birth_year: Some("1913".to_string()),
                death_year: Some("1960".to_string()),
                image_url: None,
                bio: None,
            }],
            publisher: Some("Gallimard".to_string()),
            publication_year: Some("1942".to_string()),
            cover_url: Some("http://cover".to_string()),
            inventaire_uri: "wd:Q163297".to_string(),
            summary: Some("roman d'Albert Camus".to_string()),
            page_count: Some(159),
        }
    }

    /// Inventaire's `summary` is the one-line Wikidata description ("roman
    /// d'Albert Camus", "livre de Roald Dahl"), never prose. The primary path
    /// used to store it as the book's summary, which both showed a non-summary
    /// to the reader and, the field being filled, stopped the gap-fill round
    /// from recovering a real one. Same rule as `gap_from_inventaire`.
    #[test]
    fn inventaire_primary_never_carries_summary() {
        let meta = metadata_from_inventaire(inventaire_record(), Some("http://cover".to_string()));

        assert_eq!(meta.summary, None);
        // The other fields survive, author details included.
        assert_eq!(meta.title, "L'Étranger");
        assert_eq!(meta.authors.len(), 1);
        assert_eq!(meta.authors[0].name, "Albert Camus");
        assert_eq!(meta.authors[0].birth_year.as_deref(), Some("1913"));
        assert_eq!(meta.publisher.as_deref(), Some("Gallimard"));
        assert_eq!(meta.publication_year.as_deref(), Some("1942"));
        assert_eq!(meta.cover_url.as_deref(), Some("http://cover"));
        assert_eq!(meta.page_count, Some(159));
    }

    #[test]
    fn inventaire_gap_never_carries_summary() {
        let inv = inventaire_record();
        let gap = gap_from_inventaire(inv);
        assert_eq!(gap.summary, None);
        // But the other fields survive for gap-fill (publisher label included).
        assert_eq!(gap.publisher.as_deref(), Some("Gallimard"));
        assert_eq!(gap.publication_year.as_deref(), Some("1942"));
        assert_eq!(gap.page_count, Some(159));
        assert_eq!(gap.cover_url.as_deref(), Some("http://cover"));
    }

    // ── Orchestration: every source at once, the historical priority kept ──

    use std::sync::Mutex;
    use std::time::Duration;

    const FRENCH_ISBN: &str = "9782070361335";
    const ENGLISH_ISBN: &str = "9780140449136";

    fn record(title: &str) -> BookMetadata {
        BookMetadata {
            title: title.to_string(),
            authors: vec![],
            publisher: None,
            publication_year: None,
            cover_url: None,
            summary: None,
            page_count: None,
        }
    }

    fn inventaire_titled(title: &str) -> crate::inventaire_client::InventaireMetadata {
        crate::inventaire_client::InventaireMetadata {
            title: title.to_string(),
            cover_url: None,
            ..inventaire_record()
        }
    }

    /// Sources that answer after `delay`, with a title per source that has the
    /// book, and keep the list of what was asked.
    #[derive(Default)]
    struct FakeSources {
        delay: Duration,
        bnf: Option<&'static str>,
        sudoc: Option<&'static str>,
        bnf_sru: Option<&'static str>,
        national: Option<&'static str>,
        inventaire: Option<&'static str>,
        openlibrary: Option<&'static str>,
        google: Option<&'static str>,
        /// The BnF SPARQL service's own delay, when it differs from the others'.
        bnf_delay: Option<Duration>,
        /// The national catalogue's own delay, when it differs from the others'.
        national_delay: Option<Duration>,
        /// OpenLibrary's own delay, when it differs from the others'.
        openlibrary_delay: Option<Duration>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeSources {
        async fn answer(&self, call: &str, title: Option<&str>) -> Option<BookMetadata> {
            self.answer_after(self.delay, call, title).await
        }

        async fn answer_after(
            &self,
            delay: Duration,
            call: &str,
            title: Option<&str>,
        ) -> Option<BookMetadata> {
            self.calls.lock().unwrap().push(call.to_string());
            tokio::time::sleep(delay).await;
            title.map(record)
        }

        fn asked(&self, call: &str) -> bool {
            self.calls.lock().unwrap().iter().any(|c| c == call)
        }
    }

    impl LookupSources for FakeSources {
        async fn bnf_sparql(&self, _: &str) -> Option<BookMetadata> {
            self.answer_after(self.bnf_delay.unwrap_or(self.delay), "bnf", self.bnf)
                .await
        }
        async fn sudoc(&self, _: &str) -> Option<BookMetadata> {
            self.answer("sudoc", self.sudoc).await
        }
        async fn bnf_sru(&self, _: &str) -> Option<BookMetadata> {
            self.answer("bnf_sru", self.bnf_sru).await
        }
        async fn national_catalog(
            &self,
            catalog: &'static NationalCatalog,
            _: &str,
        ) -> Option<BookMetadata> {
            let delay = self.national_delay.unwrap_or(self.delay);
            self.answer_after(delay, catalog.key, self.national).await
        }
        async fn inventaire(
            &self,
            _: &str,
        ) -> Option<crate::inventaire_client::InventaireMetadata> {
            self.answer("inventaire", self.inventaire)
                .await
                .map(|m| inventaire_titled(&m.title))
        }
        async fn openlibrary(&self, _: &str) -> Option<BookMetadata> {
            let delay = self.openlibrary_delay.unwrap_or(self.delay);
            self.answer_after(delay, "openlibrary", self.openlibrary)
                .await
        }
        async fn google(&self, _: &str) -> Option<BookMetadata> {
            self.answer("google", self.google).await
        }
        async fn cover(&self, source: CoverSource, isbn: &str) -> Option<String> {
            self.answer(&format!("cover {source:?} {isbn}"), None).await;
            None
        }
    }

    fn every_source() -> Plan {
        Plan {
            french_catalogs: true,
            national_catalog: None,
            national_catalog_budget: Some(NATIONAL_CATALOG_BUDGET),
            bnf_for_french_reader: false,
            inventaire: true,
            openlibrary: true,
            google: true,
            openlibrary_budget: Some(OPENLIBRARY_BUDGET),
        }
    }

    /// A French book that BnF misses and SUDOC has: the catalog chain takes two
    /// answers, the covers two (each retried under the other ISBN form), the
    /// records one. Asked one after the other, the sources took 2 + 2 + 1 (and
    /// gap-fill) answers; asked together, the lookup takes the longest branch.
    #[tokio::test(start_paused = true)]
    async fn the_lookup_waits_for_its_slowest_source_not_their_sum() {
        let sources = FakeSources {
            delay: Duration::from_secs(1),
            sudoc: Some("Sudoc"),
            inventaire: Some("Inventaire"),
            openlibrary: Some("OpenLibrary"),
            ..Default::default()
        };
        let start = tokio::time::Instant::now();
        let answers = gather_answers(&sources, &every_source(), FRENCH_ISBN, FRENCH_ISBN).await;
        assert_eq!(start.elapsed(), Duration::from_secs(2));
        assert_eq!(answers.catalog.map(|m| m.title).as_deref(), Some("Sudoc"));
        assert!(answers.inventaire.is_some());
        assert!(answers.openlibrary.is_some());
    }

    /// A slow OpenLibrary record is not waited for past its budget once a
    /// French catalog or Inventaire has the book: on 60 books of a real library
    /// (2026-11-29) it added no book, no summary and no page count, and cost
    /// 2.2 s per lookup on average (0.4 s without it).
    #[tokio::test(start_paused = true)]
    async fn a_slow_openlibrary_is_not_waited_for_when_another_source_has_the_book() {
        let sources = FakeSources {
            delay: Duration::from_millis(500),
            openlibrary_delay: Some(Duration::from_secs(5)),
            sudoc: Some("Sudoc"),
            openlibrary: Some("OpenLibrary"),
            ..Default::default()
        };
        let start = tokio::time::Instant::now();
        let answers = gather_answers(&sources, &every_source(), FRENCH_ISBN, FRENCH_ISBN).await;
        assert_eq!(start.elapsed(), OPENLIBRARY_BUDGET);
        assert_eq!(answers.catalog.map(|m| m.title).as_deref(), Some("Sudoc"));
        assert!(answers.openlibrary.is_none());
    }

    /// The bulk gap-fill runs in the background, where nobody waits for the
    /// answer and the fields OpenLibrary adds are the point: no budget there.
    #[tokio::test(start_paused = true)]
    async fn without_a_budget_a_slow_openlibrary_is_waited_for() {
        let sources = FakeSources {
            delay: Duration::from_millis(500),
            openlibrary_delay: Some(Duration::from_secs(5)),
            sudoc: Some("Sudoc"),
            openlibrary: Some("OpenLibrary"),
            ..Default::default()
        };
        let plan = Plan {
            openlibrary_budget: None,
            ..every_source()
        };
        let start = tokio::time::Instant::now();
        let answers = gather_answers(&sources, &plan, FRENCH_ISBN, FRENCH_ISBN).await;
        assert_eq!(start.elapsed(), Duration::from_secs(5));
        assert!(answers.openlibrary.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn an_openlibrary_answer_within_its_budget_is_kept() {
        let sources = FakeSources {
            delay: Duration::from_millis(500),
            openlibrary_delay: Some(Duration::from_millis(1200)),
            inventaire: Some("Inventaire"),
            openlibrary: Some("OpenLibrary"),
            ..Default::default()
        };
        let start = tokio::time::Instant::now();
        let answers = gather_answers(&sources, &every_source(), FRENCH_ISBN, FRENCH_ISBN).await;
        assert_eq!(start.elapsed(), Duration::from_millis(1500));
        assert!(answers.openlibrary.is_some());
    }

    /// A French catalog having the book does not shorten the wait: the
    /// catalogs often carry no summary, and OpenLibrary's is then the only one.
    /// Here its answer comes after the catalog and the covers, within the
    /// budget.
    #[tokio::test(start_paused = true)]
    async fn openlibrary_is_still_waited_for_when_a_french_catalog_has_the_book() {
        let sources = FakeSources {
            delay: Duration::from_millis(100),
            openlibrary_delay: Some(Duration::from_millis(1300)),
            sudoc: Some("Sudoc"),
            openlibrary: Some("OpenLibrary"),
            ..Default::default()
        };
        let start = tokio::time::Instant::now();
        let answers = gather_answers(&sources, &every_source(), FRENCH_ISBN, FRENCH_ISBN).await;
        assert_eq!(start.elapsed(), Duration::from_millis(1300));
        assert_eq!(answers.catalog.map(|m| m.title).as_deref(), Some("Sudoc"));
        assert!(answers.openlibrary.is_some());
    }

    /// When neither the French catalogs nor Inventaire have the book,
    /// OpenLibrary may be the only source that does: it is waited for.
    #[tokio::test(start_paused = true)]
    async fn openlibrary_is_waited_for_when_no_other_source_has_the_book() {
        let sources = FakeSources {
            delay: Duration::from_millis(500),
            openlibrary_delay: Some(Duration::from_secs(5)),
            openlibrary: Some("OpenLibrary"),
            ..Default::default()
        };
        let start = tokio::time::Instant::now();
        let answers = gather_answers(&sources, &every_source(), FRENCH_ISBN, FRENCH_ISBN).await;
        assert_eq!(start.elapsed(), Duration::from_secs(5));
        assert_eq!(
            answers.openlibrary.map(|m| m.title).as_deref(),
            Some("OpenLibrary")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_french_catalog_that_has_the_book_spares_the_next_ones() {
        let sources = FakeSources {
            bnf: Some("BnF"),
            ..Default::default()
        };
        gather_answers(&sources, &every_source(), FRENCH_ISBN, FRENCH_ISBN).await;
        assert!(sources.asked("bnf"));
        assert!(!sources.asked("sudoc"));
        assert!(!sources.asked("bnf_sru"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_disabled_source_is_never_asked() {
        let sources = FakeSources::default();
        let plan = Plan {
            french_catalogs: false,
            national_catalog: None,
            national_catalog_budget: Some(NATIONAL_CATALOG_BUDGET),
            bnf_for_french_reader: false,
            inventaire: false,
            openlibrary: true,
            google: false,
            openlibrary_budget: Some(OPENLIBRARY_BUDGET),
        };
        gather_answers(&sources, &plan, FRENCH_ISBN, FRENCH_ISBN).await;
        let calls = sources.calls.lock().unwrap().clone();
        assert!(!calls.is_empty());
        assert!(
            calls
                .iter()
                .all(|c| c == "openlibrary" || c.starts_with("cover OpenLibrary")),
            "{calls:?}"
        );
    }

    fn french_reader_plan() -> Plan {
        Plan {
            french_catalogs: false,
            bnf_for_french_reader: true,
            ..every_source()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bnf_is_not_asked_about_a_foreign_isbn_another_source_has() {
        let sources = FakeSources {
            bnf: Some("BnF"),
            openlibrary: Some("OpenLibrary"),
            ..Default::default()
        };
        let answers =
            gather_answers(&sources, &french_reader_plan(), ENGLISH_ISBN, ENGLISH_ISBN).await;
        assert!(!sources.asked("bnf"));
        assert!(answers.catalog.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn bnf_answers_a_french_reader_before_google_when_the_others_miss() {
        let sources = FakeSources {
            bnf: Some("BnF"),
            google: Some("Google"),
            ..Default::default()
        };
        let answers =
            gather_answers(&sources, &french_reader_plan(), ENGLISH_ISBN, ENGLISH_ISBN).await;
        let langs = vec!["fr".to_string()];
        let book = assemble(answers, ENGLISH_ISBN, &langs).unwrap();
        assert_eq!(book.title, "BnF");
    }

    const GERMAN_ISBN: &str = "9783551518415";

    /// What `lookup` plans for a German ISBN asked by a French reader.
    fn german_isbn_plan() -> Plan {
        Plan {
            french_catalogs: false,
            national_catalog: crate::modules::integrations::national_catalogs::catalog_for_isbn(
                GERMAN_ISBN,
            ),
            bnf_for_french_reader: true,
            ..every_source()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_german_isbn_is_asked_to_the_german_catalogue_whatever_the_reader_reads() {
        let sources = FakeSources {
            national: Some("DNB"),
            openlibrary: Some("OpenLibrary"),
            ..Default::default()
        };
        let answers = gather_answers(&sources, &german_isbn_plan(), GERMAN_ISBN, GERMAN_ISBN).await;
        assert!(sources.asked("dnb"));
        let langs = vec!["fr".to_string()];
        let book = assemble(answers, GERMAN_ISBN, &langs).unwrap();
        assert_eq!(book.title, "DNB");
    }

    #[tokio::test(start_paused = true)]
    async fn a_national_catalogue_record_is_not_replaced_by_the_bnf_last_resort() {
        let sources = FakeSources {
            national: Some("DNB"),
            bnf: Some("BnF"),
            ..Default::default()
        };
        let answers = gather_answers(&sources, &german_isbn_plan(), GERMAN_ISBN, GERMAN_ISBN).await;
        assert!(!sources.asked("bnf"));
        assert_eq!(answers.catalog.map(|m| m.title).as_deref(), Some("DNB"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_national_catalogue_is_asked_alongside_the_other_sources_not_before() {
        let sources = FakeSources {
            delay: Duration::from_secs(1),
            national: Some("DNB"),
            inventaire: Some("Inventaire"),
            ..Default::default()
        };
        let start = tokio::time::Instant::now();
        gather_answers(&sources, &german_isbn_plan(), GERMAN_ISBN, GERMAN_ISBN).await;
        // Two seconds as without the catalogue: a cover nobody has is asked
        // under both forms of the ISBN.
        assert_eq!(start.elapsed(), Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn no_national_catalogue_is_asked_about_a_french_or_an_english_isbn() {
        for isbn in [FRENCH_ISBN, ENGLISH_ISBN] {
            let sources = FakeSources::default();
            let plan = Plan {
                french_catalogs: isbn == FRENCH_ISBN,
                national_catalog: crate::modules::integrations::national_catalogs::catalog_for_isbn(
                    isbn,
                ),
                ..every_source()
            };
            gather_answers(&sources, &plan, isbn, isbn).await;
            for catalog in NATIONAL_CATALOGS.iter() {
                assert!(!sources.asked(catalog.key), "{} for {isbn}", catalog.key);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_national_catalogue_is_dropped_when_only_openlibrary_finds_the_book_later() {
        let sources = FakeSources {
            openlibrary: Some("OpenLibrary"),
            openlibrary_delay: Some(Duration::from_secs(4)),
            ..slow_german_catalogue()
        };
        let start = tokio::time::Instant::now();
        let answers = gather_answers(&sources, &german_isbn_plan(), GERMAN_ISBN, GERMAN_ISBN).await;
        assert_eq!(start.elapsed(), Duration::from_secs(4));
        assert!(answers.catalog.is_none());
        assert!(answers.openlibrary.is_some());
    }

    fn named(title: &str, author: &str) -> BookMetadata {
        BookMetadata {
            authors: make_authors_from_name(Some(author.to_string())),
            ..record(title)
        }
    }

    #[test]
    fn a_catalogue_record_naming_nobody_takes_its_authors_from_another_source() {
        let book = assemble(
            Answers {
                catalog: Some(record("Der Grüffelo")),
                openlibrary: Some(named("The Gruffalo", "Julia Donaldson")),
                google: Some(named("Gruffalo", "Somebody Else")),
                ..Default::default()
            },
            GERMAN_ISBN,
            &[],
        )
        .unwrap();
        assert_eq!(book.title, "Der Grüffelo");
        assert_eq!(book.authors.len(), 1);
        assert_eq!(book.authors[0].name, "Julia Donaldson");
    }

    #[test]
    fn a_catalogue_record_keeps_the_author_it_names() {
        let book = assemble(
            Answers {
                catalog: Some(named("Das Neinhorn", "Marc-Uwe Kling")),
                inventaire: Some(inventaire_titled("Inventaire")),
                ..Default::default()
            },
            GERMAN_ISBN,
            &[],
        )
        .unwrap();
        assert_eq!(book.authors.len(), 1);
        assert_eq!(book.authors[0].name, "Marc-Uwe Kling");
    }

    const SPARQL_TIMEOUT: Duration = Duration::from_secs(10);

    #[tokio::test(start_paused = true)]
    async fn a_silent_first_french_catalog_does_not_hold_back_the_next_ones() {
        let sources = FakeSources {
            bnf_delay: Some(SPARQL_TIMEOUT),
            sudoc: Some("Sudoc"),
            ..Default::default()
        };
        let start = tokio::time::Instant::now();
        let book = first_french_catalog(&sources, FRENCH_ISBN).await;
        assert_eq!(book.unwrap().title, "Sudoc");
        assert_eq!(start.elapsed(), BNF_SPARQL_HEAD_START);
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_french_catalog_that_answers_in_time_is_asked_alone() {
        let sources = FakeSources {
            bnf: Some("BnF"),
            bnf_delay: Some(Duration::from_secs(1)),
            sudoc: Some("Sudoc"),
            ..Default::default()
        };
        let book = first_french_catalog(&sources, FRENCH_ISBN).await;
        assert_eq!(book.unwrap().title, "BnF");
        assert!(!sources.asked("sudoc"));
        assert!(!sources.asked("bnf_sru"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_first_french_catalog_is_still_waited_for_when_the_others_miss() {
        let sources = FakeSources {
            bnf: Some("BnF"),
            bnf_delay: Some(Duration::from_secs(4)),
            ..Default::default()
        };
        let start = tokio::time::Instant::now();
        let book = first_french_catalog(&sources, FRENCH_ISBN).await;
        assert_eq!(book.unwrap().title, "BnF");
        assert_eq!(start.elapsed(), Duration::from_secs(4));
        assert!(sources.asked("sudoc"));
        assert!(sources.asked("bnf_sru"));
    }

    fn slow_german_catalogue() -> FakeSources {
        FakeSources {
            national: Some("DNB"),
            national_delay: Some(Duration::from_secs(17)),
            ..Default::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_national_catalogue_is_not_waited_for_when_another_source_has_the_book() {
        let sources = FakeSources {
            inventaire: Some("Inventaire"),
            ..slow_german_catalogue()
        };
        let start = tokio::time::Instant::now();
        let answers = gather_answers(&sources, &german_isbn_plan(), GERMAN_ISBN, GERMAN_ISBN).await;
        assert_eq!(start.elapsed(), NATIONAL_CATALOG_BUDGET);
        assert!(answers.catalog.is_none());
        assert!(answers.inventaire.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_national_catalogue_is_waited_for_when_no_other_source_has_the_book() {
        let sources = slow_german_catalogue();
        let start = tokio::time::Instant::now();
        let answers = gather_answers(&sources, &german_isbn_plan(), GERMAN_ISBN, GERMAN_ISBN).await;
        assert_eq!(start.elapsed(), Duration::from_secs(17));
        assert_eq!(answers.catalog.map(|m| m.title).as_deref(), Some("DNB"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_national_catalogue_is_dropped_when_another_source_finds_the_book_later() {
        let sources = FakeSources {
            delay: Duration::from_secs(4),
            inventaire: Some("Inventaire"),
            ..slow_german_catalogue()
        };
        let start = tokio::time::Instant::now();
        let answers = gather_answers(&sources, &german_isbn_plan(), GERMAN_ISBN, GERMAN_ISBN).await;
        // Inventaire's four seconds, then a cover nobody has asked under the
        // other form of the ISBN: not the catalogue's seventeen.
        assert_eq!(start.elapsed(), Duration::from_secs(8));
        assert!(answers.catalog.is_none());
        assert!(answers.inventaire.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_budget_a_slow_national_catalogue_is_waited_for() {
        let sources = FakeSources {
            inventaire: Some("Inventaire"),
            ..slow_german_catalogue()
        };
        let plan = Plan {
            national_catalog_budget: None,
            openlibrary_budget: None,
            ..german_isbn_plan()
        };
        let answers = gather_answers(&sources, &plan, GERMAN_ISBN, GERMAN_ISBN).await;
        assert_eq!(answers.catalog.map(|m| m.title).as_deref(), Some("DNB"));
    }

    #[test]
    fn a_national_catalogue_turned_off_in_the_profile_is_not_planned() {
        let modules = vec![
            "enable_google_books".to_string(),
            "disable_fallback:dnb".to_string(),
        ];
        let turned_off = national_catalogs_turned_off(&modules);
        assert_eq!(turned_off, vec!["dnb"]);
        assert!(national_catalog_for(GERMAN_ISBN, &turned_off).is_none());
        // The others stay on, and an untouched profile asks the German one.
        assert_eq!(
            national_catalog_for("9789129721591", &turned_off).map(|c| c.key),
            Some("libris")
        );
        assert_eq!(
            national_catalog_for(GERMAN_ISBN, &national_catalogs_turned_off(&[])).map(|c| c.key),
            Some("dnb")
        );
    }

    #[test]
    fn a_national_catalogue_record_carries_every_field_but_a_cover() {
        let meta = metadata_from_catalog_book(crate::modules::integrations::marc21::CatalogBook {
            title: "Das Neinhorn".to_string(),
            author: Some("Marc-Uwe Kling".to_string()),
            publisher: Some("Carlsen".to_string()),
            publication_year: Some(2019),
            page_count: Some(44),
            summary: Some("  ".to_string()),
        });
        assert_eq!(meta.title, "Das Neinhorn");
        assert_eq!(meta.authors[0].name, "Marc-Uwe Kling");
        assert_eq!(meta.publisher.as_deref(), Some("Carlsen"));
        assert_eq!(meta.publication_year.as_deref(), Some("2019"));
        assert_eq!(meta.page_count, Some(44));
        assert_eq!(meta.summary, None);
        assert_eq!(meta.cover_url, None);
    }

    fn answers(
        catalog: Option<&str>,
        inventaire: Option<&str>,
        openlibrary: Option<&str>,
        google: Option<&str>,
    ) -> Answers {
        Answers {
            catalog: catalog.map(record),
            inventaire: inventaire.map(inventaire_titled),
            openlibrary: openlibrary.map(record),
            google: google.map(record),
            covers: Covers::default(),
        }
    }

    fn primary_title(a: Answers) -> Option<String> {
        assemble(a, FRENCH_ISBN, &[]).map(|m| m.title)
    }

    #[test]
    fn the_primary_follows_the_historical_priority_not_the_fastest_answer() {
        let all = || answers(Some("Catalog"), Some("Inv"), Some("OL"), Some("Google"));
        assert_eq!(primary_title(all()).as_deref(), Some("Catalog"));
        assert_eq!(
            primary_title(answers(None, Some("Inv"), Some("OL"), Some("Google"))).as_deref(),
            Some("Inv")
        );
        assert_eq!(
            primary_title(answers(None, None, Some("OL"), Some("Google"))).as_deref(),
            Some("OL")
        );
        assert_eq!(
            primary_title(answers(None, None, None, Some("Google"))).as_deref(),
            Some("Google")
        );
        assert_eq!(primary_title(answers(None, None, None, None)), None);
    }

    fn covers(inv: Option<&str>, ol: Option<&str>, gb: Option<&str>) -> Covers {
        Covers {
            inventaire: inv.map(str::to_string),
            openlibrary: ol.map(str::to_string),
            google: gb.map(str::to_string),
        }
    }

    fn cover_of(a: Answers) -> Option<String> {
        assemble(a, FRENCH_ISBN, &[]).and_then(|m| m.cover_url)
    }

    #[test]
    fn a_catalog_record_takes_inventaire_then_openlibrary_then_google_covers() {
        let with = |c: Covers| Answers {
            covers: c,
            ..answers(Some("Catalog"), None, None, None)
        };
        let all = covers(Some("inv"), Some("ol"), Some("gb"));
        assert_eq!(cover_of(with(all)).as_deref(), Some("inv"));
        let no_inv = covers(None, Some("ol"), Some("gb"));
        assert_eq!(cover_of(with(no_inv)).as_deref(), Some("ol"));
        let only_gb = covers(None, None, Some("gb"));
        assert_eq!(cover_of(with(only_gb)).as_deref(), Some("gb"));

        // The cover a BnF SPARQL record carries comes first.
        let mut own = answers(Some("Catalog"), None, None, None);
        own.catalog.as_mut().unwrap().cover_url = Some("bnf".to_string());
        own.covers = covers(Some("inv"), None, None);
        assert_eq!(cover_of(own).as_deref(), Some("bnf"));
    }

    #[test]
    fn an_openlibrary_primary_does_not_take_the_inventaire_cover() {
        let a = Answers {
            covers: covers(Some("inv"), None, Some("gb")),
            ..answers(None, None, Some("OL"), None)
        };
        assert_eq!(cover_of(a).as_deref(), Some("gb"));
    }

    #[test]
    fn an_inventaire_primary_keeps_its_own_cover_first() {
        let mut a = Answers {
            covers: covers(Some("inv-lookup"), Some("ol"), None),
            ..answers(None, Some("Inv"), None, None)
        };
        a.inventaire.as_mut().unwrap().cover_url = Some("inv-record".to_string());
        assert_eq!(cover_of(a).as_deref(), Some("inv-record"));
    }

    #[test]
    fn the_other_records_fill_the_primary_gaps_in_the_historical_order() {
        let mut a = answers(Some("Catalog"), Some("Inv"), Some("OL"), Some("Google"));
        a.openlibrary.as_mut().unwrap().page_count = Some(100);
        a.google.as_mut().unwrap().page_count = Some(200);
        a.google.as_mut().unwrap().publisher = Some("Google Publisher".to_string());
        let book = assemble(a, FRENCH_ISBN, &[]).unwrap();
        assert_eq!(book.title, "Catalog");
        assert_eq!(book.page_count, Some(100));
        assert_eq!(book.publisher.as_deref(), Some("Google Publisher"));
        // Inventaire comes last and only fills what is still empty.
        assert_eq!(book.publication_year.as_deref(), Some("1942"));
    }

    #[test]
    fn a_gap_filling_summary_in_the_wrong_language_is_dropped() {
        let mut a = answers(Some("Catalog"), None, Some("OL"), None);
        a.openlibrary.as_mut().unwrap().summary = Some(EN_SUMMARY.to_string());
        let book = assemble(a, FRENCH_ISBN, &["fr".to_string()]).unwrap();
        assert_eq!(book.summary, None);
    }
}
