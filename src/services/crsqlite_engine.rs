//! Real cr-sqlite merge engine (account-sync merge over the production DB stack).
//!
//! Implements the [`MergeEngine`](super::account_sync_engine::MergeEngine) seam over an
//! actual cr-sqlite (vlcn.io v0.16.3) database, so the sync pipeline runs against the
//! real CRDT engine, not the in-memory fake.
//!
//! The production engine wraps the **application's own** `DatabaseConnection`: the
//! library DB, opened on a cr-sqlite-loaded connection (static link +
//! `sqlite3_auto_extension`, or the dynamic dev path) with every replicated table
//! promoted to a CRR via [`crsqlite_crr::setup_crrs`](crate::infrastructure::crsqlite_crr).
//! It is multi-table: `crsql_changes` is global across all CRRs, so one engine drives
//! the whole replicated set (the seven entities + three junctions).
//!
//! cr-sqlite contract used (verified against the v0.16.3 source):
//! - `crsql_changes` columns: `table, pk, cid, val, col_version, db_version, site_id, cl, seq`.
//!   `pk` is `crsql_pack_columns(<pk cols>)` — a packed binary; [`decode_single_text_pk`]
//!   recovers the uuid for our single-TEXT-PK entity tables.
//! - locally-authored changes match `site_id IS crsql_site_id()` (so we never echo
//!   changes received from another device back into our own lane).
//! - `crsql_db_version()` is the local merge clock; [`finalize`](Self::finalize) runs
//!   `crsql_finalize()` before the connection is torn down.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Mutex;

use async_trait::async_trait;
use futures::TryStreamExt;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, TypeInfo, ValueRef};

use super::account_sync_engine::{
    ApplyOutcome, ChangeCursor, ChangePage, EntityRef, InboundChange, MergeEngine,
    MergeEngineError, OutboundChange,
};

/// A SQLite value as carried in a `crsql_changes.val` cell (ANY-typed).
#[derive(Serialize, Deserialize)]
enum SqlVal {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

/// One `crsql_changes` row — the unit cr-sqlite exchanges and merges.
#[derive(Serialize, Deserialize)]
struct ChangeRow {
    table: String,
    pk: Vec<u8>,
    cid: String,
    val: SqlVal,
    col_version: i64,
    db_version: i64,
    site_id: Option<Vec<u8>>,
    cl: i64,
    seq: i64,
}

/// cr-sqlite-backed [`MergeEngine`] running over a SeaORM [`DatabaseConnection`] whose
/// underlying sqlx pool has the cr-sqlite extension loaded and the replicated tables
/// promoted to CRRs.
pub struct CrSqliteMergeEngine {
    db: DatabaseConnection,
    /// Per-table completeness spec, read from `pragma_table_info` on first use:
    /// the single TEXT primary key column, and the `NOT NULL` non-PK columns a
    /// changeset must carry to materialize a row that is not silently defaulted.
    /// `None` for the junction tables, whose primary key covers every column.
    row_specs: Mutex<HashMap<String, Option<RowSpec>>>,
    /// The tables this build replicates: `CRR_TABLES`, plus whatever a test adds to
    /// stand in for an upgrade (see [`MergeEngine::knows`]).
    replicated: Vec<&'static str>,
}

/// What a complete changeset must carry for one table (see [`CrSqliteMergeEngine`]).
#[derive(Clone)]
struct RowSpec {
    pk_column: String,
    not_null_columns: Vec<String>,
}

/// cr-sqlite's `crsql_changes.cid` for the row-level delete sentinel: a tombstone
/// carries this single pseudo-column instead of the row's data columns.
const DELETE_SENTINEL_CID: &str = "-1";

fn err<E: std::fmt::Display>(e: E) -> MergeEngineError {
    MergeEngineError(e.to_string())
}

impl CrSqliteMergeEngine {
    /// Wrap the application's cr-sqlite-loaded database. The caller must have
    /// registered the extension and run
    /// [`crsqlite_crr::setup_crrs`](crate::infrastructure::crsqlite_crr::setup_crrs)
    /// so the replicated tables are CRRs before any sync runs.
    ///
    /// The wrapped pool MUST be single-connection: cr-sqlite keeps per-connection
    /// state (site id, db version) and an in-memory database is per-connection, so
    /// every operation must land on the same physical connection. The caller owns
    /// pool construction (e.g. `max_connections(1)`); the engine does not enforce it.
    pub fn new(db: DatabaseConnection) -> Self {
        Self {
            db,
            row_specs: Mutex::new(HashMap::new()),
            replicated: crate::infrastructure::crsqlite_crr::CRR_TABLES.to_vec(),
        }
    }

    /// Test helper: replicate one more table, as a later build would.
    #[cfg(test)]
    pub fn replicating(mut self, table: &'static str) -> Self {
        self.replicated.push(table);
        self
    }

    /// The completeness spec of `table`, read once and cached. Returns `None` for a
    /// table whose primary key covers every column (the junctions: nothing can be
    /// defaulted there) or for any name outside the replicated set.
    async fn row_spec(&self, table: &str) -> Result<Option<RowSpec>, MergeEngineError> {
        if let Some(cached) = self.row_specs.lock().unwrap().get(table) {
            return Ok(cached.clone());
        }
        // `table` is interpolated below, so it must come from the fixed replicated
        // set and never straight off the wire.
        if !crate::infrastructure::crsqlite_crr::CRR_TABLES.contains(&table) {
            return Ok(None);
        }
        let pool = self.db.get_sqlite_connection_pool();
        let rows = sqlx::query(&format!(
            "SELECT name, \"notnull\", pk FROM pragma_table_info('{table}')"
        ))
        .fetch_all(pool)
        .await
        .map_err(err)?;

        let mut pk_columns: Vec<String> = Vec::new();
        let mut not_null_columns: Vec<String> = Vec::new();
        for row in &rows {
            let name: String = row.try_get("name").map_err(err)?;
            let is_pk: i64 = row.try_get("pk").map_err(err)?;
            let not_null: i64 = row.try_get("notnull").map_err(err)?;
            if is_pk > 0 {
                pk_columns.push(name);
            } else if not_null == 1 {
                not_null_columns.push(name);
            }
        }
        let spec = match (pk_columns.len(), not_null_columns.is_empty()) {
            (1, false) => Some(RowSpec {
                pk_column: pk_columns.remove(0),
                not_null_columns,
            }),
            _ => None,
        };
        self.row_specs
            .lock()
            .unwrap()
            .insert(table.to_owned(), spec.clone());
        Ok(spec)
    }

    /// Run a statement with no result rows through the SeaORM connection.
    async fn exec(&self, sql: &str) -> Result<(), MergeEngineError> {
        self.db
            .execute(Statement::from_string(
                self.db.get_database_backend(),
                sql.to_owned(),
            ))
            .await
            .map_err(err)?;
        Ok(())
    }

