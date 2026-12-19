//! Client at-rest persistence of the account session (ST-05 Phase F, ADR-042 §14
//! client-persistence addendum).
//!
//! After a device enrolls into an account (passphrase or sealed path), the unlocked
//! trousseau must survive app restarts WITHOUT re-enrolling — re-deriving it would
//! demand the passphrase every launch, and the sealed path is unrepeatable (the sealing
//! device is gone). So the trousseau is sealed AT REST under the same
//! `Argon2(library_uuid)` device-local key that protects `crypto_keys`, and stored in the
//! singleton `account_session` row (migration 081) next to the opaque hub `account_id`,
//! the login `email`, and this device's random `device_id` lane key.
//!
//! The trousseau plaintext never touches the database in the clear: sealing happens
//! inside [`AccountKeyBundle::seal_at_rest`] and the 96-byte layout stays in the crypto
//! module. The device-local key is zeroized immediately after use (A1), and nothing here
//! is ever logged (A2).

use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, Statement, TransactionTrait};

use crate::crypto::account_keys::AccountKeyBundle;
use crate::crypto::encryption::{derive_key_from_password, generate_salt, zeroize_key};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use rand::rngs::OsRng;

/// A persisted account session reloaded from disk: everything a sync cycle needs except
/// the live hub client (which re-authenticates from the trousseau via login).
pub struct PersistedSession {
    /// Opaque hub account id (bound into blob AAD, keys `account_sync_state`).
    pub account_id: String,
    /// The email the account authenticates under (login / bootstrap).
    pub email: String,
    /// This device's random base64url lane key (`SyncContext.device_id`, `DeviceEntry.device_id`).
    pub device_id: String,
    /// The unlocked trousseau, decrypted only in RAM (never logged, zeroized on drop).
    pub bundle: AccountKeyBundle,
}

#[derive(Debug)]
pub enum SessionStoreError {
    /// The stored row exists but its trousseau could not be decrypted with this device's
    /// `library_uuid` (e.g. a Keychain↔NSUserDefaults swing, see the identity fragility note).
    DecryptionFailed,
    /// Crypto failure deriving the device-local key or sealing the trousseau.
    Crypto(String),
    /// Database or encoding failure.
    Storage(String),
}

impl std::fmt::Display for SessionStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DecryptionFailed => write!(f, "Stored account session could not be decrypted"),
            Self::Crypto(e) => write!(f, "Crypto error: {e}"),
            Self::Storage(e) => write!(f, "Storage error: {e}"),
        }
    }
}

impl std::error::Error for SessionStoreError {}

/// Generate a fresh random 256-bit device lane key, base64url(no-pad) (ADR-042 §13.5).
/// Random — never derived from the device's public identity — so the blind hub cannot
/// correlate an account's lanes to a publicly listed library.
pub fn generate_device_id() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Derive the device-local wrapping key on the blocking pool. The device-local KDF is
/// Argon2id 64 MiB (B7); run inline it would stall the single-threaded FFI runtime (same
/// hazard the account KDF avoids in `account_enrollment`, pattern from `api/backup.rs`), so
/// it goes through `spawn_blocking`. `salt` is `Copy`, so callers keep their own copy.
async fn derive_device_local_key(
    library_uuid: &str,
    salt: [u8; 32],
) -> Result<[u8; 32], SessionStoreError> {
    let lib = library_uuid.to_string();
    tokio::task::spawn_blocking(move || derive_key_from_password(lib.as_bytes(), &salt))
        .await
        .map_err(|e| SessionStoreError::Crypto(format!("key derivation task failed: {e}")))?
        .map_err(|e| SessionStoreError::Crypto(e.to_string()))
}

