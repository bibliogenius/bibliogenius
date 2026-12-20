//! Device-local bookkeeping of which custom covers have already been pushed to
//! (or received from) the account-sync mesh, so the periodic auto-sync does not
//! re-encode and re-upload every cover on every cycle (ADR-046).
//!
//! `cover_sync_state` is a sibling regular (non-CRR) table keyed by the book
//! `uuid`, holding the file modification time (`file_mtime`, epoch seconds) that
//! was last synced for that cover. It must stay LOCAL: it records what *this*
//! device has transported, which differs per device, so replicating it would be
//! meaningless. Like [`super::book_local`], it lives out of the `books` CRR.
//!
//! Why mtime and not a content hash: the cover file is the freshness clock
//! already (the producer side reads it as the lane HLC), and re-hashing every
//! cover each cycle would defeat the CPU saving this table exists to provide. A
//! restore that resets file mtimes causes at most a one-time, idempotent re-push.
//!
//! Two writers share this table:
//! - the producer marks a cover synced after its bytes push successfully, so the
//!   next scan skips it while its mtime is unchanged;
//! - the receiver records a cover it just wrote from another device, so this
//!   device never bounces that same cover back (the A→B→A echo).
//!
//! `received` tells them apart (ADR-075): 1 for the receiver's rows, 0 for the
//! producer's, NULL for a row older than the column. The dedup above does not
//! need it; serving on the local network does, because a device must not serve
//! back what it was sent.

use std::collections::HashMap;

use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, Statement, TransactionTrait};

/// Every book uuid that has a recorded last-synced cover mtime, as
/// `book_uuid -> file_mtime` (epoch seconds). The producer loads this once per
/// cycle and skips any cover whose current file mtime equals the stored value.
///
/// The table only ever holds rows for books with a synced custom cover, so this
/// scans a tiny table with no parameters rather than binding a page of ids.
pub async fn synced_mtimes(db: &DatabaseConnection) -> Result<HashMap<String, i64>, DbErr> {
    let rows = db
        .query_all(Statement::from_string(
            db.get_database_backend(),
            "SELECT book_uuid, file_mtime FROM cover_sync_state".to_owned(),
        ))
        .await?;
    let mut out = HashMap::with_capacity(rows.len());
    for r in &rows {
        let uuid: String = r.try_get("", "book_uuid")?;
        let mtime: i64 = r.try_get("", "file_mtime")?;
        out.insert(uuid, mtime);
    }
    Ok(out)
}

/// Record that the cover for `book_uuid` is synced at `file_mtime` (epoch
/// seconds). Upsert: a later edit (new mtime) overwrites the stored value, so the
/// cover is re-pushed exactly once per real change.
pub async fn mark_synced(
    db: &DatabaseConnection,
    book_uuid: &str,
    file_mtime: i64,
) -> Result<(), DbErr> {
    db.execute(Statement::from_sql_and_values(
        db.get_database_backend(),
        "INSERT INTO cover_sync_state (book_uuid, file_mtime, received) VALUES (?, ?, 0) \
         ON CONFLICT(book_uuid) DO UPDATE SET \
         file_mtime = excluded.file_mtime, received = 0",
        [book_uuid.into(), file_mtime.into()],
    ))
    .await?;
    Ok(())
}

/// Record a cover this device just WROTE from another device's lane, at the
/// file's own mtime (the reception time, not the sender's). Same dedup effect as
/// [`mark_synced`], plus the origin: the cover is not this device's to serve at
/// that mtime (see [`received_mtimes`]). Cleared again by [`mark_synced`] when
/// the user replaces the photo here.
pub async fn mark_received(
    db: &DatabaseConnection,
    book_uuid: &str,
    file_mtime: i64,
) -> Result<(), DbErr> {
    db.execute(Statement::from_sql_and_values(
        db.get_database_backend(),
        "INSERT INTO cover_sync_state (book_uuid, file_mtime, received) VALUES (?, ?, 1) \
         ON CONFLICT(book_uuid) DO UPDATE SET \
         file_mtime = excluded.file_mtime, received = 1",
        [book_uuid.into(), file_mtime.into()],
    ))
    .await?;
    Ok(())
}