    /// The FULL column set of `changed` entities, grouped per entity (ADR-056). The
    /// lane store keeps one blob per (entity, device) and overwrites it on every
    /// push, so a blob that carried only the columns above the watermark would
    /// overwrite the only complete copy of the row and leave a late-bootstrapping
    /// device with a changeset it cannot apply on an empty database. This read is
    /// deliberately unfiltered on both `db_version` and `site_id`: the blob must
    /// carry the whole row, including columns last written long before the
    /// watermark and columns authored by another device.
    ///
    /// It IS narrowed to the tables that actually changed. `crsql_changes` spans
    /// every CRR, so without this an edit to one book would read the clock rows of
    /// the whole library on every cycle, which the constrained-device budget does
    /// not allow. Correctness does not depend on the predicate being pushed down
    /// into the virtual table: unfiltered rows are dropped by the `changed` lookup
    /// below either way.
    async fn full_rows_of(
        &self,
        changed: &HashSet<(String, Vec<u8>)>,
    ) -> Result<BTreeMap<(String, Vec<u8>), Vec<ChangeRow>>, MergeEngineError> {
        let pool = self.db.get_sqlite_connection_pool();
        let tables: BTreeSet<&str> = changed.iter().map(|(t, _)| t.as_str()).collect();
        let placeholders = vec!["?"; tables.len()].join(", ");
        let sql = format!(
            "SELECT \"table\" AS tbl, pk, cid, val, col_version, db_version, site_id, cl, seq \
             FROM crsql_changes WHERE \"table\" IN ({placeholders})"
        );
        let mut query = sqlx::query(&sql);
        for table in &tables {
            query = query.bind(*table);
        }

        // Group rows per entity — keyed by (table, packed pk), since cr-sqlite's
        // `crsql_changes` spans every CRR and the same packed pk can recur across
        // tables. Deterministic order via the BTreeMap.
        //
        // Read as a stream and filtered as it goes: a page asks for a few hundred
        // entities of a table that may hold the clock rows of a whole library, and
        // `fetch_all` would hold every one of them in memory for each page.
        let mut grouped: BTreeMap<(String, Vec<u8>), Vec<ChangeRow>> = Default::default();
        let mut rows = query.fetch(pool);
        while let Some(row) = rows.try_next().await.map_err(err)? {
            let pk: Vec<u8> = row.try_get("pk").map_err(err)?;
            let table: String = row.try_get("tbl").map_err(err)?;
            if !changed.contains(&(table.clone(), pk.clone())) {
                continue;
            }
            let change = ChangeRow {
                table: table.clone(),
                pk: pk.clone(),
                cid: row.try_get("cid").map_err(err)?,
                val: decode_any(&row, "val")?,
                col_version: row.try_get("col_version").map_err(err)?,
                db_version: row.try_get("db_version").map_err(err)?,
                site_id: row.try_get("site_id").map_err(err)?,
                cl: row.try_get("cl").map_err(err)?,
                seq: row.try_get("seq").map_err(err)?,
            };
            grouped.entry((table, pk)).or_default().push(change);
        }
        Ok(grouped)
    }

    /// The full rows of `wanted`, as `crsql_changes` would return them, read through
    /// the per-table clock instead.
    ///
    /// `crsql_changes` filters on `db_version` and `site_id` only, so asking it for a
    /// few hundred entities reads every row of the tables they belong to (measured:
    /// 0.5 s per page on 5,000 books, a `pk = ?` filter costing the same per entity).
    /// The clock tables (`<t>__crsql_clock`, `<t>__crsql_pks`) are real tables: the
    /// entities are found through the unique index of the keys and their clock rows
    /// through the primary key. The columns are the ones `crsql_changes` builds
    /// (cr-sqlite v0.16.3): the value is read from the base table, `cl` is the
    /// `col_version` of the entity's `-1` row, and `site_id` is the blob of
    /// `crsql_site_id` for the row's ordinal (0 is this device). A test compares both
    /// reads on every kind of row.
    async fn full_rows_by_clock(
        &self,
        wanted: &HashSet<(String, Vec<u8>)>,
    ) -> Result<BTreeMap<(String, Vec<u8>), Vec<ChangeRow>>, MergeEngineError> {
        // Bound parameters per statement: far below SQLite's limit of 32,766.
        const KEYS_PER_STATEMENT: usize = 400;
        let pool = self.db.get_sqlite_connection_pool();
        let mut by_table: BTreeMap<&str, Vec<&Vec<u8>>> = BTreeMap::new();
        for (table, pk) in wanted {
            by_table.entry(table.as_str()).or_default().push(pk);
        }
        let mut grouped: BTreeMap<(String, Vec<u8>), Vec<ChangeRow>> = Default::default();
        for (table, pks) in by_table {
            let columns = sqlx::query("SELECT name, pk FROM pragma_table_info(?) ORDER BY pk, cid")
                .bind(table)
                .fetch_all(pool)
                .await
                .map_err(err)?;
            let mut key_columns: Vec<(i64, String)> = Vec::new();
            let mut data_columns: Vec<String> = Vec::new();
            for column in &columns {
                let name: String = column.try_get("name").map_err(err)?;
                let position: i64 = column.try_get("pk").map_err(err)?;
                if position > 0 {
                    key_columns.push((position, name));
                } else {
                    data_columns.push(name);
                }
            }
            if key_columns.is_empty() {
                return Err(err(format!("{table} has no primary key")));
            }
            key_columns.sort();
            let quoted = |n: &str| format!("\"{}\"", n.replace('"', "\"\""));
            let key_list = |prefix: &str| {
                key_columns
                    .iter()
                    .map(|(_, n)| format!("{prefix}{}", quoted(n)))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let joined_on = key_columns
                .iter()
                .map(|(_, n)| format!("b.{0} = p.{0}", quoted(n)))
                .collect::<Vec<_>>()
                .join(" AND ");
            let value = if data_columns.is_empty() {
                "NULL".to_owned()
            } else {
                let arms = data_columns
                    .iter()
                    .map(|n| format!("WHEN '{}' THEN b.{}", n.replace('\'', "''"), quoted(n)))
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("CASE c.col_name {arms} END")
            };
            let clock = quoted(&format!("{table}__crsql_clock"));
            let keys = quoted(&format!("{table}__crsql_pks"));
            let base = quoted(table);
            for chunk in pks.chunks(KEYS_PER_STATEMENT) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "SELECT crsql_pack_columns({packed}) AS pk, c.col_name AS cid, {value} AS val, \
                            c.col_version AS col_version, c.db_version AS db_version, \
                            s.site_id AS site_id, COALESCE(l.col_version, 1) AS cl, c.seq AS seq \
                     FROM {keys} p \
                     JOIN {clock} c ON c.key = p.__crsql_key \
                     LEFT JOIN {base} b ON {joined_on} \
                     LEFT JOIN crsql_site_id s ON s.ordinal = c.site_id \
                     LEFT JOIN {clock} l ON l.key = c.key AND l.col_name = '-1' \
                     WHERE crsql_pack_columns({packed}) IN ({placeholders}) \
                     ORDER BY c.db_version, c.seq",
                    packed = key_list("p."),
                );
                let mut query = sqlx::query(&sql);
                for pk in chunk {
                    query = query.bind(pk.as_slice());
                }
                let mut rows = query.fetch(pool);
                while let Some(row) = rows.try_next().await.map_err(err)? {
                    let pk: Vec<u8> = row.try_get("pk").map_err(err)?;
                    let change = ChangeRow {
                        table: table.to_owned(),
                        pk: pk.clone(),
                        cid: row.try_get("cid").map_err(err)?,
                        val: decode_any(&row, "val")?,
                        col_version: row.try_get("col_version").map_err(err)?,
                        db_version: row.try_get("db_version").map_err(err)?,
                        site_id: row.try_get("site_id").map_err(err)?,
                        cl: row.try_get("cl").map_err(err)?,
                        seq: row.try_get("seq").map_err(err)?,
                    };
                    grouped
                        .entry((table.to_owned(), pk))
                        .or_default()
                        .push(change);
                }
            }
        }
        Ok(grouped)
    }

    /// Run `crsql_finalize()` before the connection is closed (cr-sqlite contract).
    ///
    /// `Drop` cannot do this here because teardown is async (sqlx). Callers hold the
    /// engine and must call this before dropping it; the app wires it into DB shutdown.
    pub async fn finalize(&self) -> Result<(), MergeEngineError> {
        self.exec("SELECT crsql_finalize();").await
    }
}

#[async_trait]
impl MergeEngine for CrSqliteMergeEngine {
    async fn local_version(&self) -> Result<i64, MergeEngineError> {
        let row = self
            .db
            .query_one(Statement::from_string(
                self.db.get_database_backend(),
                "SELECT crsql_db_version() AS v".to_owned(),
            ))
            .await
            .map_err(err)?
            .ok_or_else(|| MergeEngineError("crsql_db_version() returned no row".to_string()))?;
        row.try_get::<i64>("", "v").map_err(err)
    }