/// Persist (or replace) the account session, sealing the trousseau at rest under the
/// `Argon2(library_uuid)` device-local key. One session per device (singleton row): any
/// previous session is overwritten.
///
/// Every way into an account ends here (sign-up, passphrase, sealed pairing), so this is
/// also where the positions that do not outlive a join are reset, in the same transaction:
/// see [`reset_join_cursors`].
pub async fn persist(
    db: &DatabaseConnection,
    library_uuid: &str,
    account_id: &str,
    email: &str,
    device_id: &str,
    bundle: &AccountKeyBundle,
) -> Result<(), SessionStoreError> {
    let salt = generate_salt();
    let mut key = derive_device_local_key(library_uuid, salt).await?;
    let sealed = bundle
        .seal_at_rest(&key)
        .map_err(|e| SessionStoreError::Crypto(e.to_string()));
    zeroize_key(&mut key);
    let sealed = sealed?;

    // The floors are what tells a cover this device received from one it authored, and
    // the join below clears them: settle the covers recorded before the origin column
    // existed first (ADR-075, "Before PR 2", point 3). Best-effort: a failure leaves them
    // unresolved, which reads as authored.
    #[cfg(feature = "account_sync")]
    if let Err(e) =
        crate::services::cover_sync::resolve_cover_origins(db, bundle, account_id, device_id).await
    {
        tracing::warn!(error = %e, "could not settle the origin of the synced covers");
    }

    let txn = db
        .begin()
        .await
        .map_err(|e| SessionStoreError::Storage(e.to_string()))?;
    reset_join_cursors(&txn, account_id)
        .await
        .map_err(|e| SessionStoreError::Storage(e.to_string()))?;
    txn.execute(Statement::from_sql_and_values(
        txn.get_database_backend(),
        "INSERT INTO account_session (id, account_id, email, device_id, encrypted_bundle, salt) \
         VALUES (0, ?, ?, ?, ?, ?) \
         ON CONFLICT(id) DO UPDATE SET \
           account_id = excluded.account_id, email = excluded.email, \
           device_id = excluded.device_id, encrypted_bundle = excluded.encrypted_bundle, \
           salt = excluded.salt, created_at = datetime('now')",
        [
            account_id.into(),
            email.into(),
            device_id.into(),
            sealed.into(),
            salt.to_vec().into(),
        ],
    ))
    .await
    .map_err(|e| SessionStoreError::Storage(e.to_string()))?;
    txn.commit()
        .await
        .map_err(|e| SessionStoreError::Storage(e.to_string()))
}

/// Forget every position this device had reached in `account_id`: what it had pushed, what
/// it had received from the hub and from each other device, and the last HLC applied per
/// lane.
///
/// Signing out demotes the replicated tables and joining promotes them again, which
/// restarts the cr-sqlite clock. A push watermark kept from before then sits above the new
/// clock, and what was changed in between is never pushed, with no error. The promotion
/// also restarts the column versions, so this device has to read the whole account again to
/// agree with the others; a kept cursor or floor would skip part of it.
///
/// Where the two differ, cr-sqlite decides column by column. The account wins on what it had
/// changed since the row was created, a book removed while signed out comes back, and on a
/// column the account never changed the greater value wins, whichever side it is from. A
/// cover replaced while signed out is overwritten by the one the account holds.
///
/// Without floors, the first pull after a join accepts any blob of the account that opens,
/// as on a new device (ADR-042 section 14, H5). `registry_seq` stays: without it, an old
/// registry that still lists a removed device could be served back.
async fn reset_join_cursors<C: ConnectionTrait>(db: &C, account_id: &str) -> Result<(), DbErr> {
    for sql in [
        "UPDATE account_sync_state SET push_version = 0, pull_cursor = 0 WHERE account_id = ?",
        "DELETE FROM account_peer_cursor WHERE account_id = ?",
        "DELETE FROM account_lane_hlc WHERE account_id = ?",
    ] {
        db.execute(Statement::from_sql_and_values(
            db.get_database_backend(),
            sql,
            [account_id.into()],
        ))
        .await?;
    }
    Ok(())
}