/// A row of the table as it stands: `(file_mtime, received)`, `None` when the book has none.
/// With [`restore_row`], it lets a writer undo its own record when the file it described
/// could not be put in place.
pub async fn row_of(
    db: &DatabaseConnection,
    book_uuid: &str,
) -> Result<Option<(i64, Option<i64>)>, DbErr> {
    let row = db
        .query_one(Statement::from_sql_and_values(
            db.get_database_backend(),
            "SELECT file_mtime, received FROM cover_sync_state WHERE book_uuid = ?",
            [book_uuid.into()],
        ))
        .await?;
    row.map(|r| Ok((r.try_get("", "file_mtime")?, r.try_get("", "received")?)))
        .transpose()
}

/// Put a row back as [`row_of`] read it; `None` removes it.
pub async fn restore_row(
    db: &DatabaseConnection,
    book_uuid: &str,
    row: Option<(i64, Option<i64>)>,
) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    let statement = match row {
        None => Statement::from_sql_and_values(
            backend,
            "DELETE FROM cover_sync_state WHERE book_uuid = ?",
            [book_uuid.into()],
        ),
        Some((file_mtime, received)) => Statement::from_sql_and_values(
            backend,
            "INSERT INTO cover_sync_state (book_uuid, file_mtime, received) VALUES (?, ?, ?) \
             ON CONFLICT(book_uuid) DO UPDATE SET \
             file_mtime = excluded.file_mtime, received = excluded.received",
            [book_uuid.into(), file_mtime.into(), received.into()],
        ),
    };
    db.execute(statement).await?;
    Ok(())
}

/// The covers this device holds BECAUSE another device sent them, as
/// `book_uuid -> file_mtime`. A cover is this device's to serve unless it is here
/// and the file still has this mtime: a file touched since (the user replaced the
/// photo) is its own again. A row of unknown origin (NULL, written before the
/// column existed) is not here either; it is resolved by
/// [`crate::services::cover_sync::resolve_cover_origins`] before anything is served.
pub async fn received_mtimes(db: &DatabaseConnection) -> Result<HashMap<String, i64>, DbErr> {
    let rows = db
        .query_all(Statement::from_string(
            db.get_database_backend(),
            "SELECT book_uuid, file_mtime FROM cover_sync_state WHERE received = 1".to_owned(),
        ))
        .await?;
    let mut out = HashMap::with_capacity(rows.len());
    for r in &rows {
        out.insert(r.try_get("", "book_uuid")?, r.try_get("", "file_mtime")?);
    }
    Ok(out)
}

/// The mtime at which this device received the cover of `book_uuid`, `None` when it
/// did not (its own, or of unknown origin). One row, for a caller that asks about one
/// book: [`received_mtimes`] reads them all.
pub async fn received_mtime(
    db: &DatabaseConnection,
    book_uuid: &str,
) -> Result<Option<i64>, DbErr> {
    let row = db
        .query_one(Statement::from_sql_and_values(
            db.get_database_backend(),
            "SELECT file_mtime FROM cover_sync_state WHERE book_uuid = ? AND received = 1",
            [book_uuid.into()],
        ))
        .await?;
    row.map(|r| r.try_get("", "file_mtime")).transpose()
}

/// Whether this device serves the cover of `book_uuid` whose file has `file_mtime`
/// on the local network: unless it holds it as received at that very mtime. A file
/// touched since was replaced here, and a book with no row was never synced: both
/// are this device's own.
pub fn serves(received: &HashMap<String, i64>, book_uuid: &str, file_mtime: i64) -> bool {
    received.get(book_uuid) != Some(&file_mtime)
}

/// The books whose cover has no recorded origin yet: rows written before the
/// `received` column existed.
pub async fn unresolved_origins(db: &DatabaseConnection) -> Result<Vec<String>, DbErr> {
    let rows = db
        .query_all(Statement::from_string(
            db.get_database_backend(),
            "SELECT book_uuid FROM cover_sync_state WHERE received IS NULL".to_owned(),
        ))
        .await?;
    rows.iter().map(|r| r.try_get("", "book_uuid")).collect()
}