    async fn changes_since(&self, since: i64) -> Result<Vec<OutboundChange>, MergeEngineError> {
        // `crsql_changes.val` is ANY-typed, so we read it through the raw sqlx pool where
        // the dynamic column type is recoverable; SeaORM's typed `try_get` cannot.
        let pool = self.db.get_sqlite_connection_pool();

        // Pass 1 — WHICH entities this device changed since the watermark. The
        // `site_id` filter belongs here and only here: we re-push what we authored,
        // never an entity we merely received (no echo loop).
        let changed_rows = sqlx::query(
            "SELECT DISTINCT \"table\" AS tbl, pk FROM crsql_changes \
             WHERE db_version > ? AND site_id IS crsql_site_id()",
        )
        .bind(since)
        .fetch_all(pool)
        .await
        .map_err(err)?;
        if changed_rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut changed: HashSet<(String, Vec<u8>)> = HashSet::with_capacity(changed_rows.len());
        for row in changed_rows {
            changed.insert((
                row.try_get("tbl").map_err(err)?,
                row.try_get("pk").map_err(err)?,
            ));
        }

        // Pass 2 — the FULL column set of those entities (ADR-056).
        let grouped = self.full_rows_of(&changed).await?;

        // The lane HLC is this device's merge clock AT SEAL TIME, not the maximum
        // `db_version` inside the changeset. Both are monotonic per device, so a
        // replayed old blob is still rejected (ADR-042 §14 / ADR-044 §7), but only
        // this one advances when an unmodified entity is re-pushed. With the maximum,
        // a repaired full changeset carried the same HLC as the partial blob it was
        // meant to replace and the receiver discarded it forever (ADR-056).
        let hlc = self.local_version().await?;
        let mut out = Vec::with_capacity(grouped.len());
        for ((table, pk), change_rows) in grouped {
            out.push(outbound_change(table, &pk, &change_rows, hlc)?);
        }
        Ok(out)
    }

    async fn received_changes(
        &self,
        keep: &(dyn for<'e> Fn(&'e EntityRef) -> bool + Send + Sync),
    ) -> Result<Vec<OutboundChange>, MergeEngineError> {
        let pool = self.db.get_sqlite_connection_pool();
        // WHICH entities: those with a row another device wrote. An entity whose
        // every row is this device's is already whole in a lane of its own.
        let received = sqlx::query(
            "SELECT DISTINCT \"table\" AS tbl, pk FROM crsql_changes \
             WHERE site_id IS NOT crsql_site_id()",
        )
        .fetch_all(pool)
        .await
        .map_err(err)?;
        let mut wanted: HashSet<(String, Vec<u8>)> = HashSet::new();
        for row in received {
            let table: String = row.try_get("tbl").map_err(err)?;
            let pk: Vec<u8> = row.try_get("pk").map_err(err)?;
            let entity = EntityRef {
                entity_uuid: entity_uuid_of(&pk),
                entity_type: table,
            };
            if keep(&entity) {
                wanted.insert((entity.entity_type, pk));
            }
        }
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let grouped = self.full_rows_by_clock(&wanted).await?;
        // Sealed at this device's clock, as in `changes_since`.
        let hlc = self.local_version().await?;
        let mut out = Vec::with_capacity(grouped.len());
        for ((table, pk), change_rows) in grouped {
            out.push(outbound_change(table, &pk, &change_rows, hlc)?);
        }
        Ok(out)
    }

    async fn changes_page(
        &self,
        after: &ChangeCursor,
        max_lanes: usize,
        max_bytes: usize,
    ) -> Result<ChangePage, MergeEngineError> {
        let pool = self.db.get_sqlite_connection_pool();
        // Read first: whatever is written while the copy runs lands above it.
        let version = self.local_version().await?;
        // A bound this large asks for everything. `as i64` would wrap it negative and
        // `+ 1` would make it `LIMIT 0`: an empty page read as the end of the copy.
        let limit = max_lanes.clamp(1, i64::MAX as usize - 1);

        // WHICH entities, in order: this device's own, by the highest version it
        // authored for each. `db_version >= ?` lets the clock index narrow the scan;
        // the strictness is in HAVING, because the entities AT the cursor's version
        // that sort after its last entity are still to come. One more than the page
        // tells whether there is a next one.
        let mut sql = String::from(
            "SELECT \"table\" AS tbl, pk, MAX(db_version) AS v FROM crsql_changes \
             WHERE site_id IS crsql_site_id() AND db_version >= ? \
             GROUP BY \"table\", pk HAVING ",
        );
        sql.push_str(if after.last.is_some() {
            "MAX(db_version) > ? OR (MAX(db_version) = ? AND (\"table\", pk) > (?, ?)) "
        } else {
            "MAX(db_version) > ? "
        });
        sql.push_str("ORDER BY v, tbl, pk LIMIT ?");
        let mut query = sqlx::query(&sql).bind(after.version).bind(after.version);
        if let Some((table, pk)) = &after.last {
            query = query
                .bind(after.version)
                .bind(table.clone())
                .bind(pk.clone());
        }
        let rows = query
            .bind(limit as i64 + 1)
            .fetch_all(pool)
            .await
            .map_err(err)?;
        let mut ordered: Vec<(String, Vec<u8>, i64)> = Vec::with_capacity(rows.len());
        for row in &rows {
            ordered.push((
                row.try_get("tbl").map_err(err)?,
                row.try_get("pk").map_err(err)?,
                row.try_get("v").map_err(err)?,
            ));
        }
        let more_after_limit = ordered.len() > limit;
        ordered.truncate(limit);
        if ordered.is_empty() {
            return Ok(ChangePage {
                changes: Vec::new(),
                next: None,
                version,
            });
        }

        let wanted: HashSet<(String, Vec<u8>)> = ordered
            .iter()
            .map(|(t, pk, _)| (t.clone(), pk.clone()))
            .collect();
        let mut grouped = self.full_rows_by_clock(&wanted).await?;

        let hlc = self.local_version().await?;
        let mut changes = Vec::with_capacity(ordered.len());
        let mut bytes = 0usize;
        let mut stopped_at: Option<ChangeCursor> = None;
        for (table, pk, v) in ordered {
            let at = ChangeCursor {
                version: v,
                last: Some((table.clone(), pk.clone())),
            };
            if let Some(change_rows) = grouped.remove(&(table.clone(), pk.clone())) {
                let change = outbound_change(table, &pk, &change_rows, hlc)?;
                bytes += change.changeset.len();
                changes.push(change);
            }
            stopped_at = Some(at);
            if bytes >= max_bytes {
                break;
            }
        }
        // `stopped_at` is the last entity looked at. It is a next page only if
        // something may follow: the byte cap cut the page short, or the query had
        // more rows than the page. If `max_bytes` was reached on the very last
        // entity there is one empty page, which costs nothing.
        let reached_cap = bytes >= max_bytes;
        let next = if reached_cap || more_after_limit {
            stopped_at
        } else {
            None
        };
        Ok(ChangePage {
            changes,
            next,
            version,
        })
    }

    async fn apply(&self, change: &InboundChange) -> Result<ApplyOutcome, MergeEngineError> {
        let rows: Vec<ChangeRow> = rmp_serde::from_slice(&change.changeset).map_err(err)?;
        let pool = self.db.get_sqlite_connection_pool();

        // Completeness check (ADR-056). It only matters for a row this device does
        // NOT already have: merging into an existing row can only add or update
        // columns, never blank one. So the existence probe runs BEFORE the merge,
        // and a changeset that creates a row while missing a NOT NULL column is
        // reported incomplete, letting the caller keep the lane repairable.
        //
        // A tombstone is exempt: cr-sqlite carries a delete as the lone sentinel
        // column, so it legitimately holds none of the data columns and creates no
        // row to leave defaulted. Without this exemption every deletion replicated
        // to a device that never held the row would be reported incomplete.
        let is_tombstone = rows.iter().all(|r| r.cid == DELETE_SENTINEL_CID);
        let spec = match rows.first() {
            Some(first) if !is_tombstone => self.row_spec(&first.table).await?,
            _ => None,
        };
        let mut incomplete = false;
        if let Some(spec) = spec {
            let table = &rows[0].table;
            let existed = sqlx::query(&format!(
                "SELECT 1 FROM \"{table}\" WHERE \"{}\" = ? LIMIT 1",
                spec.pk_column
            ))
            .bind(&change.entity.entity_uuid)
            .fetch_optional(pool)
            .await
            .map_err(err)?
            .is_some();
            if !existed {
                let carried: HashSet<&str> = rows.iter().map(|r| r.cid.as_str()).collect();
                incomplete = spec
                    .not_null_columns
                    .iter()
                    .any(|c| !carried.contains(c.as_str()));
            }
        }

        let mut tx = pool.begin().await.map_err(err)?;
        for r in &rows {
            let mut q = sqlx::query(
                "INSERT INTO crsql_changes \
                 (\"table\", pk, cid, val, col_version, db_version, site_id, cl, seq) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(r.table.clone())
            .bind(r.pk.clone())
            .bind(r.cid.clone());
            // Bind the ANY-typed value with its concrete SQLite type.
            q = match &r.val {
                SqlVal::Null => q.bind(Option::<i64>::None),
                SqlVal::Int(i) => q.bind(*i),
                SqlVal::Real(f) => q.bind(*f),
                SqlVal::Text(t) => q.bind(t.clone()),
                SqlVal::Blob(b) => q.bind(b.clone()),
            };
            q.bind(r.col_version)
                .bind(r.db_version)
                .bind(r.site_id.clone())
                .bind(r.cl)
                .bind(r.seq)
                .execute(&mut *tx)
                .await
                .map_err(err)?;
        }
        tx.commit().await.map_err(err)?;
        Ok(ApplyOutcome {
            complete: !incomplete,
        })
    }

    async fn repair_after_apply(
        &self,
        entity_type: &str,
        entity_uuid: &str,
    ) -> Result<(), MergeEngineError> {
        // The replicated tables have no foreign keys (cr-sqlite forbids them), so a
        // merged-in parent deletion leaves orphan children behind. `cascade_inbound_delete`
        // acts only when the parent row is now absent (a real delete merged in), never on
        // a parent that is merely not-yet-synced, so it cannot drop an in-flight row.
        crate::infrastructure::referential_integrity::cascade_inbound_delete(
            &self.db,
            entity_type,
            entity_uuid,
        )
        .await
        .map(|_| ())
        .map_err(|e| MergeEngineError(e.to_string()))
    }

    /// A lane's entity type is the CRR it came from (see `changes_since`).
    fn knows(&self, entity_type: &str) -> bool {
        self.replicated.contains(&entity_type)
    }

    fn replicated_set_fingerprint(&self) -> Option<i64> {
        Some(crate::infrastructure::crsqlite_crr::tables_fingerprint(
            &self.replicated,
        ))
    }
}