/// Reload the persisted session, decrypting the trousseau with the device-local key.
/// `Ok(None)` if no session is stored; [`SessionStoreError::DecryptionFailed`] if the row
/// exists but the `library_uuid` no longer unlocks it (the caller surfaces recovery, never
/// a silent wipe — matching `IdentityService`).
pub async fn load(
    db: &DatabaseConnection,
    library_uuid: &str,
) -> Result<Option<PersistedSession>, SessionStoreError> {
    let row = db
        .query_one(Statement::from_string(
            db.get_database_backend(),
            "SELECT account_id, email, device_id, encrypted_bundle, salt \
             FROM account_session WHERE id = 0"
                .to_owned(),
        ))
        .await
        .map_err(|e| SessionStoreError::Storage(e.to_string()))?;
    let Some(row) = row else {
        return Ok(None);
    };

    let account_id: String = row
        .try_get("", "account_id")
        .map_err(|e| SessionStoreError::Storage(e.to_string()))?;
    let email: String = row
        .try_get("", "email")
        .map_err(|e| SessionStoreError::Storage(e.to_string()))?;
    let device_id: String = row
        .try_get("", "device_id")
        .map_err(|e| SessionStoreError::Storage(e.to_string()))?;
    let encrypted_bundle: Vec<u8> = row
        .try_get("", "encrypted_bundle")
        .map_err(|e| SessionStoreError::Storage(e.to_string()))?;
    let salt_vec: Vec<u8> = row
        .try_get("", "salt")
        .map_err(|e| SessionStoreError::Storage(e.to_string()))?;
    let salt: [u8; 32] = salt_vec
        .try_into()
        .map_err(|_| SessionStoreError::Storage("salt must be 32 bytes".to_string()))?;

    let mut key = derive_device_local_key(library_uuid, salt).await?;
    let opened = AccountKeyBundle::open_at_rest(&key, &encrypted_bundle);
    zeroize_key(&mut key);
    let bundle = opened.map_err(|_| SessionStoreError::DecryptionFailed)?;

    Ok(Some(PersistedSession {
        account_id,
        email,
        device_id,
        bundle,
    }))
}

/// Light session metadata: the plaintext columns, read WITHOUT decrypting the trousseau.
/// For the UI status surface, which must not pay the Argon2 unlock cost just to render.
pub struct SessionMetadata {
    pub account_id: String,
    pub email: String,
    pub device_id: String,
}

/// Read the persisted session's plaintext metadata (no trousseau decryption). `Ok(None)`
/// if no session is stored.
pub async fn load_metadata(
    db: &DatabaseConnection,
) -> Result<Option<SessionMetadata>, SessionStoreError> {
    let row = db
        .query_one(Statement::from_string(
            db.get_database_backend(),
            "SELECT account_id, email, device_id FROM account_session WHERE id = 0".to_owned(),
        ))
        .await
        .map_err(|e| SessionStoreError::Storage(e.to_string()))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let get = |c: &str| -> Result<String, SessionStoreError> {
        row.try_get("", c)
            .map_err(|e| SessionStoreError::Storage(e.to_string()))
    };
    Ok(Some(SessionMetadata {
        account_id: get("account_id")?,
        email: get("email")?,
        device_id: get("device_id")?,
    }))
}

/// Whether an account session is currently persisted (cheap existence probe for the UI).
pub async fn exists(db: &DatabaseConnection) -> Result<bool, SessionStoreError> {
    let row = db
        .query_one(Statement::from_string(
            db.get_database_backend(),
            "SELECT 1 AS present FROM account_session WHERE id = 0".to_owned(),
        ))
        .await
        .map_err(|e| SessionStoreError::Storage(e.to_string()))?;
    Ok(row.is_some())
}