/// Settle the origin of rows that have none, without touching `file_mtime`.
/// Only `received IS NULL` rows are written, so a cover marked since is never
/// overwritten by a stale answer.
pub async fn set_origins(db: &DatabaseConnection, origins: &[(String, bool)]) -> Result<(), DbErr> {
    // One transaction: a library with thousands of covers would otherwise pay a commit
    // per row, and a stop half-way would leave some rows settled and others not.
    let txn = db.begin().await?;
    for (uuid, received) in origins {
        txn.execute(Statement::from_sql_and_values(
            txn.get_database_backend(),
            "UPDATE cover_sync_state SET received = ? \
             WHERE book_uuid = ? AND received IS NULL",
            [i64::from(*received).into(), uuid.as_str().into()],
        ))
        .await?;
    }
    txn.commit().await
}

/// Batched [`mark_synced`] for the producer's after-push recording: a single
/// multi-row upsert instead of one statement per cover. The first sync of a large
/// library marks every cover at once, so this avoids N round-trips on the pinned
/// single-connection pool. Chunked to stay under SQLite's bound-parameter ceiling
/// (2 params/row). A no-op on an empty slice.
pub async fn mark_synced_many(
    db: &DatabaseConnection,
    covers: &[(String, i64)],
) -> Result<(), DbErr> {
    // SQLite's default SQLITE_MAX_VARIABLE_NUMBER is 999; at 2 params/row, 400
    // rows (800 params) stays comfortably under it across builds.
    const ROWS_PER_BATCH: usize = 400;
    let backend = db.get_database_backend();
    for chunk in covers.chunks(ROWS_PER_BATCH) {
        let placeholders = vec!["(?, ?, 0)"; chunk.len()].join(", ");
        let sql = format!(
            "INSERT INTO cover_sync_state (book_uuid, file_mtime, received) VALUES {placeholders} \
             ON CONFLICT(book_uuid) DO UPDATE SET \
             file_mtime = excluded.file_mtime, received = 0"
        );
        let mut values: Vec<sea_orm::Value> = Vec::with_capacity(chunk.len() * 2);
        for (uuid, mtime) in chunk {
            values.push(uuid.as_str().into());
            values.push((*mtime).into());
        }
        db.execute(Statement::from_sql_and_values(backend, sql, values))
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::init_db;

    async fn setup() -> DatabaseConnection {
        init_db("sqlite::memory:").await.expect("init db")
    }

    #[tokio::test]
    async fn mark_then_load_roundtrips() {
        let db = setup().await;
        assert!(synced_mtimes(&db).await.unwrap().is_empty());

        mark_synced(&db, "book-1", 1000).await.unwrap();
        mark_synced(&db, "book-2", 2000).await.unwrap();

        let map = synced_mtimes(&db).await.unwrap();
        assert_eq!(map.get("book-1"), Some(&1000));
        assert_eq!(map.get("book-2"), Some(&2000));
        assert_eq!(map.get("book-3"), None);
    }

    #[tokio::test]
    async fn mark_upserts_on_a_newer_mtime() {
        let db = setup().await;
        mark_synced(&db, "book-1", 1000).await.unwrap();
        mark_synced(&db, "book-1", 1500).await.unwrap();

        let map = synced_mtimes(&db).await.unwrap();
        assert_eq!(map.len(), 1);
        assert_eq!(map.get("book-1"), Some(&1500));
    }

    #[tokio::test]
    async fn mark_many_upserts_in_one_pass() {
        let db = setup().await;
        // Empty slice is a no-op.
        mark_synced_many(&db, &[]).await.unwrap();
        assert!(synced_mtimes(&db).await.unwrap().is_empty());

        // Seed one row, then a batch that inserts two new rows AND updates the seed.
        mark_synced(&db, "book-1", 100).await.unwrap();
        mark_synced_many(
            &db,
            &[
                ("book-1".to_string(), 999), // update
                ("book-2".to_string(), 200), // insert
                ("book-3".to_string(), 300), // insert
            ],
        )
        .await
        .unwrap();

        let map = synced_mtimes(&db).await.unwrap();
        assert_eq!(map.len(), 3);
        assert_eq!(map.get("book-1"), Some(&999));
        assert_eq!(map.get("book-2"), Some(&200));
        assert_eq!(map.get("book-3"), Some(&300));
    }

    #[tokio::test]
    async fn mark_many_handles_more_than_one_chunk() {
        let db = setup().await;
        // 850 rows spans two 400-row chunks (and a partial third), exercising the
        // chunking loop and staying well under the bound-parameter ceiling.
        let covers: Vec<(String, i64)> =
            (0..850).map(|i| (format!("book-{i}"), i as i64)).collect();
        mark_synced_many(&db, &covers).await.unwrap();

        let map = synced_mtimes(&db).await.unwrap();
        assert_eq!(map.len(), 850);
        assert_eq!(map.get("book-0"), Some(&0));
        assert_eq!(map.get("book-849"), Some(&849));
    }

    async fn origin_of(db: &DatabaseConnection, uuid: &str) -> Option<i64> {
        db.query_one(Statement::from_sql_and_values(
            db.get_database_backend(),
            "SELECT received FROM cover_sync_state WHERE book_uuid = ?",
            [uuid.into()],
        ))
        .await
        .unwrap()
        .expect("row")
        .try_get::<Option<i64>>("", "received")
        .unwrap()
    }

    #[tokio::test]
    async fn a_received_cover_is_listed_until_the_user_replaces_it() {
        let db = setup().await;
        mark_received(&db, "book-1", 1000).await.unwrap();
        mark_synced(&db, "book-2", 2000).await.unwrap();

        let received = received_mtimes(&db).await.unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received.get("book-1"), Some(&1000));
        // The dedup reads both kinds of row the same way.
        assert_eq!(synced_mtimes(&db).await.unwrap().len(), 2);

        // The user replaces the photo here and it is pushed: the cover is theirs.
        mark_synced(&db, "book-1", 1500).await.unwrap();
        assert!(received_mtimes(&db).await.unwrap().is_empty());
        assert_eq!(origin_of(&db, "book-1").await, Some(0));

        // And a cover pushed, then received again from a later replacement elsewhere.
        mark_received(&db, "book-1", 1800).await.unwrap();
        assert_eq!(origin_of(&db, "book-1").await, Some(1));
        assert_eq!(synced_mtimes(&db).await.unwrap().get("book-1"), Some(&1800));
    }

    #[tokio::test]
    async fn the_batched_push_marks_covers_as_authored() {
        let db = setup().await;
        mark_received(&db, "book-1", 100).await.unwrap();
        mark_synced_many(&db, &[("book-1".into(), 200), ("book-2".into(), 300)])
            .await
            .unwrap();
        assert_eq!(origin_of(&db, "book-1").await, Some(0));
        assert_eq!(origin_of(&db, "book-2").await, Some(0));
    }

    #[test]
    fn a_device_serves_a_cover_unless_it_holds_it_as_received_at_that_mtime() {
        let received = HashMap::from([("book-1".to_string(), 1000)]);
        assert!(!serves(&received, "book-1", 1000));
        // Touched since: replaced here, so it is this device's own again.
        assert!(serves(&received, "book-1", 1001));
        // Never synced at all.
        assert!(serves(&received, "book-2", 1000));
    }

    #[tokio::test]
    async fn a_row_older_than_the_column_has_no_origin_until_it_is_settled() {
        let db = setup().await;
        // What a database upgraded from before migration 111 holds.
        for (uuid, mtime) in [("old-1", 10), ("old-2", 20)] {
            db.execute(Statement::from_sql_and_values(
                db.get_database_backend(),
                "INSERT INTO cover_sync_state (book_uuid, file_mtime) VALUES (?, ?)",
                [uuid.into(), mtime.into()],
            ))
            .await
            .unwrap();
        }
        mark_received(&db, "new-1", 30).await.unwrap();

        let mut open = unresolved_origins(&db).await.unwrap();
        open.sort();
        assert_eq!(open, vec!["old-1".to_string(), "old-2".to_string()]);
        // Unknown is not "received": nothing is withheld on a guess.
        assert!(!received_mtimes(&db).await.unwrap().contains_key("old-1"));

        set_origins(
            &db,
            &[
                ("old-1".into(), true),
                ("old-2".into(), false),
                // Already known: a stale answer must not overwrite it.
                ("new-1".into(), false),
            ],
        )
        .await
        .unwrap();

        assert!(unresolved_origins(&db).await.unwrap().is_empty());
        assert_eq!(origin_of(&db, "old-1").await, Some(1));
        assert_eq!(origin_of(&db, "old-2").await, Some(0));
        assert_eq!(origin_of(&db, "new-1").await, Some(1));
        // Settling leaves the mtime alone.
        assert_eq!(synced_mtimes(&db).await.unwrap().get("old-1"), Some(&10));
    }
}