/// The uuid an entity's lane is keyed by, from its packed primary key.
///
/// The entity uuid is the table's single TEXT primary key (our entities);
/// for a composite/non-text PK (the junctions) fall back to an opaque hex
/// key — stable per entity, which is all the lane needs there. `repair`
/// only acts on the single-uuid entity tables, where the decode succeeds.
fn entity_uuid_of(pk: &[u8]) -> String {
    decode_single_text_pk(pk).unwrap_or_else(|| hex::encode(pk))
}

/// One entity's lane: its full changeset under the entity's uuid.
fn outbound_change(
    table: String,
    pk: &[u8],
    change_rows: &[ChangeRow],
    hlc: i64,
) -> Result<OutboundChange, MergeEngineError> {
    let entity_uuid = entity_uuid_of(pk);
    let changeset = rmp_serde::to_vec(change_rows).map_err(err)?;
    // `deleted` stays false: a cr-sqlite delete is carried as tombstone rows
    // INSIDE the changeset (apply re-inserts them, and `repair_after_apply`
    // cascades the orphans), so the delete propagates without a lane-level
    // flag. Set this true only if the transport/hub ever needs a lane-level
    // delete signal (e.g. for GC); today nothing reads it.
    Ok(OutboundChange {
        entity: EntityRef {
            entity_type: table,
            entity_uuid,
        },
        deleted: false,
        changeset,
        hlc,
    })
}