/// Drop the persisted session (logout). Idempotent.
pub async fn clear(db: &DatabaseConnection) -> Result<(), SessionStoreError> {
    db.execute(Statement::from_string(
        db.get_database_backend(),
        "DELETE FROM account_session WHERE id = 0".to_owned(),
    ))
    .await
    .map_err(|e| SessionStoreError::Storage(e.to_string()))?;
    // Drop the inbound-lane retry queue with the session (ADR-058). Its entries
    // are decrypted changesets waiting to be merged; sign-out also demotes the
    // replicated tables back to plain ones, so nothing is left that could apply
    // them, and keeping them would hold entity data past the moment the user
    // asked for the account to leave this device. The anti-rollback floors are
    // left in place: they carry no content, and the next join resets them.
    //
    // Best-effort: sign-out must never be blocked by local bookkeeping, and a
    // database old enough to predate migration 093 has no queue to clear anyway.
    if let Err(e) = db
        .execute(Statement::from_string(
            db.get_database_backend(),
            "DELETE FROM account_pending_lane".to_owned(),
        ))
        .await
    {
        tracing::warn!(error = %e, "could not clear the lane retry queue on sign-out");
    }
    // The local copy of the device registry (ADR-075) and the per-peer cursors go too.
    // In the plain format the registry holds the names and keys of the account's
    // devices; the cursors belong to a replication this device no longer takes part in.
    // `registry_seq` stays, and so does the row: without the sequence a hub could serve
    // back an old registry that still lists a removed device when this one joins again.
    // Best-effort for the same reason as the queue above.
    for sql in [
        "UPDATE account_sync_state SET registry_blob = NULL",
        "DELETE FROM account_peer_cursor",
    ] {
        if let Err(e) = db
            .execute(Statement::from_string(
                db.get_database_backend(),
                sql.to_owned(),
            ))
            .await
        {
            tracing::warn!(error = %e, "could not clear the local registry state on sign-out");
        }
    }
    Ok(())
}

/// Refuse a full reset unless its deletes stay on this device.
///
/// A reset deletes rows from the replicated tables. While an account session
/// is persisted, or while those tables are still CRRs, cr-sqlite records the
/// deletes as tombstones that reach every device of the account: at once, or
/// on the next sign-in to the same account. The app signs out before a full
/// reset; this guard covers the doors that skip it and a sign-out whose CRR
/// teardown failed (it is best-effort). In that last case the teardown is
/// retried, so a signed-out device is not left unable to reset.
///
/// Must run before anything is wiped, the hub deregistration included.
pub(crate) async fn ensure_reset_stays_local(db: &DatabaseConnection) -> Result<(), String> {
    if exists(db)
        .await
        .map_err(|e| format!("Cannot read the account session: {e}"))?
    {
        return Err(
            "This device is still signed in to an account: sign out first, or the reset \
             would empty every device of the account"
                .to_string(),
        );
    }
    demote_tables_left_replicated(db)
        .await
        .map_err(|e| format!("{e}: the reset would reach the account's other devices"))
}

