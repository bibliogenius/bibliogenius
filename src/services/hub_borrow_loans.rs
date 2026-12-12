//! Loans recorded for hub borrow requests (ADR-078).
//!
//! Accepting a sealed request records the loan on both devices. The lender
//! lends one of its own copies when it accepts (D3); the requester gets a
//! borrowed copy the first time it reads the acceptance (D4), once per
//! request, which the mark of its own sealed copy guarantees (D5). The hub
//! learns nothing of either: this module makes no network call.
//!
//! Nothing here logs an ISBN, a title or a mark (rule A2).

use chrono::{DateTime, SecondsFormat, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait,
    QueryFilter, QueryOrder, Set, Statement, TransactionTrait,
};

use crate::domain::{BorrowSource, LoanSettingsRepository};
use crate::models::{book, contact, copy, loan, peer};
use crate::services::book_service::stored_isbn_matches;
use crate::services::hub_borrow_seal::{RecordableMark, isbn_match_key};
use crate::services::hub_directory_service::{HubBorrowRequest, HubDirectoryError};
use crate::services::loan_service::{self, ServiceError};

/// Longest display name kept from the hub, in characters.
const MAX_DISPLAY_NAME_CHARS: usize = 100;
/// Loan duration when the loan settings cannot be read, as in the peer flow.
const FALLBACK_LOAN_DAYS: i64 = 21;

/// The two pieces of text the lender's contact may need (ADR-078 D3). They
/// are shown to the user, so the app passes them translated.
#[derive(Debug, Clone)]
pub struct BorrowLoanLabels {
    /// Stands for a requester the hub gave no usable name for.
    pub unnamed_library: String,
    /// Appended to a requester's name that a paired peer already bears.
    pub directory_suffix: String,
}

impl Default for BorrowLoanLabels {
    fn default() -> Self {
        Self {
            unnamed_library: "Library from the directory".to_string(),
            directory_suffix: "(directory)".to_string(),
        }
    }
}

impl BorrowLoanLabels {
    /// The labels the app sent, each falling back on the English default
    /// when missing or blank.
    pub fn from_app(unnamed_library: Option<String>, directory_suffix: Option<String>) -> Self {
        let defaults = Self::default();
        let usable = |value: Option<String>, fallback: String| {
            value
                .as_deref()
                .and_then(clean_display_name)
                .unwrap_or(fallback)
        };
        Self {
            unnamed_library: usable(unnamed_library, defaults.unnamed_library),
            directory_suffix: usable(directory_suffix, defaults.directory_suffix),
        }
    }
}

/// A display name as the hub serves it, made safe to store and show:
/// control characters dropped, trimmed, capped. `None` when nothing is left.
/// The name is display text and decides nothing (ADR-078, "Trust limits").
pub fn clean_display_name(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let capped: String = cleaned
        .trim()
        .chars()
        .take(MAX_DISPLAY_NAME_CHARS)
        .collect();
    let capped = capped.trim_end();
    (!capped.is_empty()).then(|| capped.to_string())
}

/// The local books whose ISBN is the one of a request, compared as the
/// duplicate rule compares ISBNs ([`isbn_match_key`]): a stored ISBN with
/// other hyphens is the same book. An empty ISBN names no book.
async fn books_matching_isbn<C: ConnectionTrait>(
    db: &C,
    isbn: &str,
) -> Result<Vec<book::Model>, DbErr> {
    let key = isbn_match_key(isbn);
    if key.is_empty() {
        return Ok(Vec::new());
    }
    book::Entity::find()
        .filter(stored_isbn_matches([key]))
        .order_by_asc(book::Column::Id)
        .all(db)
        .await
}

// ---------------------------------------------------------------------------
// Lender side (D3)
// ---------------------------------------------------------------------------

/// A copy the lender can lend for a request, with the book it belongs to.
#[derive(Debug, Clone)]
pub struct LendableCopy {
    pub copy: copy::Model,
    pub book: book::Model,
}

/// An available copy among ALL the book rows that carry the request's ISBN:
/// a library may hold the same ISBN on two rows, and the copy on the shelf
/// may be on the second.
pub async fn find_lendable_copy(
    db: &DatabaseConnection,
    isbn: &str,
) -> Result<Option<LendableCopy>, DbErr> {
    let books = books_matching_isbn(db, isbn).await?;
    if books.is_empty() {
        return Ok(None);
    }
    let found = copy::Entity::find()
        .filter(copy::Column::BookId.is_in(books.iter().map(|b| b.id.clone())))
        .filter(copy::Column::Status.eq("available"))
        .order_by_asc(copy::Column::Id)
        .one(db)
        .await?;
    Ok(found.and_then(|copy| {
        let book = books.into_iter().find(|b| b.id == copy.book_id)?;
        Some(LendableCopy { copy, book })
    }))
}