/// Decode cr-sqlite's packed `crsql_changes.pk` to a single TEXT primary key (our
/// entity uuid). Returns `None` for a composite or non-text PK (the junction tables),
/// where the caller falls back to an opaque hex key.
///
/// Format (cr-sqlite v0.16.3 `pack_columns`): a `u8` column count, then per column a
/// `type | (intlen << 3)` byte; for TEXT (SQLite type tag 3) an `intlen`-byte
/// big-endian length follows, then the UTF-8 bytes. The round-trip is covered by a
/// test against the real engine, so a format change on a version bump fails loudly.
fn decode_single_text_pk(packed: &[u8]) -> Option<String> {
    const SQLITE_TEXT_TAG: u8 = 3;
    let mut it = packed.iter().copied();
    if it.next()? != 1 {
        return None; // not a single-column PK
    }
    let type_byte = it.next()?;
    if type_byte & 0x07 != SQLITE_TEXT_TAG {
        return None;
    }
    let intlen = (type_byte >> 3) as usize;
    if intlen == 0 || intlen > 8 {
        return None;
    }
    let mut len: usize = 0;
    for _ in 0..intlen {
        len = (len << 8) | (it.next()? as usize);
    }
    let bytes: Vec<u8> = it.by_ref().take(len).collect();
    if bytes.len() != len {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Decode an ANY-typed sqlx column into our serializable [`SqlVal`].
fn decode_any(row: &SqliteRow, col: &str) -> Result<SqlVal, MergeEngineError> {
    let raw = row.try_get_raw(col).map_err(err)?;
    if raw.is_null() {
        return Ok(SqlVal::Null);
    }
    match raw.type_info().name() {
        "INTEGER" => Ok(SqlVal::Int(row.try_get::<i64, _>(col).map_err(err)?)),
        "REAL" => Ok(SqlVal::Real(row.try_get::<f64, _>(col).map_err(err)?)),
        "TEXT" => Ok(SqlVal::Text(row.try_get::<String, _>(col).map_err(err)?)),
        "BLOB" => Ok(SqlVal::Blob(row.try_get::<Vec<u8>, _>(col).map_err(err)?)),
        other => Err(MergeEngineError(format!(
            "unexpected crsql_changes.val type: {other}"
        ))),
    }
}

#[cfg(feature = "crsqlite")]
impl CrSqliteMergeEngine {
    /// Test/dev helper: build an in-memory cr-sqlite database with the REAL migrated
    /// schema (uuid PK, FK removed, defaults) and every replicated table promoted to a
    /// CRR, then wrap it. Pinned to one connection (an in-memory DB and cr-sqlite's
    /// per-connection state both require it). Loads the extension dynamically.
    pub async fn open_real_schema_in_memory() -> Result<Self, MergeEngineError> {
        use sea_orm::SqlxSqliteConnector;
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
        use std::str::FromStr;

        // cr-sqlite's entry point is non-standard, so it must be named explicitly.
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(err)?
            .extension_with_entrypoint(
                crate::infrastructure::crsqlite_dynamic::vendored_extension_path(),
                "sqlite3_crsqlite_init",
            );
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(opts)
            .await
            .map_err(err)?;
        let db = SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
        crate::db::run_migrations(&db)
            .await
            .map_err(|e| MergeEngineError(format!("run_migrations: {e}")))?;
        crate::infrastructure::crsqlite_crr::setup_crrs(&db)
            .await
            .map_err(|e| MergeEngineError(format!("setup_crrs: {e}")))?;
        Ok(Self::new(db))
    }

    /// Test accessor for the wrapped connection (to seed/inspect rows via SeaORM).
    pub fn db(&self) -> &DatabaseConnection {
        &self.db
    }
}

#[cfg(all(test, feature = "crsqlite"))]
mod tests {
    use super::*;
    use crate::services::account_sync_engine::MergeEngine;
    use sea_orm::{ActiveModelTrait, EntityTrait, Set};

    // The packed-pk decoder must recover the uuid cr-sqlite actually stores. Seed a
    // row, read its packed `crsql_changes.pk`, and assert the decode round-trips —
    // guarding the byte format against a cr-sqlite version bump.
    #[tokio::test(flavor = "multi_thread")]
    async fn decode_single_text_pk_round_trips_against_real_engine() {
        let eng = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        crate::models::author::ActiveModel {
            id: Set("0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b".to_owned()),
            name: Set("Jack London".to_owned()),
            created_at: Set("2026-06-29T00:00:00Z".to_owned()),
            updated_at: Set("2026-06-29T00:00:00Z".to_owned()),
        }
        .insert(eng.db())
        .await
        .unwrap();

        let pool = eng.db().get_sqlite_connection_pool();
        let pk: Vec<u8> = sqlx::query("SELECT pk FROM crsql_changes WHERE \"table\" = 'authors'")
            .fetch_one(pool)
            .await
            .unwrap()
            .get("pk");
        assert_eq!(
            decode_single_text_pk(&pk).as_deref(),
            Some("0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b")
        );

        eng.finalize().await.unwrap();
    }

    // The lane store keeps one blob per (entity, device) and overwrites it on every
    // push, so a changeset carrying only the columns above the watermark would
    // overwrite the only complete copy of the row. A device bootstrapping afterwards
    // would then apply it with no baseline underneath and cr-sqlite would materialize
    // the row from those columns alone, the rest falling back to the CRR-ready
    // defaults. ADR-056: the watermark selects WHICH entities to send, never which
    // columns, so a re-push of an edited entity must still carry the whole row and
    // must still be applicable to an empty database.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_repushed_entity_still_carries_the_whole_row() {
        let sender = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let uuid = "019f0000-0000-7000-8000-000000000001";

        crate::models::book::ActiveModel {
            id: Set(uuid.to_owned()),
            title: Set("Martin Eden".to_owned()),
            isbn: Set(Some("9782070360000".to_owned())),
            created_at: Set("2026-06-22T15:22:47Z".to_owned()),
            updated_at: Set("2026-06-22T15:22:47Z".to_owned()),
            ..Default::default()
        }
        .insert(sender.db())
        .await
        .unwrap();

        // First sync: `since = 0` yields the whole row, and the watermark advances.
        let full = sender.changes_since(0).await.unwrap();
        assert_eq!(full.len(), 1, "the fresh book is the only outbound entity");
        let watermark = sender.local_version().await.unwrap();

        // The owner then edits one field. Only that column crosses the watermark.
        sender
            .exec(&format!(
                "UPDATE books SET isbn = '9781617294556' WHERE uuid = '{uuid}'"
            ))
            .await
            .unwrap();
        let repush = sender.changes_since(watermark).await.unwrap();
        assert_eq!(
            repush.len(),
            1,
            "only the edited book is re-sent: the watermark still selects entities"
        );
        let repush_cols: Vec<ChangeRow> = rmp_serde::from_slice(&repush[0].changeset).unwrap();
        let full_cols: Vec<ChangeRow> = rmp_serde::from_slice(&full[0].changeset).unwrap();
        assert_eq!(
            repush_cols.len(),
            full_cols.len(),
            "the re-push carries the whole row, not the columns above the watermark"
        );

        // A second device that enrolls after the edit pulls what the lane store holds
        // for this entity, with no baseline underneath it.
        let receiver = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let outcome = receiver
            .apply(&InboundChange {
                entity: EntityRef {
                    entity_type: "books".to_owned(),
                    entity_uuid: uuid.to_owned(),
                },
                deleted: false,
                changeset: repush[0].changeset.clone(),
            })
            .await
            .unwrap();
        assert!(outcome.complete, "no NOT NULL column was left to a default");

        let merged = crate::models::book::Entity::find_by_id(uuid.to_owned())
            .one(receiver.db())
            .await
            .unwrap()
            .expect("the changeset materializes a book row on the receiver");
        assert_eq!(merged.isbn.as_deref(), Some("9781617294556"));
        assert_eq!(
            merged.title, "Martin Eden",
            "the title survives the re-push"
        );
        assert_eq!(
            merged.created_at, "2026-06-22T15:22:47Z",
            "created_at survives the re-push"
        );

        sender.finalize().await.unwrap();
        receiver.finalize().await.unwrap();
    }

    // Why no caller may run `crsql_finalize()` on a connection it keeps using
    // (ADR-056). The wound is invisible until the next merge, it names no cause,
    // and nothing recovers short of a new connection. A production device sat in
    // this state and lost every sync cycle: the app's lifecycle hook finalized the
    // live pool on `detached`, which on Android does not mean the process is dying.
    //
    // This pins the hazard, not a behaviour we want: it is the reason
    // `crsqlite_crr::finalize_and_close` takes the connection by value and the
    // reason `teardown_crrs` no longer finalizes. If cr-sqlite ever makes finalize
    // recoverable, this test fails and the rule can be relaxed on purpose.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_finalized_connection_can_no_longer_merge_anything() {
        let sender = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let receiver = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let first = "019f0000-0000-7000-8000-000000000006";
        let second = "019f0000-0000-7000-8000-000000000007";
        for (uuid, title) in [(first, "Martin Eden"), (second, "White Fang")] {
            crate::models::book::ActiveModel {
                id: Set(uuid.to_owned()),
                title: Set(title.to_owned()),
                created_at: Set("2026-06-22T15:22:47Z".to_owned()),
                updated_at: Set("2026-06-22T15:22:47Z".to_owned()),
                ..Default::default()
            }
            .insert(sender.db())
            .await
            .unwrap();
        }
        let changes = sender.changes_since(0).await.unwrap();
        let lane = |uuid: &str| {
            let change = changes
                .iter()
                .find(|c| c.entity.entity_uuid == uuid)
                .expect("the book is in the outbound set");
            InboundChange {
                entity: change.entity.clone(),
                deleted: change.deleted,
                changeset: change.changeset.clone(),
            }
        };

        // A first cycle merges normally and warms the connection.
        receiver.apply(&lane(first)).await.expect("a warm merge");

        receiver.finalize().await.unwrap();

        let err = receiver
            .apply(&lane(second))
            .await
            .expect_err("a finalized connection must not silently keep merging");
        assert!(
            err.0.contains("Failed to update CRR table information"),
            "the exact wording a wedged device reports, unchanged: {}",
            err.0
        );
        // The push leg is just as dead, under yet another unrelated wording.
        let err = receiver
            .local_version()
            .await
            .expect_err("crsql_db_version is gone too");
        assert!(err.0.contains("failed to fill db version"), "{}", err.0);

        sender.finalize().await.unwrap();
        // `receiver` is deliberately left un-dropped: its pool cannot be closed
        // cleanly once cr-sqlite's statement cache has been released.
        std::mem::forget(receiver);
    }

    // Pass 2 of `changes_since` is unfiltered on `site_id`, so a re-push carries
    // the columns another device authored back to that very device, alongside
    // columns whose `db_version` sits far below the receiver's watermark. Both
    // are new shapes on the wire since ADR-056 and both must merge cleanly: when
    // a mixed-version fleet did start failing, this is the first explanation
    // reached for, and it is wrong (see the ADR). Round-trip it so the answer
    // stays recorded in the suite rather than in a diagnosis nobody re-reads.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_changeset_round_trips_through_the_device_that_authored_part_of_it() {
        let a = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let b = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let uuid = "019f0000-0000-7000-8000-000000000005";

        let ship = async |from: &CrSqliteMergeEngine, to: &CrSqliteMergeEngine| {
            let changes = from.changes_since(0).await.unwrap();
            let change = changes
                .iter()
                .find(|c| c.entity.entity_uuid == uuid)
                .expect("the book is in the outbound set");
            to.apply(&InboundChange {
                entity: change.entity.clone(),
                deleted: change.deleted,
                changeset: change.changeset.clone(),
            })
            .await
            .expect("a full changeset must merge")
        };

        crate::models::book::ActiveModel {
            id: Set(uuid.to_owned()),
            title: Set("Martin Eden".to_owned()),
            created_at: Set("2026-06-22T15:22:47Z".to_owned()),
            updated_at: Set("2026-06-22T15:22:47Z".to_owned()),
            ..Default::default()
        }
        .insert(a.db())
        .await
        .unwrap();
        assert!(ship(&a, &b).await.complete);

        // B authors one column, so A's clock ends up holding a row stamped with
        // B's site id.
        b.exec(&format!(
            "UPDATE books SET isbn = '9781617294556' WHERE uuid = '{uuid}'"
        ))
        .await
        .unwrap();
        assert!(ship(&b, &a).await.complete);

        // A re-pushes the whole row, B's column included, straight back to B.
        assert!(ship(&a, &b).await.complete);
        let merged = crate::models::book::Entity::find_by_id(uuid.to_owned())
            .one(b.db())
            .await
            .unwrap()
            .expect("the book survives the round trip");
        assert_eq!(merged.title, "Martin Eden");
        assert_eq!(merged.isbn.as_deref(), Some("9781617294556"));

        a.finalize().await.unwrap();
        b.finalize().await.unwrap();
    }

    // The anti-rollback floor (ADR-042 H5) rejects any blob whose HLC does not
    // advance. When the HLC was `max(db_version)` over the changeset, re-pushing an
    // unmodified entity carried the very same value, so the floor discarded exactly
    // the blob that would have repaired a row. Stamping the sender's clock at seal
    // time keeps the guarantee (an old replay is still lower) while letting a repair
    // through (ADR-056).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_repush_of_an_unmodified_entity_advances_the_lane_hlc() {
        let sender = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let uuid = "019f0000-0000-7000-8000-000000000002";

        crate::models::book::ActiveModel {
            id: Set(uuid.to_owned()),
            title: Set("Martin Eden".to_owned()),
            created_at: Set("2026-06-22T15:22:47Z".to_owned()),
            updated_at: Set("2026-06-22T15:22:47Z".to_owned()),
            ..Default::default()
        }
        .insert(sender.db())
        .await
        .unwrap();
        let first = sender.changes_since(0).await.unwrap();

        // Any later local write advances the device clock. The book itself is left
        // untouched, so its own column versions do not move.
        crate::models::author::ActiveModel {
            id: Set("0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b".to_owned()),
            name: Set("Jack London".to_owned()),
            created_at: Set("2026-06-29T00:00:00Z".to_owned()),
            updated_at: Set("2026-06-29T00:00:00Z".to_owned()),
        }
        .insert(sender.db())
        .await
        .unwrap();

        let repush = sender.changes_since(0).await.unwrap();
        // The two entities live in different tables, which also guards the pass-2
        // narrowing: restricting the full re-read to the changed tables must not
        // drop one of them.
        assert!(
            repush.iter().any(|c| c.entity.entity_type == "books")
                && repush.iter().any(|c| c.entity.entity_type == "authors"),
            "a push spanning two tables must carry both"
        );
        let book_again = repush
            .iter()
            .find(|c| c.entity.entity_uuid == uuid)
            .expect("the unmodified book is re-sent by a from-scratch push");
        assert!(
            book_again.hlc > first[0].hlc,
            "the repair blob must clear the floor the first push raised ({} vs {})",
            book_again.hlc,
            first[0].hlc
        );

        sender.finalize().await.unwrap();
    }

    // A sender predating ADR-056 still emits partial changesets, and blobs it already
    // wrote to the lane store outlive its upgrade. Applying one must not be silent:
    // the row is created from what the changeset carries, and the outcome reports the
    // shortfall so the caller leaves the anti-rollback floor unraised and the row
    // stays repairable.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_partial_changeset_is_applied_but_reported_incomplete() {
        let sender = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let uuid = "019f0000-0000-7000-8000-000000000003";
        crate::models::book::ActiveModel {
            id: Set(uuid.to_owned()),
            title: Set("Martin Eden".to_owned()),
            isbn: Set(Some("9782070360000".to_owned())),
            created_at: Set("2026-06-22T15:22:47Z".to_owned()),
            updated_at: Set("2026-06-22T15:22:47Z".to_owned()),
            ..Default::default()
        }
        .insert(sender.db())
        .await
        .unwrap();

        // Re-encode the changeset keeping only the columns an old sender would have
        // considered above its watermark.
        let full = sender.changes_since(0).await.unwrap();
        let kept: Vec<ChangeRow> = rmp_serde::from_slice::<Vec<ChangeRow>>(&full[0].changeset)
            .unwrap()
            .into_iter()
            .filter(|r| matches!(r.cid.as_str(), "isbn" | "updated_at"))
            .collect();
        assert_eq!(kept.len(), 2, "the stand-in partial blob keeps two columns");

        let receiver = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let outcome = receiver
            .apply(&InboundChange {
                entity: EntityRef {
                    entity_type: "books".to_owned(),
                    entity_uuid: uuid.to_owned(),
                },
                deleted: false,
                changeset: rmp_serde::to_vec(&kept).unwrap(),
            })
            .await
            .unwrap();
        assert!(
            !outcome.complete,
            "a row created without its NOT NULL columns must be reported incomplete"
        );

        let merged = crate::models::book::Entity::find_by_id(uuid.to_owned())
            .one(receiver.db())
            .await
            .unwrap()
            .expect("the partial changeset is still applied");
        assert_eq!(
            merged.isbn.as_deref(),
            Some("9782070360000"),
            "what the blob does carry is kept: partial data beats no data"
        );

        // Merging into an EXISTING row can only add or update columns, so the same
        // partial changeset is not flagged the second time around.
        let again = receiver
            .apply(&InboundChange {
                entity: EntityRef {
                    entity_type: "books".to_owned(),
                    entity_uuid: uuid.to_owned(),
                },
                deleted: false,
                changeset: rmp_serde::to_vec(&kept).unwrap(),
            })
            .await
            .unwrap();
        assert!(
            again.complete,
            "re-applying onto an existing row is not a loss"
        );

        sender.finalize().await.unwrap();
        receiver.finalize().await.unwrap();
    }

    // cr-sqlite carries a delete as the lone sentinel column, so a tombstone holds
    // none of the row's data columns by construction. Replicated to a device that
    // never held the row, it must NOT be mistaken for an amputated changeset: doing
    // so would log a false alarm for every deletion and leave the lane's
    // anti-rollback floor permanently unraised.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tombstone_is_not_mistaken_for_an_incomplete_changeset() {
        let sender = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let uuid = "019f0000-0000-7000-8000-000000000004";
        crate::models::book::ActiveModel {
            id: Set(uuid.to_owned()),
            title: Set("Martin Eden".to_owned()),
            created_at: Set("2026-06-22T15:22:47Z".to_owned()),
            updated_at: Set("2026-06-22T15:22:47Z".to_owned()),
            ..Default::default()
        }
        .insert(sender.db())
        .await
        .unwrap();
        sender
            .exec(&format!("DELETE FROM books WHERE uuid = '{uuid}'"))
            .await
            .unwrap();

        let out = sender.changes_since(0).await.unwrap();
        let cols: Vec<ChangeRow> = rmp_serde::from_slice(&out[0].changeset).unwrap();
        assert!(
            cols.iter().all(|c| c.cid == DELETE_SENTINEL_CID),
            "a delete travels as the sentinel column alone"
        );

        // A device that never held this book applies the tombstone.
        let receiver = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let outcome = receiver
            .apply(&InboundChange {
                entity: EntityRef {
                    entity_type: "books".to_owned(),
                    entity_uuid: uuid.to_owned(),
                },
                deleted: false,
                changeset: out[0].changeset.clone(),
            })
            .await
            .unwrap();
        assert!(
            outcome.complete,
            "a tombstone creates no row, so nothing was left to a default"
        );
        assert!(
            crate::models::book::Entity::find_by_id(uuid.to_owned())
                .one(receiver.db())
                .await
                .unwrap()
                .is_none(),
            "the deletion still propagates"
        );

        sender.finalize().await.unwrap();
        receiver.finalize().await.unwrap();
    }

    // `repair_after_apply` must cascade orphan children once a parent delete has
    // merged in. The replicated tables have no FK, so a vanished book leaves its
    // copies dangling; the repair hook (via `cascade_inbound_delete`) removes them
    // only because the parent row is now absent.
    #[tokio::test(flavor = "multi_thread")]
    async fn repair_after_apply_cascades_orphan_children() {
        let eng = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let now = "2026-06-29T00:00:00Z".to_owned();

        crate::models::book::ActiveModel {
            id: Set("book-1".to_owned()),
            title: Set("Martin Eden".to_owned()),
            created_at: Set(now.clone()),
            updated_at: Set(now.clone()),
            ..Default::default()
        }
        .insert(eng.db())
        .await
        .unwrap();
        crate::models::copy::ActiveModel {
            id: Set("copy-1".to_owned()),
            book_id: Set("book-1".to_owned()),
            library_id: Set(1),
            status: Set("available".to_owned()),
            is_temporary: Set(false),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(eng.db())
        .await
        .unwrap();

        // Simulate a merged-in book deletion: the row vanishes but, with FKs
        // removed, the copy is left orphaned.
        eng.exec("DELETE FROM books WHERE uuid = 'book-1'")
            .await
            .unwrap();
        let copy_exists = crate::models::copy::Entity::find_by_id("copy-1".to_owned())
            .one(eng.db())
            .await
            .unwrap()
            .is_some();
        assert!(copy_exists, "copy is orphaned before repair");

        eng.repair_after_apply("book", "book-1").await.unwrap();

        let copy_after = crate::models::copy::Entity::find_by_id("copy-1".to_owned())
            .one(eng.db())
            .await
            .unwrap();
        assert!(
            copy_after.is_none(),
            "repair must cascade-delete the orphan copy of the deleted book"
        );

        eng.finalize().await.unwrap();
    }

    // Deleting a shelf moves its sub-shelves up one level: the sender rewrites
    // the children's `parent_id` to the deleted shelf's own parent, in the same
    // local transaction as the delete. That transaction still leaves as TWO
    // lanes, because the merge ships one lane per entity (the deleted shelf, the
    // moved child), and their order is not fixed: `changes_since` sorts by
    // packed primary key, so it follows the uuids, and the receiver applies and
    // repairs each lane before the next one.
    //
    // When the delete lands first, the child still points at the vanished
    // shelf. The inbound repair used to send it to the root right there: a
    // local write, with this device's site id, that went back out and met the
    // sender's lane at an equal column version, so the result hung on
    // cr-sqlite's tie-break (a non-null value beats NULL). The repair now
    // leaves shelves' children alone (`delete_tag_links`): nothing is written
    // locally, nothing echoes, and the sender's lane sets the parent whenever
    // it lands. Both arrival orders are played here.
    #[tokio::test(flavor = "multi_thread")]
    async fn deleted_middle_shelf_child_converges_under_grandparent_in_any_lane_order() {
        let top = "019f0000-0000-7000-8000-0000000000a1";
        let middle = "019f0000-0000-7000-8000-0000000000b2";
        let leaf = "019f0000-0000-7000-8000-0000000000c3";

        for delete_lane_first in [true, false] {
            let sender = CrSqliteMergeEngine::open_real_schema_in_memory()
                .await
                .unwrap();
            let receiver = CrSqliteMergeEngine::open_real_schema_in_memory()
                .await
                .unwrap();
            for (uuid, name, parent) in [
                (top, "Living room", None),
                (middle, "Novels", Some(top)),
                (leaf, "Crime", Some(middle)),
            ] {
                crate::models::tag::ActiveModel {
                    id: Set(uuid.to_owned()),
                    name: Set(name.to_owned()),
                    parent_id: Set(parent.map(str::to_owned)),
                    path: Set(String::new()),
                    created_at: Set("2026-11-01T00:00:00Z".to_owned()),
                    updated_at: Set("2026-11-01T00:00:00Z".to_owned()),
                }
                .insert(sender.db())
                .await
                .unwrap();
            }

            // Both devices start from the same tree.
            for change in sender.changes_since(0).await.unwrap() {
                let inbound = InboundChange {
                    entity: change.entity.clone(),
                    deleted: change.deleted,
                    changeset: change.changeset.clone(),
                };
                receiver.apply(&inbound).await.unwrap();
                receiver
                    .repair_after_apply(&inbound.entity.entity_type, &inbound.entity.entity_uuid)
                    .await
                    .unwrap();
            }
            let sender_mark = sender.local_version().await.unwrap();
            let receiver_mark = receiver.local_version().await.unwrap();

            // The sender deletes the middle shelf through the real cascade.
            {
                use sea_orm::TransactionTrait;
                let txn = sender.db().begin().await.unwrap();
                crate::infrastructure::referential_integrity::delete_tag_cascade(&txn, middle)
                    .await
                    .unwrap();
                txn.commit().await.unwrap();
            }

            let mut lanes: Vec<InboundChange> = sender
                .changes_since(sender_mark)
                .await
                .unwrap()
                .into_iter()
                .filter(|c| c.entity.entity_type == "tags")
                .map(|c| InboundChange {
                    entity: c.entity,
                    deleted: c.deleted,
                    changeset: c.changeset,
                })
                .collect();
            let uuids: Vec<&str> = lanes
                .iter()
                .map(|l| l.entity.entity_uuid.as_str())
                .collect();
            assert!(
                uuids.contains(&middle) && uuids.contains(&leaf),
                "the delete and the re-parenting each ship their own lane: {uuids:?}"
            );
            lanes.sort_by_key(|l| (l.entity.entity_uuid == middle) != delete_lane_first);

            for lane in &lanes {
                receiver.apply(lane).await.unwrap();
                receiver
                    .repair_after_apply(&lane.entity.entity_type, &lane.entity.entity_uuid)
                    .await
                    .unwrap();

                if delete_lane_first && lane.entity.entity_uuid == middle {
                    // Between the two lanes: the child is left pointing at the
                    // vanished shelf (the app shows it at the first level) ...
                    let between = crate::models::tag::Entity::find_by_id(leaf.to_owned())
                        .one(receiver.db())
                        .await
                        .unwrap()
                        .expect("the sub-shelf survives the delete lane");
                    assert_eq!(
                        between.parent_id.as_deref(),
                        Some(middle),
                        "the inbound repair must not rewrite the child's parent"
                    );
                    // ... and the repair authored nothing that could echo.
                    let authored = receiver.changes_since(receiver_mark).await.unwrap();
                    assert!(
                        authored.iter().all(|c| c.entity.entity_type != "tags"),
                        "the repair must not author a shelf change"
                    );
                }
            }

            let on_receiver = crate::models::tag::Entity::find_by_id(leaf.to_owned())
                .one(receiver.db())
                .await
                .unwrap()
                .expect("the sub-shelf survives on the receiver");
            assert_eq!(
                on_receiver.parent_id.as_deref(),
                Some(top),
                "delete lane first = {delete_lane_first}: the receiver must keep the child \
                 under the grandparent"
            );

            // Whatever the receiver wrote locally while repairing goes back out.
            for change in receiver.changes_since(receiver_mark).await.unwrap() {
                let inbound = InboundChange {
                    entity: change.entity.clone(),
                    deleted: change.deleted,
                    changeset: change.changeset.clone(),
                };
                sender.apply(&inbound).await.unwrap();
                sender
                    .repair_after_apply(&inbound.entity.entity_type, &inbound.entity.entity_uuid)
                    .await
                    .unwrap();
            }
            let on_sender = crate::models::tag::Entity::find_by_id(leaf.to_owned())
                .one(sender.db())
                .await
                .unwrap()
                .expect("the sub-shelf survives on the sender");
            assert_eq!(
                on_sender.parent_id.as_deref(),
                Some(top),
                "delete lane first = {delete_lane_first}: the echo must not undo the move"
            );

            sender.finalize().await.unwrap();
            receiver.finalize().await.unwrap();
        }
    }

    // --- Paging by version (ADR-075, "Before PR 2", point 4) ---

    use crate::services::account_sync_engine::{ChangeCursor, ChangePage};
    use sea_orm::TransactionTrait;

    /// `n` authors written in ONE transaction: one `db_version` for all of them, as
    /// `crsql_as_crr` gives every row that existed before it.
    async fn insert_authors_in_one_version(eng: &CrSqliteMergeEngine, prefix: &str, n: usize) {
        let txn = eng.db().begin().await.unwrap();
        for i in 0..n {
            crate::models::author::ActiveModel {
                id: Set(format!("{prefix}-{i:03}")),
                name: Set(format!("Author {prefix} {i}")),
                created_at: Set("2026-06-29T00:00:00Z".to_owned()),
                updated_at: Set("2026-06-29T00:00:00Z".to_owned()),
            }
            .insert(&txn)
            .await
            .unwrap();
        }
        txn.commit().await.unwrap();
    }

    /// Walk every page from `start`, returning the entity uuids in order and the pages.
    async fn walk(
        eng: &CrSqliteMergeEngine,
        start: ChangeCursor,
        max_lanes: usize,
        max_bytes: usize,
    ) -> (Vec<String>, Vec<ChangePage>) {
        let mut cursor = start;
        let (mut seen, mut pages) = (Vec::new(), Vec::new());
        loop {
            let page = eng
                .changes_page(&cursor, max_lanes, max_bytes)
                .await
                .unwrap();
            seen.extend(page.changes.iter().map(|c| c.entity.entity_uuid.clone()));
            let next = page.next.clone();
            pages.push(page);
            match next {
                Some(n) => cursor = n,
                None => return (seen, pages),
            }
            assert!(pages.len() < 100, "the walk does not end");
        }
    }

    // A version shared by many entities is split across pages, and the pages together
    // hold every entity once, in a stable order.
    #[tokio::test(flavor = "multi_thread")]
    async fn one_version_is_paged_without_losing_or_repeating_an_entity() {
        let eng = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        insert_authors_in_one_version(&eng, "a", 7).await;

        let (seen, pages) = walk(&eng, ChangeCursor::default(), 3, usize::MAX).await;

        assert_eq!(
            pages.iter().map(|p| p.changes.len()).collect::<Vec<_>>(),
            vec![3, 3, 1]
        );
        let mut sorted = seen.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 7, "every author once: {seen:?}");
        assert_eq!(
            seen, sorted,
            "pages follow the packed key order inside a version"
        );
        // The watermark to keep once the copy is done is the clock read before it.
        assert_eq!(pages[2].version, eng.local_version().await.unwrap());
        assert!(pages[2].next.is_none());
        eng.finalize().await.unwrap();
    }

    // A page holding exactly the limit is the last one: no empty page follows.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_page_that_ends_exactly_at_the_limit_has_no_next() {
        let eng = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        insert_authors_in_one_version(&eng, "a", 3).await;

        let page = eng
            .changes_page(&ChangeCursor::default(), 3, usize::MAX)
            .await
            .unwrap();

        assert_eq!(page.changes.len(), 3);
        assert!(page.next.is_none());
        let empty = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let none = empty
            .changes_page(&ChangeCursor::default(), 3, usize::MAX)
            .await
            .unwrap();
        assert!(none.changes.is_empty() && none.next.is_none());
        eng.finalize().await.unwrap();
        empty.finalize().await.unwrap();
    }

    // Older versions come before newer ones, and a copy that stored a complete version
    // asks only for what is above it: an edit of an old entity moves it to the end.
    #[tokio::test(flavor = "multi_thread")]
    async fn pages_follow_the_authored_version_and_resume_above_a_complete_one() {
        let eng = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        insert_authors_in_one_version(&eng, "old", 2).await;
        insert_authors_in_one_version(&eng, "new", 2).await;

        let (seen, pages) = walk(&eng, ChangeCursor::default(), 10, usize::MAX).await;
        assert_eq!(seen, vec!["old-000", "old-001", "new-000", "new-001"]);

        // Complete version kept; then one old author is edited.
        let kept = pages[0].version;
        eng.exec("UPDATE authors SET name = 'Edited' WHERE uuid = 'old-001'")
            .await
            .unwrap();
        let (again, _) = walk(&eng, ChangeCursor::after_version(kept), 10, usize::MAX).await;
        assert_eq!(
            again,
            vec!["old-001"],
            "only what is above the kept version"
        );

        // The re-sent entity still carries its whole row (ADR-056).
        let page = eng
            .changes_page(&ChangeCursor::after_version(kept), 10, usize::MAX)
            .await
            .unwrap();
        let rows: Vec<ChangeRow> = rmp_serde::from_slice(&page.changes[0].changeset).unwrap();
        let full: Vec<ChangeRow> = rmp_serde::from_slice(
            &eng.changes_since(0)
                .await
                .unwrap()
                .into_iter()
                .find(|c| c.entity.entity_uuid == "old-001")
                .unwrap()
                .changeset,
        )
        .unwrap();
        assert_eq!(rows.len(), full.len());
        eng.finalize().await.unwrap();
    }

    // The byte cap closes a page after the lane that crosses it, so a lane larger than
    // the cap still goes through, alone, and the walk still reaches the end.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_byte_cap_closes_a_page_but_never_blocks_the_walk() {
        let eng = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        insert_authors_in_one_version(&eng, "a", 4).await;

        let (seen, pages) = walk(&eng, ChangeCursor::default(), 500, 1).await;

        assert_eq!(seen.len(), 4);
        assert!(pages.iter().all(|p| p.changes.len() <= 1));
        eng.finalize().await.unwrap();
    }

    // A device serves what it authored, never an entity it only received.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_received_entity_is_not_paged_back() {
        let sender = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        insert_authors_in_one_version(&sender, "a", 2).await;
        let receiver = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        for c in sender.changes_since(0).await.unwrap() {
            receiver
                .apply(&InboundChange {
                    entity: c.entity,
                    deleted: false,
                    changeset: c.changeset,
                })
                .await
                .unwrap();
        }

        let page = receiver
            .changes_page(&ChangeCursor::default(), 10, usize::MAX)
            .await
            .unwrap();

        assert!(page.changes.is_empty() && page.next.is_none());
        sender.finalize().await.unwrap();
        receiver.finalize().await.unwrap();
    }

    // An unbounded request is not an empty page: a bound larger than `i64::MAX` once
    // wrapped to `LIMIT 0`, which a requester reads as the end of the copy.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unbounded_lane_limit_serves_everything() {
        let eng = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        insert_authors_in_one_version(&eng, "a", 4).await;

        let page = eng
            .changes_page(&ChangeCursor::default(), usize::MAX, usize::MAX)
            .await
            .unwrap();

        assert_eq!(page.changes.len(), 4);
        assert!(page.next.is_none());
        eng.finalize().await.unwrap();
    }

    /// Both reads of the full rows must give the same rows, whatever their history:
    /// created, edited, deleted, created again, received from another device, a
    /// composite key. The page reads through the clock tables, `changes_since` through
    /// `crsql_changes`, and a change on the version of cr-sqlite shows up here.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_clock_read_gives_the_rows_of_crsql_changes() {
        let a = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let b = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        for i in 0..6 {
            a.exec(&format!(
                "INSERT INTO books (uuid, title, isbn, created_at, updated_at) VALUES \
                 ('019f0000-0000-7000-8000-00000000000{i}', 'Book {i}', '97820703600{i}0', 't', 't')"
            ))
            .await
            .unwrap();
        }
        a.exec("INSERT INTO authors (uuid, name, created_at, updated_at) VALUES ('019f0000-0000-7000-8000-0000000000a1', 'Jack', 't', 't')").await.unwrap();
        a.exec("INSERT INTO book_authors (book_id, author_id) VALUES ('019f0000-0000-7000-8000-000000000001', '019f0000-0000-7000-8000-0000000000a1')").await.unwrap();
        a.exec(
            "UPDATE books SET title = 'Edited' WHERE uuid = '019f0000-0000-7000-8000-000000000002'",
        )
        .await
        .unwrap();
        a.exec("DELETE FROM books WHERE uuid = '019f0000-0000-7000-8000-000000000003'")
            .await
            .unwrap();
        a.exec("DELETE FROM books WHERE uuid = '019f0000-0000-7000-8000-000000000004'")
            .await
            .unwrap();
        a.exec("INSERT INTO books (uuid, title, isbn, created_at, updated_at) VALUES ('019f0000-0000-7000-8000-000000000004', 'Back again', NULL, 't', 't')").await.unwrap();
        // Another device's rows (a site id other than this one's), then an edit here.
        for lane in a.changes_since(0).await.unwrap() {
            b.apply(&InboundChange {
                entity: lane.entity.clone(),
                deleted: lane.deleted,
                changeset: lane.changeset.clone(),
            })
            .await
            .unwrap();
        }
        b.exec("UPDATE books SET isbn = 'edited here' WHERE uuid = '019f0000-0000-7000-8000-000000000000'").await.unwrap();

        for eng in [&a, &b] {
            let pool = eng.db().get_sqlite_connection_pool();
            let every: HashSet<(String, Vec<u8>)> =
                sqlx::query("SELECT DISTINCT \"table\" AS tbl, pk FROM crsql_changes")
                    .fetch_all(pool)
                    .await
                    .unwrap()
                    .iter()
                    .map(|r| (r.get("tbl"), r.get("pk")))
                    .collect();
            assert!(every.len() >= 8, "the fixture holds every kind of row");
            let flat = |m: BTreeMap<(String, Vec<u8>), Vec<ChangeRow>>| {
                m.into_iter()
                    .map(|(k, rows)| {
                        let mut rows: Vec<Vec<u8>> =
                            rows.iter().map(|r| rmp_serde::to_vec(r).unwrap()).collect();
                        rows.sort();
                        (k, rows)
                    })
                    .collect::<BTreeMap<_, _>>()
            };
            let scanned = flat(eng.full_rows_of(&every).await.unwrap());
            let by_clock = flat(eng.full_rows_by_clock(&every).await.unwrap());
            assert_eq!(by_clock.len(), scanned.len());
            assert_eq!(by_clock, scanned);
        }
        a.finalize().await.unwrap();
        b.finalize().await.unwrap();
    }
}