/// Demote the replicated tables a sign-out left behind: its teardown is
/// best-effort, and a device whose teardown failed has no session but still
/// has CRRs. `db` must be the connection the app runs on, the one that has
/// cr-sqlite loaded in that state. An error when some remain replicated.
pub(crate) async fn demote_tables_left_replicated(db: &DatabaseConnection) -> Result<(), String> {
    // CRRs exist only in a cr-sqlite build: elsewhere a replicated table cannot
    // be written at all, so there is nothing to demote.
    #[cfg(any(feature = "crsqlite", feature = "crsqlite-static"))]
    {
        use crate::infrastructure::crsqlite_crr::{crrs_present, teardown_crrs};
        let still_replicated = || async {
            crrs_present(db)
                .await
                .map_err(|e| format!("Cannot inspect the replicated tables: {e}"))
        };
        if still_replicated().await? {
            tracing::warn!("Replicated tables left by a sign-out, demoting them again");
            if let Err(e) = teardown_crrs(db).await {
                tracing::warn!("CRR teardown retry failed: {e}");
            }
            if still_replicated().await? {
                return Err("The replicated tables could not be demoted".to_string());
            }
        }
    }
    #[cfg(not(any(feature = "crsqlite", feature = "crsqlite-static")))]
    let _ = db;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::Database;

    async fn setup_db() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        crate::infrastructure::db::run_migrations(&db)
            .await
            .unwrap();
        db
    }

    #[test]
    fn device_ids_are_random_and_url_safe() {
        let a = generate_device_id();
        let b = generate_device_id();
        assert_ne!(a, b, "device ids must not collide");
        // 32 bytes base64url(no-pad) = 43 chars, no padding, url-safe alphabet only.
        assert_eq!(a.len(), 43);
        assert!(URL_SAFE_NO_PAD.decode(&a).unwrap().len() == 32);
    }

    #[tokio::test]
    async fn persist_load_roundtrip() {
        let db = setup_db().await;
        let uuid = "lib-uuid-1";
        let bundle = AccountKeyBundle::generate();
        let device_id = generate_device_id();

        assert!(load(&db, uuid).await.unwrap().is_none());
        assert!(!exists(&db).await.unwrap());

        persist(&db, uuid, "acct-1", "r@e.org", &device_id, &bundle)
            .await
            .unwrap();
        assert!(exists(&db).await.unwrap());

        let loaded = load(&db, uuid).await.unwrap().expect("session present");
        assert_eq!(loaded.account_id, "acct-1");
        assert_eq!(loaded.email, "r@e.org");
        assert_eq!(loaded.device_id, device_id);
        assert_eq!(loaded.bundle.account_auth_pk(), bundle.account_auth_pk());
    }

    #[tokio::test]
    async fn wrong_library_uuid_fails_decryption_without_wiping() {
        let db = setup_db().await;
        let bundle = AccountKeyBundle::generate();
        persist(&db, "correct-uuid", "acct-1", "r@e.org", "devid", &bundle)
            .await
            .unwrap();

        // A storage swing changes the library_uuid: the row must NOT silently decrypt.
        // (PersistedSession holds the secret trousseau and has no Debug, so match
        // rather than unwrap_err on the Ok variant.)
        match load(&db, "wrong-uuid").await {
            Err(SessionStoreError::DecryptionFailed) => {}
            other => panic!(
                "expected DecryptionFailed, got a different outcome: {:?}",
                other.is_ok()
            ),
        }
        // The row is preserved so the correct uuid can still recover it.
        assert!(exists(&db).await.unwrap());
        assert!(load(&db, "correct-uuid").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn persist_replaces_previous_session() {
        let db = setup_db().await;
        let uuid = "lib-uuid-2";
        let first = AccountKeyBundle::generate();
        let second = AccountKeyBundle::generate();

        persist(&db, uuid, "acct-1", "a@e.org", "dev-a", &first)
            .await
            .unwrap();
        persist(&db, uuid, "acct-2", "b@e.org", "dev-b", &second)
            .await
            .unwrap();

        let loaded = load(&db, uuid).await.unwrap().unwrap();
        assert_eq!(loaded.account_id, "acct-2");
        assert_eq!(loaded.device_id, "dev-b");
        assert_eq!(loaded.bundle.account_auth_pk(), second.account_auth_pk());
    }

    /// Joining an account restarts the cr-sqlite clock, so every position reached before is
    /// forgotten for that account, the per-lane floors included. The registry sequence stays.
    #[tokio::test]
    async fn persist_resets_the_cursors_of_the_joined_account_only() {
        use crate::services::account_sync_engine::{DbSyncStateStore, PeerCursor, SyncStateStore};

        let db = setup_db().await;
        let store = DbSyncStateStore::new(db.clone());
        let peer = PeerCursor {
            row_version: 12,
            cover_hlc: 34,
        };
        for account in ["acct-1", "acct-2"] {
            store.set_push_version(account, 40).await.unwrap();
            store.set_pull_cursor(account, 50).await.unwrap();
            store.set_registry_seq(account, 3).await.unwrap();
            store.set_peer_cursor(account, "devB", peer).await.unwrap();
            store
                .set_lane_hlc(account, "oid-1", "devB", 7)
                .await
                .unwrap();
        }

        let bundle = AccountKeyBundle::generate();
        persist(&db, "u", "acct-1", "r@e.org", "dev-a", &bundle)
            .await
            .unwrap();

        assert_eq!(store.push_version("acct-1").await.unwrap(), 0);
        assert_eq!(
            store.peer_cursor("acct-1", "devB").await.unwrap(),
            PeerCursor::default()
        );
        assert_eq!(store.pull_cursor("acct-1").await.unwrap(), 0);
        assert_eq!(store.lane_hlc("acct-1", "oid-1", "devB").await.unwrap(), 0);
        assert_eq!(store.registry_seq("acct-1").await.unwrap(), 3);

        assert_eq!(store.push_version("acct-2").await.unwrap(), 40);
        assert_eq!(store.peer_cursor("acct-2", "devB").await.unwrap(), peer);
        assert_eq!(store.pull_cursor("acct-2").await.unwrap(), 50);
        assert_eq!(store.lane_hlc("acct-2", "oid-1", "devB").await.unwrap(), 7);
    }

    /// The floors are what tells a received cover from an authored one, and a join clears
    /// them: the covers recorded before the origin column existed are settled first.
    #[cfg(feature = "account_sync")]
    #[tokio::test]
    async fn persist_settles_the_origin_of_older_covers_before_clearing_the_floors() {
        use crate::infrastructure::cover_sync_state;
        use crate::services::account_sync_engine::{DbSyncStateStore, SyncStateStore};

        let db = setup_db().await;
        let bundle = AccountKeyBundle::generate();
        // Two rows from before the column: one this device received, one it authored.
        db.execute_unprepared(
            "INSERT INTO cover_sync_state (book_uuid, file_mtime) \
             VALUES ('c-received', 10), ('c-own', 20)",
        )
        .await
        .unwrap();
        let store = DbSyncStateStore::new(db.clone());
        let received_lane = bundle.opaque_id_b64("cover", "c-received");
        store
            .set_lane_hlc("acct-1", &received_lane, "devB", 7)
            .await
            .unwrap();

        persist(&db, "u", "acct-1", "r@e.org", "dev-a", &bundle)
            .await
            .unwrap();

        assert_eq!(
            store
                .lane_hlc("acct-1", &received_lane, "devB")
                .await
                .unwrap(),
            0,
            "the join cleared the floor"
        );
        assert!(
            cover_sync_state::unresolved_origins(&db)
                .await
                .unwrap()
                .is_empty()
        );
        let received = cover_sync_state::received_mtimes(&db).await.unwrap();
        assert_eq!(received.get("c-received"), Some(&10));
        assert!(!received.contains_key("c-own"));
    }

    /// The reset and the session are written together: a join that fails leaves the device
    /// with the session and the positions it had.
    #[tokio::test]
    async fn persist_keeps_the_cursors_when_the_session_is_not_written() {
        use crate::services::account_sync_engine::{DbSyncStateStore, PeerCursor, SyncStateStore};

        let db = setup_db().await;
        let store = DbSyncStateStore::new(db.clone());
        let peer = PeerCursor {
            row_version: 12,
            cover_hlc: 34,
        };
        store.set_push_version("acct-1", 40).await.unwrap();
        store.set_peer_cursor("acct-1", "devB", peer).await.unwrap();
        store.set_pull_cursor("acct-1", 50).await.unwrap();
        store
            .set_lane_hlc("acct-1", "oid-1", "devB", 7)
            .await
            .unwrap();
        db.execute_unprepared(
            "CREATE TRIGGER refuse_session BEFORE INSERT ON account_session \
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .await
        .unwrap();

        let bundle = AccountKeyBundle::generate();
        let joined = persist(&db, "u", "acct-1", "r@e.org", "dev-a", &bundle).await;

        assert!(matches!(joined, Err(SessionStoreError::Storage(_))));
        assert!(!exists(&db).await.unwrap());
        assert_eq!(store.push_version("acct-1").await.unwrap(), 40);
        assert_eq!(store.peer_cursor("acct-1", "devB").await.unwrap(), peer);
        assert_eq!(store.pull_cursor("acct-1").await.unwrap(), 50);
        assert_eq!(store.lane_hlc("acct-1", "oid-1", "devB").await.unwrap(), 7);
    }

    #[tokio::test]
    async fn clear_removes_session() {
        let db = setup_db().await;
        let bundle = AccountKeyBundle::generate();
        persist(&db, "u", "acct-1", "r@e.org", "devid", &bundle)
            .await
            .unwrap();
        clear(&db).await.unwrap();
        assert!(!exists(&db).await.unwrap());
        assert!(load(&db, "u").await.unwrap().is_none());
        // Idempotent.
        clear(&db).await.unwrap();
    }

    /// Sign-out also drops the inbound-lane retry queue (ADR-058). Its entries are
    /// decrypted entity data, and sign-out demotes the replicated tables so nothing
    /// is left that could apply them: keeping them would hold that data past the
    /// moment the user asked for the account to leave this device.
    #[tokio::test]
    async fn clear_drops_the_lane_retry_queue() {
        use crate::services::account_sync_engine::{
            DbSyncStateStore, EntityRef, PendingLane, SyncStateStore,
        };

        let db = setup_db().await;
        let store = DbSyncStateStore::new(db.clone());
        store
            .put_pending_lane(
                "acct-1",
                &PendingLane {
                    opaque_id: "oid-1".to_string(),
                    device_id: "devB".to_string(),
                    entity: EntityRef {
                        entity_type: "book".to_string(),
                        entity_uuid: "book-1".to_string(),
                    },
                    deleted: false,
                    changeset: vec![0xAB, 0xCD],
                    hlc: 7,
                    attempts: 0,
                },
            )
            .await
            .unwrap();
        assert_eq!(store.pending_lanes("acct-1").await.unwrap().len(), 1);

        clear(&db).await.unwrap();

        assert!(
            store.pending_lanes("acct-1").await.unwrap().is_empty(),
            "sign-out must not leave queued changesets on the device"
        );
        // The anti-rollback floors are deliberately NOT cleared: they carry no
        // content and must survive a re-enrollment.
        store
            .set_lane_hlc("acct-1", "oid-1", "devB", 7)
            .await
            .unwrap();
        clear(&db).await.unwrap();
        assert_eq!(store.lane_hlc("acct-1", "oid-1", "devB").await.unwrap(), 7);
    }

    // A reset deletes rows from the replicated tables. While a session or the
    // CRR machinery remains, those deletes become tombstones that reach every
    // device of the account, at once or on the next sign-in.

    #[tokio::test]
    async fn reset_guard_lets_a_device_without_an_account_reset() {
        let db = setup_db().await;
        ensure_reset_stays_local(&db).await.unwrap();
    }

    #[tokio::test]
    async fn reset_guard_refuses_while_a_session_remains() {
        let db = setup_db().await;
        let bundle = AccountKeyBundle::generate();
        persist(&db, "lib-uuid", "acct-1", "r@e.org", "dev-a", &bundle)
            .await
            .unwrap();

        let err = ensure_reset_stays_local(&db).await.unwrap_err();
        assert!(err.contains("signed in"), "unexpected error: {err}");
        assert!(
            exists(&db).await.unwrap(),
            "the guard must not touch the session"
        );
    }

    #[cfg(any(feature = "crsqlite", feature = "crsqlite-static"))]
    #[tokio::test]
    async fn reset_guard_refuses_when_replicated_tables_survive_the_teardown() {
        // A clock table the teardown does not demote stands in for a teardown
        // that fails again: the reset must refuse rather than record tombstones.
        let db = setup_db().await;
        db.execute(Statement::from_string(
            db.get_database_backend(),
            "CREATE TABLE not_replicated__crsql_clock (id INTEGER)".to_owned(),
        ))
        .await
        .unwrap();

        let err = ensure_reset_stays_local(&db).await.unwrap_err();
        assert!(
            err.contains("could not be demoted"),
            "unexpected error: {err}"
        );
    }
}