/// The title of the lender's own book a request is about: the one an
/// acceptance would lend, else the first that carries the ISBN. Shown in
/// the acceptance dialog next to the title the requester sealed.
pub async fn local_book_title(db: &DatabaseConnection, isbn: &str) -> Option<String> {
    match find_lendable_copy(db, isbn).await {
        Ok(Some(lendable)) => Some(lendable.book.title),
        Ok(None) => books_matching_isbn(db, isbn)
            .await
            .ok()?
            .into_iter()
            .next()
            .map(|b| b.title),
        Err(_) => None,
    }
}

/// The `Library` contact a hub loan is made to, found or created by the
/// requester's display name.
///
/// When a paired peer bears the same name, the contact takes the suffix:
/// returning a loan looks for a peer named like its contact, and must never
/// find a paired peer for a loan that did not come from it.
async fn requester_contact(
    db: &DatabaseConnection,
    requester_display_name: Option<&str>,
    labels: &BorrowLoanLabels,
) -> Result<contact::Model, HubDirectoryError> {
    let mut name = requester_display_name
        .and_then(clean_display_name)
        .unwrap_or_else(|| labels.unnamed_library.clone());
    let borne_by_a_peer = peer::Entity::find()
        .filter(peer::Column::Name.eq(name.as_str()))
        .one(db)
        .await?
        .is_some();
    if borne_by_a_peer {
        name = format!("{name} {}", labels.directory_suffix);
    }

    if let Some(existing) = contact::Entity::find()
        .filter(contact::Column::Name.eq(name.as_str()))
        .filter(contact::Column::Type.eq("Library"))
        .one(db)
        .await?
    {
        return Ok(existing);
    }
    let library_id = crate::utils::library_helpers::resolve_library_id(db).await?;
    let now = Utc::now().to_rfc3339();
    Ok(contact::ActiveModel {
        r#type: Set("Library".to_string()),
        name: Set(name),
        library_owner_id: Set(library_id),
        is_active: Set(true),
        created_at: Set(now.clone()),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await?)
}

/// The loan the lender recorded for a request, kept so it can be undone.
#[derive(Debug, Clone)]
pub struct LenderLoan {
    pub loan_id: String,
    pub copy_id: String,
}

/// Lend a copy for `request`, before the acceptance is sent to the hub.
///
/// No available copy on any book row of that ISBN refuses the acceptance:
/// [`HubDirectoryError::BorrowNoAvailableCopy`], and nothing is created.
pub async fn record_lender_loan(
    db: &DatabaseConnection,
    request: &HubBorrowRequest,
    labels: &BorrowLoanLabels,
) -> Result<LenderLoan, HubDirectoryError> {
    let lendable = find_lendable_copy(db, &request.isbn)
        .await?
        .ok_or(HubDirectoryError::BorrowNoAvailableCopy)?;
    let contact = requester_contact(db, request.requester_display_name.as_deref(), labels).await?;
    let library_id = crate::utils::library_helpers::resolve_library_id(db).await?;
    let days = crate::infrastructure::SeaOrmLoanSettingsRepository::new(db.clone())
        .get_effective_duration(&lendable.book.id)
        .await
        .map(i64::from)
        .unwrap_or(FALLBACK_LOAN_DAYS);
    let now = Utc::now();

    let created = loan_service::create_loan(
        db,
        loan::LoanDto {
            id: None,
            copy_id: lendable.copy.id.clone(),
            contact_id: contact.id,
            library_id,
            loan_date: now.to_rfc3339(),
            due_date: (now + chrono::Duration::days(days)).to_rfc3339(),
            return_date: None,
            status: None,
            notes: None,
        },
    )
    .await
    .map_err(|e| match e {
        // The copy left the shelf between the lookup and the loan.
        ServiceError::InvalidState(_) | ServiceError::NotFound => {
            HubDirectoryError::BorrowNoAvailableCopy
        }
        ServiceError::Database(message) => HubDirectoryError::Config(message),
    })?;
    Ok(LenderLoan {
        loan_id: created.id,
        copy_id: created.copy_id,
    })
}

/// Take back a loan whose acceptance the hub did not receive: the loan row
/// goes and the copy is available again, so the request, still pending, can
/// be accepted or refused anew. Best effort: a failure here is logged and
/// leaves a loan the lender sees and can mark returned.
///
/// The operation log knows no loan deletion; the undo is logged as the
/// return it amounts to, so a reader of the log ends with the copy free.
pub async fn undo_lender_loan(db: &DatabaseConnection, recorded: &LenderLoan) {
    // One transaction: a loan removed with its copy left out would be a
    // copy nobody can mark as returned.
    let undone = async {
        let txn = db.begin().await?;
        loan::Entity::delete_by_id(recorded.loan_id.clone())
            .exec(&txn)
            .await?;
        if let Some(lent) = copy::Entity::find_by_id(recorded.copy_id.clone())
            .one(&txn)
            .await?
        {
            let mut active: copy::ActiveModel = lent.into();
            active.status = Set("available".to_string());
            active.update(&txn).await?;
        }
        txn.commit().await
    };
    if let Err::<(), DbErr>(e) = undone.await {
        tracing::warn!("Hub borrow: loan of an unsent acceptance not undone: {e}");
        return;
    }
    let _ = crate::sync::log_operation(
        db,
        "loan",
        &recorded.loan_id,
        "UPDATE",
        Some(serde_json::json!({ "status": "returned" })),
    )
    .await;
    let _ = crate::sync::log_operation(
        db,
        "copy",
        &recorded.copy_id,
        "UPDATE",
        Some(serde_json::json!({ "status": "available" })),
    )
    .await;
}

// ---------------------------------------------------------------------------
// Requester side (D4)
// ---------------------------------------------------------------------------

fn mark_timestamp(at: DateTime<Utc>) -> String {
    // One fixed UTC form, so the stored dates compare as text.
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Drop the marks of copies that can no longer be recorded: past its
/// expiry a copy is refused on its date alone (ADR-078 D5), so its mark no
/// longer needs remembering.
pub async fn prune_expired_marks(
    db: &DatabaseConnection,
    now: DateTime<Utc>,
) -> Result<u64, DbErr> {
    let pruned = db
        .execute(Statement::from_sql_and_values(
            db.get_database_backend(),
            "DELETE FROM hub_borrow_recorded_marks WHERE expires_at < ?",
            [mark_timestamp(now).into()],
        ))
        .await?;
    Ok(pruned.rows_affected())
}

/// Record the loan of one accepted request, once.
///
/// The mark goes in first, in the same transaction as the copy: a mark
/// already there means this request was recorded before (a second read, the
/// same blob under a new hub id, a row hidden then listed again, a copy
/// since returned), and nothing is created. Two reads at the same moment
/// therefore create one copy. Returns whether a copy was created.
async fn record_requester_loan(
    db: &DatabaseConnection,
    request: &HubBorrowRequest,
    mark: &RecordableMark,
) -> Result<bool, DbErr> {
    // A request stays listed for weeks after it was recorded: the common
    // case is answered by a read, without opening a write transaction.
    let known = db
        .query_one(Statement::from_sql_and_values(
            db.get_database_backend(),
            "SELECT 1 FROM hub_borrow_recorded_marks WHERE mark = ?",
            [mark.mark.clone().into()],
        ))
        .await?;
    if known.is_some() {
        return Ok(false);
    }

    let txn = db.begin().await?;
    let inserted = txn
        .execute(Statement::from_sql_and_values(
            txn.get_database_backend(),
            "INSERT OR IGNORE INTO hub_borrow_recorded_marks (mark, expires_at) VALUES (?, ?)",
            [
                mark.mark.clone().into(),
                mark_timestamp(mark.expires_at).into(),
            ],
        ))
        .await?
        .rows_affected();
    if inserted == 0 {
        txn.rollback().await?;
        return Ok(false);
    }

    let now = Utc::now().to_rfc3339();
    let book_id = match books_matching_isbn(&txn, &request.isbn)
        .await?
        .into_iter()
        .next()
    {
        Some(known) => known.id,
        None => {
            let isbn = request.isbn.trim();
            // A book needs a title; a request sealed without one shows its ISBN.
            let title = match request.book_title.trim() {
                "" => isbn,
                title => title,
            };
            book::ActiveModel {
                title: Set(title.to_string()),
                isbn: Set((!isbn.is_empty()).then(|| isbn.to_string())),
                owned: Set(false),
                created_at: Set(now.clone()),
                updated_at: Set(now.clone()),
                ..Default::default()
            }
            .insert(&txn)
            .await?
            .id
        }
    };
    let library_id = crate::utils::library_helpers::resolve_library_id(&txn).await?;
    copy::ActiveModel {
        book_id: Set(book_id),
        library_id: Set(library_id),
        status: Set("borrowed".to_string()),
        is_temporary: Set(true),
        lender_display_name: Set(request
            .lender_display_name
            .as_deref()
            .and_then(clean_display_name)),
        // No paired peer stands behind this loan: the lender is named by
        // its directory node id, which is its library uuid.
        lender_peer_id: Set(None),
        lender_library_uuid: Set(Some(request.lender_node_id.clone())),
        lender_request_id: Set(None),
        // The lender's due date does not travel through the hub.
        borrow_due_date: Set(None),
        borrow_source: Set(Some(BorrowSource::Directory.as_str().to_string())),
        acquisition_date: Set(Some(now.clone())),
        created_at: Set(now.clone()),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&txn)
    .await?;
    txn.commit().await?;
    Ok(true)
}

/// Go through the outgoing requests the app just read and record the loan
/// of each accepted one that may be recorded: sealed, readable, carrying a
/// mark this device made (ADR-078 D4, D5). Every other accepted row is
/// flagged `loan_not_recorded`, which the app tells the user (D2).
///
/// This is the single place a hub acceptance becomes a borrowed copy; it is
/// called for the list the app asks for, never for the core's own reads.
pub async fn record_accepted_loans(db: &DatabaseConnection, rows: &mut [HubBorrowRequest]) {
    if let Err(e) = prune_expired_marks(db, Utc::now()).await {
        tracing::warn!("Hub borrow: recorded marks not pruned: {e}");
    }
    for row in rows.iter_mut().filter(|r| r.status == "accepted") {
        let mark = row
            .loan_mark
            .take()
            .filter(|_| row.sealed && !row.unreadable);
        let Some(mark) = mark else {
            row.loan_not_recorded = true;
            continue;
        };
        match record_requester_loan(db, row, &mark).await {
            Ok(true) => {
                row.loan_just_recorded = true;
                tracing::info!("Hub borrow: request {} recorded as a borrowed copy", row.id);
                crate::services::notification_service::emit(
                    db,
                    crate::domain::CreateNotification {
                        event_type: crate::domain::NotificationEventType::BorrowAccepted,
                        title: row.book_title.clone(),
                        body: row
                            .lender_display_name
                            .as_deref()
                            .and_then(clean_display_name),
                        ref_type: Some("loan".to_string()),
                        ref_id: Some(format!("hub-{}", row.id)),
                    },
                )
                .await;
            }
            Ok(false) => {}
            // Rolled back with its mark: the next read tries again.
            Err(e) => tracing::warn!("Hub borrow: request {} not recorded: {e}", row.id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::account_keys::pad_bucket;
    use crate::crypto::sealed_blob::seal_with_context;
    use crate::db;
    use crate::services::hub_borrow_seal::{
        BorrowRole, borrow_context, open_borrow_row, seal_borrow_request,
    };
    use sea_orm::PaginatorTrait;
    use x25519_dalek::{PublicKey, StaticSecret};

    const ME: &str = "node-requester";
    const LENDER: &str = "node-lender";
    const ISBN: &str = "9782070360024";
    const TITLE: &str = "A requested book";

    fn secret() -> StaticSecret {
        StaticSecret::random_from_rng(rand::rngs::OsRng)
    }

    async fn setup() -> DatabaseConnection {
        db::init_db("sqlite::memory:").await.expect("init db")
    }

    /// An outgoing row as the hub serves it, then opened by the requester.
    fn outgoing_row(
        id: i64,
        status: &str,
        sealed_payload: Option<String>,
        clear: Option<(&str, &str)>,
        me: &StaticSecret,
    ) -> HubBorrowRequest {
        let (isbn, title) = clear.unwrap_or(("", ""));
        let served: HubBorrowRequest = serde_json::from_value(serde_json::json!({
            "id": id,
            "requester_node_id": ME,
            "lender_node_id": LENDER,
            "isbn": isbn,
            "book_title": title,
            "status": status,
            "created_at": "2026-12-01T10:00:00+00:00",
            "resolved_at": null,
            "lender_display_name": "Lending\u{7} Library",
            "sealed_payload": sealed_payload,
        }))
        .unwrap();
        open_borrow_row(served, BorrowRole::Requester, Some(me))
    }

    /// The requester's copy of a request for `isbn`, sealed by `me`.
    fn my_copy(me: &StaticSecret, isbn: &str) -> String {
        let lender_public = PublicKey::from(&secret()).to_bytes();
        seal_borrow_request(ME, LENDER, &lender_public, me, isbn, TITLE)
            .unwrap()
            .for_requester
    }

    async fn borrowed_copies(db: &DatabaseConnection) -> Vec<copy::Model> {
        copy::Entity::find()
            .filter(copy::Column::Status.eq("borrowed"))
            .all(db)
            .await
            .unwrap()
    }

    async fn recorded_marks(db: &DatabaseConnection) -> i64 {
        db.query_one(Statement::from_string(
            db.get_database_backend(),
            "SELECT COUNT(*) AS n FROM hub_borrow_recorded_marks".to_owned(),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<i64>("", "n")
        .unwrap()
    }

    #[tokio::test]
    async fn an_accepted_marked_request_becomes_one_directory_copy() {
        let db = setup().await;
        let me = secret();
        let mut rows = vec![outgoing_row(
            1,
            "accepted",
            Some(my_copy(&me, ISBN)),
            None,
            &me,
        )];

        record_accepted_loans(&db, &mut rows).await;

        assert!(rows[0].loan_just_recorded && !rows[0].loan_not_recorded);
        let copies = borrowed_copies(&db).await;
        assert_eq!(copies.len(), 1);
        let copy = &copies[0];
        assert_eq!(copy.borrow_source.as_deref(), Some("directory"));
        assert_eq!(copy.lender_library_uuid.as_deref(), Some(LENDER));
        assert_eq!(copy.lender_peer_id, None);
        assert_eq!(copy.borrow_due_date, None);
        assert_eq!(copy.lender_request_id, None);
        // The name comes from the hub: cleaned before it is stored.
        assert_eq!(copy.lender_display_name.as_deref(), Some("Lending Library"));
        let book = book::Entity::find_by_id(copy.book_id.clone())
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (book.title.as_str(), book.isbn.as_deref(), book.owned),
            (TITLE, Some(ISBN), false)
        );

        let notified = crate::models::notification::Entity::find()
            .all(&db)
            .await
            .unwrap();
        assert_eq!(notified.len(), 1);
        assert_eq!(notified[0].event_type, "borrow_accepted");
    }

    #[tokio::test]
    async fn a_request_is_recorded_once_whatever_the_hub_serves_again() {
        let db = setup().await;
        let me = secret();
        let blob = my_copy(&me, ISBN);
        let read = |id: i64| vec![outgoing_row(id, "accepted", Some(blob.clone()), None, &me)];

        let mut first = read(1);
        record_accepted_loans(&db, &mut first).await;
        assert_eq!(borrowed_copies(&db).await.len(), 1);

        // A second read of the same row.
        let mut second = read(1);
        record_accepted_loans(&db, &mut second).await;
        assert!(!second[0].loan_just_recorded && !second[0].loan_not_recorded);
        // The same blob under a new id, as after a row hidden then listed
        // again or copied by the hub.
        let mut replayed = read(77);
        record_accepted_loans(&db, &mut replayed).await;
        assert_eq!(borrowed_copies(&db).await.len(), 1);

        // The book came back: its copy is gone, and stays gone.
        copy::Entity::delete_many().exec(&db).await.unwrap();
        let mut after_return = read(1);
        record_accepted_loans(&db, &mut after_return).await;
        assert!(borrowed_copies(&db).await.is_empty());
        assert_eq!(book::Entity::find().count(&db).await.unwrap(), 1);
        assert_eq!(
            crate::models::notification::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn two_reads_at_the_same_moment_create_one_copy() {
        let db = setup().await;
        let me = secret();
        let blob = my_copy(&me, ISBN);
        let mut one = vec![outgoing_row(1, "accepted", Some(blob.clone()), None, &me)];
        let mut other = vec![outgoing_row(1, "accepted", Some(blob), None, &me)];

        tokio::join!(
            record_accepted_loans(&db, &mut one),
            record_accepted_loans(&db, &mut other)
        );

        assert_eq!(borrowed_copies(&db).await.len(), 1);
        assert_eq!(recorded_marks(&db).await, 1);
        assert!(one[0].loan_just_recorded != other[0].loan_just_recorded);
    }

    #[tokio::test]
    async fn a_stored_isbn_with_other_hyphens_is_the_same_book() {
        let db = setup().await;
        let me = secret();
        // Typically the wishlist entry of the very book requested.
        let wished = book::ActiveModel {
            title: Set("Already here".to_string()),
            isbn: Set(Some("978-2-07-036002-4".to_string())),
            owned: Set(false),
            created_at: Set(Utc::now().to_rfc3339()),
            updated_at: Set(Utc::now().to_rfc3339()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        let mut rows = vec![outgoing_row(
            1,
            "accepted",
            Some(my_copy(&me, ISBN)),
            None,
            &me,
        )];

        record_accepted_loans(&db, &mut rows).await;

        assert_eq!(book::Entity::find().count(&db).await.unwrap(), 1);
        assert_eq!(borrowed_copies(&db).await[0].book_id, wished.id);
    }

    #[tokio::test]
    async fn only_an_accepted_sealed_marked_request_is_recorded() {
        let db = setup().await;
        let me = secret();
        let my_public = PublicKey::from(&me).to_bytes();
        // Sealed for this device's key by someone who is not this device:
        // it opens, shows its title, and carries no mark of ours.
        let unmarked = seal_with_context(
            &my_public,
            &pad_bucket(br#"{"v":1,"isbn":"9782070360024","title":"Planted"}"#),
            borrow_context(BorrowRole::Requester, ME, LENDER).as_bytes(),
        )
        .unwrap();
        let for_another_key = my_copy(&secret(), ISBN);

        let mut rows = vec![
            outgoing_row(1, "accepted", None, Some((ISBN, TITLE)), &me),
            outgoing_row(2, "accepted", Some(for_another_key), None, &me),
            outgoing_row(3, "accepted", Some(unmarked), None, &me),
            outgoing_row(4, "pending", Some(my_copy(&me, ISBN)), None, &me),
            outgoing_row(5, "rejected", Some(my_copy(&me, ISBN)), None, &me),
        ];
        assert_eq!(
            rows[2].book_title, "Planted",
            "an unmarked copy still shows"
        );

        record_accepted_loans(&db, &mut rows).await;

        assert!(borrowed_copies(&db).await.is_empty());
        assert_eq!(book::Entity::find().count(&db).await.unwrap(), 0);
        assert_eq!(recorded_marks(&db).await, 0);
        let told: Vec<bool> = rows.iter().map(|r| r.loan_not_recorded).collect();
        // The clear, the unreadable and the unmarked acceptance are told;
        // a request that is not accepted has no loan to speak of.
        assert_eq!(told, vec![true, true, true, false, false]);
    }

    #[tokio::test]
    async fn forgetting_the_hub_registration_keeps_the_recorded_marks() {
        use crate::services::hub_catalog_key_store::CatalogKeyStore;
        use crate::services::hub_directory_service::HubDirectoryService;

        let db = setup().await;
        let me = secret();
        let blob = my_copy(&me, ISBN);
        let mut rows = vec![outgoing_row(1, "accepted", Some(blob.clone()), None, &me)];
        record_accepted_loans(&db, &mut rows).await;
        copy::Entity::delete_many().exec(&db).await.unwrap();

        HubDirectoryService::purge_local_config(&db, &CatalogKeyStore::default())
            .await
            .unwrap();

        let mut again = vec![outgoing_row(1, "accepted", Some(blob), None, &me)];
        record_accepted_loans(&db, &mut again).await;
        assert!(borrowed_copies(&db).await.is_empty());
    }

    #[tokio::test]
    async fn marks_are_pruned_once_their_copy_can_no_longer_be_recorded() {
        let db = setup().await;
        let me = secret();
        let mut rows = vec![outgoing_row(
            1,
            "accepted",
            Some(my_copy(&me, ISBN)),
            None,
            &me,
        )];
        record_accepted_loans(&db, &mut rows).await;
        assert_eq!(recorded_marks(&db).await, 1);

        let soon = Utc::now() + chrono::Duration::days(29);
        assert_eq!(prune_expired_marks(&db, soon).await.unwrap(), 0);
        let later = Utc::now() + chrono::Duration::days(31);
        assert_eq!(prune_expired_marks(&db, later).await.unwrap(), 1);
        assert_eq!(recorded_marks(&db).await, 0);
    }

    #[test]
    fn a_display_name_is_cleaned_and_capped() {
        assert_eq!(
            clean_display_name("  Ann\u{0}e\n "),
            Some("Anne".to_string())
        );
        assert_eq!(clean_display_name(" \t\u{1} "), None);
        let long = clean_display_name(&"é".repeat(300)).unwrap();
        assert_eq!(long.chars().count(), MAX_DISPLAY_NAME_CHARS);
    }
}
