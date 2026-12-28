// E2EE account sync: enrollment, device pairing, sync runs, logout, backend shutdown.
// Included by api/frb.rs (include!, not a module): items must stay in
// crate::api::frb so the generated bindings keep their names, and file order
// mirrors the include! order because the generated Dart facade follows
// declaration order. Shared imports live in frb.rs.

// ============ Account E2EE Sync — session + enrollment ============
//
// Exposes the already-built account-sync services (enrollment, signed device registry,
// at-rest persistence) to Flutter. Scope here: JOIN an existing account (passphrase or
// sealed QR pairing), manage authorized devices, and hold the unlocked trousseau in RAM
// across calls. Out of scope (separate slices): account SIGNUP (needs the descriptor
// signer + recovery kit + passphrase policy) and the data sync cycle `sync_once` (needs
// the data merge engine, not built yet). `account_refresh_devices_ffi` already drives the real
// registry adoption that `sync_once` will sit behind.

/// The unlocked account session, held in RAM for the running process. Dropping it zeroizes
/// the trousseau (A1). Rehydrated from the encrypted `account_session` row on first use
/// after launch via [`ensure_account_session`].
struct AccountSession {
    /// Shared with the client so it can re-login on its own when the hub expires the
    /// session token (`enable_auto_reauth`), without a second copy of the trousseau in RAM.
    bundle: std::sync::Arc<crate::crypto::account_keys::AccountKeyBundle>,
    client: crate::services::account_sync_client::AccountSyncClient,
    account_id: String,
    device_id: String,
    email: String,
}

static ACCOUNT_SESSION: AccountSlot = AccountSlot::empty();

/// The session of the process, and the part of it the local exchange serves with.
///
/// The session lock is held for the whole of a sync cycle or an exchange. Serving must not
/// wait for it, nor answer "busy" whenever it is taken, so what it needs is also published
/// behind a lock of its own (ADR-075, phase 2). A request holds the read side while it is
/// answered; whoever takes the session away takes the session lock first, then the write
/// side, and so waits for the answers in progress.
struct AccountSlot {
    session: tokio::sync::Mutex<Option<AccountSession>>,
    serving: tokio::sync::RwLock<Option<ServingAccount>>,
}

/// What answering a peer needs of an open session.
#[cfg_attr(not(feature = "account_sync"), allow(dead_code))]
struct ServingAccount {
    bundle: std::sync::Arc<crate::crypto::account_keys::AccountKeyBundle>,
    account_id: String,
    device_id: String,
}

impl ServingAccount {
    fn of(session: &AccountSession) -> Self {
        Self {
            bundle: session.bundle.clone(),
            account_id: session.account_id.clone(),
            device_id: session.device_id.clone(),
        }
    }
}

impl AccountSlot {
    const fn empty() -> Self {
        Self {
            session: tokio::sync::Mutex::const_new(None),
            serving: tokio::sync::RwLock::const_new(None),
        }
    }

    async fn lock(&self) -> tokio::sync::MutexGuard<'_, Option<AccountSession>> {
        self.session.lock().await
    }

    /// The session lock if nothing holds it, for what gives way (an automatic exchange).
    #[cfg_attr(not(feature = "account_sync"), allow(dead_code))]
    fn try_lock(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<AccountSession>>, tokio::sync::TryLockError>
    {
        self.session.try_lock()
    }

    /// Open `session`, in both halves. `guard` is the session lock of this slot.
    async fn open(&self, guard: &mut Option<AccountSession>, session: AccountSession) {
        *self.serving.write().await = Some(ServingAccount::of(&session));
        *guard = Some(session);
    }

    /// Both locks, for what takes the session away: waits for the exchange in progress and
    /// for the requests being served, and keeps new ones off until dropped.
    async fn closing(&self) -> ClosingSession<'_> {
        let session = self.session.lock().await;
        let serving = self.serving.write().await;
        ClosingSession { session, serving }
    }

    /// A slot with `session` open, as the process has it after an unlock.
    #[cfg(test)]
    fn holding(session: AccountSession) -> Self {
        Self {
            serving: tokio::sync::RwLock::new(Some(ServingAccount::of(&session))),
            session: tokio::sync::Mutex::new(Some(session)),
        }
    }
}

/// The session on its way out, see [`AccountSlot::closing`].
struct ClosingSession<'a> {
    session: tokio::sync::MutexGuard<'a, Option<AccountSession>>,
    serving: tokio::sync::RwLockWriteGuard<'a, Option<ServingAccount>>,
}

impl ClosingSession<'_> {
    /// Drop the session, in both halves.
    fn close(&mut self) {
        *self.session = None;
        *self.serving = None;
    }
}

/// The random `device_id` lane key a NEW device generates when it shows its pairing QR,
/// kept until the sealed trousseau comes back so it enrolls under the SAME id the
/// authorizing device wrote into the registry. RAM-only: pairing is one in-person flow.
static PENDING_PAIRING_DEVICE_ID: tokio::sync::Mutex<Option<String>> =
    tokio::sync::Mutex::const_new(None);

/// The library UUID this device's identity was initialized with (the at-rest KDF input).
fn account_library_uuid() -> Result<String, String> {
    IDENTITY_SERVICE
        .get()
        .ok_or("Identity not initialized")?
        .library_uuid()
        .map(|s| s.to_string())
        .ok_or_else(|| "Library UUID not available".to_string())
}

/// This device's `DeviceEntry` for the signed registry: its random lane key plus its
/// reused ADR-039 `NodeIdentity` public keys.
fn account_device_entry(
    device_id: &str,
    name: &str,
) -> Result<crate::crypto::device_registry::DeviceEntry, String> {
    let svc = IDENTITY_SERVICE.get().ok_or("Identity not initialized")?;
    let identity = svc.identity()?;
    Ok(crate::crypto::device_registry::DeviceEntry {
        device_id: device_id.to_string(),
        ed25519_pk: identity.verifying_key().to_bytes(),
        x25519_pk: identity.x25519_public_key().to_bytes(),
        name: name.to_string(),
    })
}

/// Whether enrollment must be followed by an app restart to activate data sync.
///
/// CRR-ification (and the cr-sqlite pool) is gated on enrollment + a restart: a device
/// that just enrolled booted in plain mode, so its replicated tables are not yet CRRs and
/// the merge engine cannot run until the next boot flips it into sync mode (see
/// `db::init_db_account_sync`). True iff the live database has no CRRs yet; on builds
/// without account sync there is no cr-sqlite, so a restart changes nothing → false.
#[cfg(feature = "account_sync")]
async fn enrollment_restart_required(db: &DatabaseConnection) -> bool {
    // On error, assume a restart is needed (safer: the user reboots and `setup_crrs` runs).
    !crate::infrastructure::crsqlite_crr::crrs_present(db)
        .await
        .unwrap_or(false)
}
#[cfg(not(feature = "account_sync"))]
async fn enrollment_restart_required(_db: &DatabaseConnection) -> bool {
    false
}

/// Install the freshly unlocked session into the process-global slot, replacing any prior
/// one (dropping it zeroizes the old trousseau, A1). Call AFTER building the status JSON,
/// since this takes ownership of the metadata fields.
async fn store_account_session(
    bundle: crate::crypto::account_keys::AccountKeyBundle,
    mut client: crate::services::account_sync_client::AccountSyncClient,
    account_id: String,
    device_id: String,
    email: String,
) {
    let bundle = std::sync::Arc::new(bundle);
    // The hub expires the session token 30 minutes after login and never slides the TTL,
    // while this process can stay up for days: let the client mint itself a new one.
    client.enable_auto_reauth(email.clone(), std::sync::Arc::clone(&bundle));
    let session = AccountSession {
        bundle,
        client,
        account_id,
        device_id,
        email,
    };
    let mut guard = ACCOUNT_SESSION.lock().await;
    ACCOUNT_SESSION.open(&mut guard, session).await;
}

/// JSON status object for the UI: signed-in flag plus the plaintext metadata.
fn account_status_json(signed_in: bool, email: &str, account_id: &str, device_id: &str) -> String {
    serde_json::json!({
        "signed_in": signed_in,
        "email": email,
        "account_id": account_id,
        "device_id": device_id,
    })
    .to_string()
}

/// Status JSON returned by the join / sealed-pairing enrollment FFIs: the signed-in
/// metadata plus the restart-required flag. (Signup builds its own variant since it also
/// carries the one-time recovery phrase.)
fn enrollment_status_json(
    email: &str,
    account_id: &str,
    device_id: &str,
    restart_required: bool,
) -> String {
    serde_json::json!({
        "signed_in": true,
        "email": email,
        "account_id": account_id,
        "device_id": device_id,
        "restart_required": restart_required,
    })
    .to_string()
}

/// Rebuild the unlocked session from the stored row: decrypt the trousseau under the
/// device-local key and hand it to `client` with renewal armed. No network call: the hub
/// need not be reachable to open the account (ADR-075), the client logs in on its first
/// bearer-protected call, and again whenever the hub expires its token.
async fn restore_account_session(
    db: &DatabaseConnection,
    library_uuid: &str,
    mut client: crate::services::account_sync_client::AccountSyncClient,
) -> Result<AccountSession, String> {
    let persisted = crate::services::account_session_service::load(db, library_uuid)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("No account session on this device")?;
    let bundle = std::sync::Arc::new(persisted.bundle);
    // Covers recorded before the origin column existed are settled while the floors that
    // tell them apart are still there (ADR-075, "Before PR 2", point 3).
    #[cfg(feature = "account_sync")]
    settle_cover_origins(db, &bundle, &persisted.account_id, &persisted.device_id).await;
    // The hub's session token dies 30 minutes after login and this session object
    // outlives it: the client mints its own, from the first call on.
    client.enable_auto_reauth(persisted.email.clone(), std::sync::Arc::clone(&bundle));
    Ok(AccountSession {
        bundle,
        client,
        account_id: persisted.account_id,
        device_id: persisted.device_id,
        email: persisted.email,
    })
}

/// Date the covers put on this device after the one received for the same book, before the
/// covers are read to be pushed or served. Best-effort: a failure is logged and the covers
/// keep the time of their files.
#[cfg(feature = "account_sync")]
async fn date_own_covers(
    db: &DatabaseConnection,
    covers_dir: &std::path::Path,
    bundle: &crate::crypto::account_keys::AccountKeyBundle,
    account_id: &str,
    device_id: &str,
) {
    if let Err(e) = crate::services::cover_sync::date_covers_after_received(
        db, covers_dir, bundle, account_id, device_id,
    )
    .await
    {
        tracing::warn!(error = %e, "could not date the covers put on this device");
    }
}

/// The covers this device serves, dated before the list of them is read: once per exchange,
/// and only for a sender the registry has already named, not on every request that reaches
/// the gate.
#[cfg(feature = "account_sync")]
struct DatingCovers<'a> {
    inner: &'a crate::services::cover_sync::DbLanCovers,
    db: &'a DatabaseConnection,
    covers_dir: &'a std::path::Path,
    bundle: &'a crate::crypto::account_keys::AccountKeyBundle,
    account_id: &'a str,
    device_id: &'a str,
}

#[cfg(feature = "account_sync")]
#[async_trait::async_trait]
impl crate::services::account_lan_service::LanCovers for DatingCovers<'_> {
    async fn authored(
        &self,
    ) -> Result<Vec<(String, i64)>, crate::services::account_sync_engine::SyncError> {
        date_own_covers(
            self.db,
            self.covers_dir,
            self.bundle,
            self.account_id,
            self.device_id,
        )
        .await;
        self.inner.authored().await
    }

    async fn read(
        &self,
        book_uuids: &[String],
        max_bytes: usize,
    ) -> Result<
        crate::services::account_lan_service::CoverBatch,
        crate::services::account_sync_engine::SyncError,
    > {
        self.inner.read(book_uuids, max_bytes).await
    }
}

/// Settle the origin of the older cover rows of this device. Best-effort: a failure is
/// logged and the rows stay unresolved, which reads as authored; the next opening tries again.
#[cfg(feature = "account_sync")]
async fn settle_cover_origins(
    db: &DatabaseConnection,
    bundle: &crate::crypto::account_keys::AccountKeyBundle,
    account_id: &str,
    device_id: &str,
) {
    if let Err(e) =
        crate::services::cover_sync::resolve_cover_origins(db, bundle, account_id, device_id).await
    {
        tracing::warn!(error = %e, "could not settle the origin of the synced covers");
    }
}

/// Open the in-RAM session from disk if empty. Errors if no session is persisted.
/// Never contacts the hub: see [`restore_account_session`].
async fn ensure_account_session<'a>(
    guard: &'a mut tokio::sync::MutexGuard<'_, Option<AccountSession>>,
) -> Result<&'a mut AccountSession, String> {
    if guard.is_none() {
        let db = db().ok_or("Database not initialized")?;
        let lib = account_library_uuid()?;
        let client = crate::services::account_sync_client::AccountSyncClient::new()
            .map_err(|e| e.to_string())?;
        let session = restore_account_session(db, &lib, client).await?;
        ACCOUNT_SESSION.open(guard, session).await;
    }
    Ok(guard.as_mut().expect("session populated above"))
}

/// Account session status for the UI. Cheap: reads the plaintext metadata columns and
/// never decrypts the trousseau or hits the network.
pub async fn account_status_ffi() -> Result<String, String> {
    let db = db().ok_or("Database not initialized")?;
    match crate::services::account_session_service::load_metadata(db)
        .await
        .map_err(|e| e.to_string())?
    {
        Some(m) => Ok(account_status_json(
            true,
            &m.email,
            &m.account_id,
            &m.device_id,
        )),
        None => Ok(account_status_json(false, "", "", "")),
    }
}

/// Join an EXISTING account on this device with its passphrase (Path A). Unlocks the
/// trousseau, enrolls this device into the signed registry, and persists the session.
pub async fn account_enroll_passphrase_ffi(
    email: String,
    passphrase: String,
    device_name: String,
) -> Result<String, String> {
    let db = db().ok_or("Database not initialized")?;
    let lib = account_library_uuid()?;

    let mut client = crate::services::account_sync_client::AccountSyncClient::new()
        .map_err(|e| e.to_string())?;
    let pass = secrecy::SecretString::new(passphrase);
    let enrolled =
        crate::services::account_enrollment::enroll_with_passphrase(&mut client, &email, &pass)
            .await
            .map_err(|e| e.to_string())?;

    // Add this device to the account's signed registry so peers accept its lanes (H3).
    let device_id = crate::services::account_session_service::generate_device_id();
    let entry = account_device_entry(&device_id, &device_name)?;
    let state = crate::services::account_sync_engine::DbSyncStateStore::new(db.clone());
    crate::services::account_sync_engine::enroll_device(
        &client,
        &state,
        &enrolled.bundle,
        &enrolled.account_id,
        entry,
    )
    .await
    .map_err(|e| e.to_string())?;

    crate::services::account_session_service::persist(
        db,
        &lib,
        &enrolled.account_id,
        &email,
        &device_id,
        &enrolled.bundle,
    )
    .await
    .map_err(|e| e.to_string())?;

    let restart_required = enrollment_restart_required(db).await;
    let status = enrollment_status_json(&email, &enrolled.account_id, &device_id, restart_required);
    store_account_session(
        enrolled.bundle,
        client,
        enrolled.account_id,
        device_id,
        email,
    )
    .await;
    Ok(status)
}

/// NEW device, step 1: generate this device's lane key and return the `bg-pair` QR payload
/// (its lane key + ADR-039 public keys) for an authorized device to scan. The payload
/// carries NO secret; the X25519 public key in it is what the authorized device will seal
/// the trousseau to (ADR-045 authenticated channel).
pub async fn account_get_device_pairing_qr_ffi(device_name: String) -> Result<String, String> {
    let svc = IDENTITY_SERVICE.get().ok_or("Identity not initialized")?;
    let identity = svc.identity()?;
    let device_id = crate::services::account_session_service::generate_device_id();
    let payload = crate::services::account_pairing::build_pairing_qr(
        &device_id,
        &identity.verifying_key().to_bytes(),
        &identity.x25519_public_key().to_bytes(),
        &device_name,
    );
    *PENDING_PAIRING_DEVICE_ID.lock().await = Some(device_id);
    Ok(payload)
}

/// AUTHORIZED device: scan a NEW device's `bg-pair` QR, seal the trousseau to it, and add it
/// to the signed registry. Returns the `bg-sealed` payload (sealed blob + account email) to
/// show back as a QR.
///
/// SECURITY (ADR-045 / ADR-042 §14 H2): the X25519 key the trousseau is sealed to comes
/// ONLY from the scanned payload (`req.x25519_pk`) — never a hub field. Do not refactor this
/// to source the key from anywhere else.
pub async fn account_authorize_device_ffi(pairing_qr_payload: String) -> Result<String, String> {
    let req = crate::services::account_pairing::parse_pairing_qr(&pairing_qr_payload)
        .map_err(|e| e.to_string())?;
    let db = db().ok_or("Database not initialized")?;

    let mut guard = ACCOUNT_SESSION.lock().await;
    let session = ensure_account_session(&mut guard).await?;

    // Seal to the scanned key, and only the scanned key.
    let sealed = session
        .bundle
        .seal_to_device(&req.x25519_pk)
        .map_err(|e| e.to_string())?;

    let state = crate::services::account_sync_engine::DbSyncStateStore::new(db.clone());
    crate::services::account_sync_engine::enroll_device(
        &session.client,
        &state,
        &session.bundle,
        &session.account_id,
        req.to_device_entry(),
    )
    .await
    .map_err(|e| e.to_string())?;

    Ok(crate::services::account_pairing::build_sealed_qr(
        &sealed,
        &session.email,
    ))
}

/// NEW device, step 2: scan the `bg-sealed` QR returned by the authorized device, open the
/// trousseau with this device's X25519 identity, authenticate, and persist the session. The
/// authorizing device already registered this device, so no registry write happens here.
pub async fn account_enroll_from_sealed_ffi(sealed_qr_payload: String) -> Result<String, String> {
    let (sealed, email) = crate::services::account_pairing::parse_sealed_qr(&sealed_qr_payload)
        .map_err(|e| e.to_string())?;
    let db = db().ok_or("Database not initialized")?;
    let lib = account_library_uuid()?;
    let device_id = PENDING_PAIRING_DEVICE_ID
        .lock()
        .await
        .clone()
        .ok_or("No pending pairing on this device; show the pairing QR first")?;

    let svc = IDENTITY_SERVICE.get().ok_or("Identity not initialized")?;
    let identity = svc.identity()?;
    let mut client = crate::services::account_sync_client::AccountSyncClient::new()
        .map_err(|e| e.to_string())?;
    let enrolled = crate::services::account_enrollment::enroll_from_sealed_bundle(
        &mut client,
        &email,
        identity,
        &sealed,
    )
    .await
    .map_err(|e| e.to_string())?;

    crate::services::account_session_service::persist(
        db,
        &lib,
        &enrolled.account_id,
        &email,
        &device_id,
        &enrolled.bundle,
    )
    .await
    .map_err(|e| e.to_string())?;

    *PENDING_PAIRING_DEVICE_ID.lock().await = None;
    let restart_required = enrollment_restart_required(db).await;
    let status = enrollment_status_json(&email, &enrolled.account_id, &device_id, restart_required);
    store_account_session(
        enrolled.bundle,
        client,
        enrolled.account_id,
        device_id,
        email,
    )
    .await;
    Ok(status)
}

/// Fetch and adopt the account's signed device registry, returning the authorized devices
/// as JSON (`{device_id, name, is_self}`). This is the H3 step `sync_once` runs first; it
/// is exposed on its own so the UI can list/refresh devices before data sync ships.
pub async fn account_refresh_devices_ffi() -> Result<String, String> {
    let db = db().ok_or("Database not initialized")?;
    let mut guard = ACCOUNT_SESSION.lock().await;
    let session = ensure_account_session(&mut guard).await?;

    let state = crate::services::account_sync_engine::DbSyncStateStore::new(db.clone());
    let registry = crate::services::account_sync_engine::refresh_authorized_devices(
        &session.client,
        &state,
        &session.account_id,
        &session.bundle,
    )
    .await
    .map_err(|e| e.to_string())?;

    Ok(account_devices_json(
        registry
            .as_ref()
            .map(|r| r.devices.as_slice())
            .unwrap_or(&[]),
        &session.device_id,
    ))
}

/// Serialize an authorized-device list for the UI, one row per device: entries that are
/// the same device signed in again (same key and name, see
/// `device_registry::group_same_devices`) share a row, so a restore followed by a new
/// join does not list the device twice. `connection_count` says how many entries the row
/// stands for. The row holding the current device is tagged `is_self` (the UI hides the
/// "remove" action on it — self-removal goes through `account_logout_ffi` instead) and
/// carries the current `device_id`; any other row carries its most recent one. Removing a
/// row by that id removes the whole group (`account_sync_engine::remove_device`). Shared
/// by the refresh and remove FFIs.
fn account_devices_json(
    devices: &[crate::crypto::device_registry::DeviceEntry],
    self_device_id: &str,
) -> String {
    let list: Vec<serde_json::Value> = crate::crypto::device_registry::group_same_devices(devices)
        .iter()
        .map(|group| {
            let current = group.iter().find(|d| d.device_id == self_device_id);
            let shown = current.or(group.last()).expect("groups are never empty");
            serde_json::json!({
                "device_id": shown.device_id,
                "name": shown.name,
                "is_self": current.is_some(),
                "connection_count": group.len(),
            })
        })
        .collect();
    serde_json::json!({ "devices": list }).to_string()
}

/// Remove another device, with all its earlier enrollments, from the account's signed
/// registry (soft revocation): shrink the registry, bump its seq, re-sign, and publish, so
/// every other device stops applying the removed device's lanes (H3). Returns the
/// refreshed device list JSON.
///
/// Refuses to remove THIS device, or a group of entries that holds it: dropping the
/// current device from its own registry would strip its lanes while leaving it signed in
/// — a footgun. Leaving the account on this device is `account_logout_ffi` instead.
///
/// This is a soft, not cryptographic, removal — the removed device keeps the trousseau
/// and can still read current content or re-add itself; a hard lockout needs key rotation
/// (deferred, ADR-042 section 13.5).
///
/// With `keep_its_data`, on account-sync builds, the removal runs a sync cycle first,
/// then pushes under this device's id what the removed device had sent
/// ([`account_sync_engine::remove_device_keeping_its_data`]): a failed sync fails the
/// removal, and the device stays in the account. Without it only the registry is
/// republished. That is the way out when the cycle cannot succeed, which the device
/// to remove can itself cause (a lane that does not open fails every cycle until its
/// device is out of the registry): what it brought and the other devices have not
/// read yet is then lost to them. A device that joined and has not restarted yet
/// gets `restart_required` instead of a removal that keeps nothing.
pub async fn account_remove_device_ffi(
    device_id: String,
    keep_its_data: bool,
) -> Result<String, String> {
    let db = db().ok_or("Database not initialized")?;
    let mut guard = ACCOUNT_SESSION.lock().await;
    let session = ensure_account_session(&mut guard).await?;

    if device_id == session.device_id {
        return Err("cannot remove the current device; use sign out instead".to_string());
    }

    let state = crate::services::account_sync_engine::DbSyncStateStore::new(db.clone());

    // With a merge engine, what the device brought to the account is first taken
    // over by this one: once the device is out of the registry its lanes are
    // ignored, and a device that had not read them yet would never get its books.
    #[cfg(feature = "account_sync")]
    if keep_its_data {
        // Before the restart that makes the tables replicated, this device has read
        // none of the account: removing a device now would lose it everything that
        // device brought. Refused under the reason `account_sync_now_ffi` reports
        // for the same state, so the screen can ask for the restart.
        if !crate::infrastructure::crsqlite_crr::crrs_present(db)
            .await
            .map_err(|e| e.to_string())?
        {
            return Err("restart_required".to_string());
        }
        use crate::services::account_sync_engine::{NoopCovers, remove_device_keeping_its_data};
        let engine = crate::services::crsqlite_engine::CrSqliteMergeEngine::new(db.clone());
        let log_failure = |e: crate::services::account_sync_engine::SyncError| {
            tracing::warn!(error = %e, "account_remove_device: the device stays in the account");
            e.to_string()
        };
        let removal = if let Some(covers_dir) = covers_dir() {
            date_own_covers(
                db,
                covers_dir,
                &session.bundle,
                &session.account_id,
                &session.device_id,
            )
            .await;
            let cover_source =
                crate::services::cover_sync::DbCoverSource::new(db.clone(), covers_dir.clone());
            let cover_sink =
                crate::services::cover_sync::FsCoverSink::new(db.clone(), covers_dir.clone());
            let removal = remove_device_keeping_its_data(
                &session.client,
                &engine,
                &session.bundle,
                &state,
                &session.account_id,
                &device_id,
                &session.device_id,
                &cover_source,
                &cover_sink,
            )
            .await
            .map_err(log_failure)?;
            // As after any cycle: best-effort, the worst case is one more push.
            if let Err(e) = cover_source.mark_pushed(&removal.sync.pushed_covers).await {
                tracing::warn!(error = %e, "failed to record pushed covers in dedup state; they will re-push next cycle");
            }
            removal
        } else {
            remove_device_keeping_its_data(
                &session.client,
                &engine,
                &session.bundle,
                &state,
                &session.account_id,
                &device_id,
                &session.device_id,
                &NoopCovers {},
                &NoopCovers {},
            )
            .await
            .map_err(log_failure)?
        };
        // As after any cycle that applied lanes (ADR-064), best-effort.
        if removal.sync.applied > 0
            && let Err(e) =
                crate::services::favorites_service::resolve_favorites_collection(db).await
        {
            tracing::warn!(error = ?e, "favorites merge after sync failed; next favorites access retries");
        }
        return Ok(account_devices_json(
            &removal.registry.devices,
            &session.device_id,
        ));
    }
    #[cfg(not(feature = "account_sync"))]
    let _ = keep_its_data;

    let updated = crate::services::account_sync_engine::remove_device(
        &session.client,
        &state,
        &session.bundle,
        &session.account_id,
        &device_id,
        &session.device_id,
    )
    .await
    .map_err(|e| e.to_string())?;

    Ok(account_devices_json(&updated.devices, &session.device_id))
}

/// Trigger a sync cycle for this account. The entrypoint the
/// automatic sync triggers and a manual refresh will share.
///
/// On account-sync builds it runs a full cycle through
/// [`account_sync_engine::refresh_then_sync`]: refresh + adopt the signed device
/// registry (H3) FIRST, then pull/apply and push the data lanes through the real
/// cr-sqlite merge engine over the library DB. Returns JSON `{synced, applied, pushed}`.
///
/// On default builds (no cr-sqlite linked) it still runs the real, available step —
/// refreshing the signed registry — and **deliberately does not fake a data
/// convergence**: the data leg is a no-op, reported honestly as
/// `{synced:false, reason:"data_engine_unavailable", devices}`.
/// Whether this build can actually converge data across devices, i.e. it was
/// compiled with the `account_sync` feature (a cr-sqlite merge engine is linked).
/// The Flutter auto-sync scheduler queries this once and stays fully inert on
/// default builds, where [`account_sync_now_ffi`]'s data leg is a no-op: no point
/// waking a periodic timer or hitting the network for a sync that cannot happen.
pub fn account_sync_capable_ffi() -> bool {
    cfg!(feature = "account_sync")
}

/// Log a failed sync cycle on its way out to the caller.
///
/// Auto-sync runs unattended every 15 minutes, so a cycle that only reports to its caller
/// fails invisibly: the log must show the failures, not just the `data sync complete` lines.
fn log_sync_failure(e: impl std::fmt::Display) -> String {
    tracing::warn!(error = %e, "account_sync_now: sync cycle failed");
    e.to_string()
}

pub async fn account_sync_now_ffi() -> Result<String, String> {
    let db = db().ok_or("Database not initialized")?;
    let mut guard = ACCOUNT_SESSION.lock().await;
    let session = ensure_account_session(&mut guard)
        .await
        .map_err(log_sync_failure)?;

    let state = crate::services::account_sync_engine::DbSyncStateStore::new(db.clone());

    #[cfg(feature = "account_sync")]
    {
        // CRR-ification is gated on enrollment + a restart. If this device enrolled
        // but has not restarted yet, the replicated tables are not CRRs and the merge
        // engine cannot run: report it honestly so the UI can prompt for a restart
        // rather than failing on a missing `crsql_*` function.
        if !crate::infrastructure::crsqlite_crr::crrs_present(db)
            .await
            .map_err(|e| e.to_string())?
        {
            return Ok(serde_json::json!({
                "synced": false,
                "reason": "restart_required",
            })
            .to_string());
        }

        // The merge engine shares the app's single cr-sqlite connection (the pool is
        // pinned to one connection on account-sync builds, see `db::init_db_account_sync`).
        let engine = crate::services::crsqlite_engine::CrSqliteMergeEngine::new(db.clone());
        // Custom cover bytes ride their own lanes (ADR-046): cr-sqlite syncs the
        // cover_url row but not the file. The covers directory is registered in
        // `init_backend`; without it (server binary) covers are not transported.
        let stats = if let Some(covers_dir) = covers_dir() {
            date_own_covers(
                db,
                covers_dir,
                &session.bundle,
                &session.account_id,
                &session.device_id,
            )
            .await;
            let cover_source =
                crate::services::cover_sync::DbCoverSource::new(db.clone(), covers_dir.clone());
            let cover_sink =
                crate::services::cover_sync::FsCoverSink::new(db.clone(), covers_dir.clone());
            let stats = crate::services::account_sync_engine::refresh_then_sync_with_covers(
                &session.client,
                &engine,
                &session.bundle,
                &state,
                &session.account_id,
                &session.device_id,
                &cover_source,
                &cover_sink,
            )
            .await
            .map_err(log_sync_failure)?;
            // Record the covers we pushed in the local dedup state, now that the
            // whole cycle succeeded (ADR-046): the next sync skips them while their
            // file mtime is unchanged, so periodic auto-sync does not re-encode and
            // re-upload every cover each cycle. Best-effort: the data already
            // converged on the hub, so a local bookkeeping write failure must NOT
            // surface the cycle as failed; the worst case is re-pushing those
            // covers next cycle (idempotent).
            if let Err(e) = cover_source.mark_pushed(&stats.pushed_covers).await {
                tracing::warn!(error = %e, "failed to record pushed covers in dedup state; they will re-push next cycle");
            }
            stats
        } else {
            crate::services::account_sync_engine::refresh_then_sync(
                &session.client,
                &engine,
                &session.bundle,
                &state,
                &session.account_id,
                &session.device_id,
            )
            .await
            .map_err(log_sync_failure)?
        };
        tracing::info!(
            applied = stats.applied,
            pushed = stats.pushed,
            failed = stats.failed,
            "account_sync_now: data sync complete"
        );
        // Favorites uniqueness (ADR-064): another device's lane may have
        // brought in a second `source = 'favorites'` collection; merge to
        // the canonical one (keep-oldest) now that the cycle applied.
        // Best-effort: the resolve path re-runs the same idempotent merge
        // on the next favorites read/write, so a failure here must not
        // surface the sync cycle as failed.
        if stats.applied > 0
            && let Err(e) =
                crate::services::favorites_service::resolve_favorites_collection(db).await
        {
            tracing::warn!(error = ?e, "favorites merge after sync failed; next favorites access retries");
        }
        Ok(serde_json::json!({
            "synced": true,
            "applied": stats.applied,
            "pushed": stats.pushed,
            // Lanes pulled but not merged, skipped so one unappliable entity cannot
            // freeze the account's whole sync (ADR-056). Reported rather than hidden:
            // the cycle converged for everything else, but these entities are still
            // behind on this device.
            "failed": stats.failed,
        })
        .to_string())
    }

    #[cfg(not(feature = "account_sync"))]
    {
        // Real step: refresh + adopt the signed registry (anti-rollback). This is the
        // H3 prerequisite `refresh_then_sync` runs before any data sync.
        let registry = crate::services::account_sync_engine::refresh_authorized_devices(
            &session.client,
            &state,
            &session.account_id,
            &session.bundle,
        )
        .await
        .map_err(log_sync_failure)?;
        let device_count = registry.map(|r| r.devices.len()).unwrap_or(0);

        // No cr-sqlite merge engine in this binary: skip the data leg honestly rather
        // than simulate a convergence that did not happen.
        tracing::info!(
            device_count,
            "account_sync_now: refreshed authorized devices; data sync skipped (merge engine unavailable in this build)"
        );
        Ok(serde_json::json!({
            "synced": false,
            "reason": "data_engine_unavailable",
            "devices": device_count,
        })
        .to_string())
    }
}

/// App-lifecycle shutdown hook. Deliberately does nothing to the database.
///
/// This used to run `crsql_finalize()` on the live pool, which is the one thing it
/// must never do. `crsql_finalize` is only valid on a connection that will not be
/// used again (see `crsqlite_crr::finalize`), and this hook cannot promise that:
/// Flutter calls it on `AppLifecycleState.detached`, and on Android `detached`
/// does not mean the process is dying. The activity can be destroyed while the
/// process, the Flutter engine and the Rust pool all survive; the user reopens the
/// app onto the same connection, and from then on every account-sync merge fails
/// with `Failed to update CRR table information` until the process is really
/// killed. That is what wedged a production device (ADR-056).
///
/// Nothing was lost by removing it. The finalize protected no close: the pool is
/// never closed on this path, and a process that is genuinely ending does not run
/// destructors for the statics holding it. The two places that DO retire a
/// connection pair finalize with a close themselves
/// (`crsqlite_crr::finalize_and_close`, and the server binary's exit path).
///
/// The entry point is kept, and Flutter keeps calling it, so the seam exists if a
/// real backend teardown is ever built. That is a bigger change than it looks:
/// closing the pool would also have to stop the embedded HTTP server, the relay
/// poller, the WS nudge listener, the operation processor and the oplog pruner,
/// each of which holds its own clone of the connection.
pub async fn shutdown_backend_ffi() -> Result<String, String> {
    Ok("OK".to_string())
}

/// Sign out of the account on this device: drop the in-RAM session and delete the encrypted
/// `account_session` row. Does not revoke the device server-side (that is a registry edit
/// from another device). Idempotent.
pub async fn account_logout_ffi() -> Result<String, String> {
    let db = db().ok_or("Database not initialized")?;
    sign_out(db, &ACCOUNT_SESSION, &PENDING_PAIRING_DEVICE_ID).await?;
    Ok("Signed out".to_string())
}

/// The sign-out itself, with the session slot, the pending pairing id and the database as
/// parameters so a test can hold the lock the way an exchange in progress does.
///
/// The lock comes first and is held to the end. An exchange in progress holds it while it
/// writes its cursors, so none can land after the reset below: sign-out waits for the
/// exchange (up to 15 s per hub call), it never overtakes it. It waits the same way for the
/// requests being served, which read the tables torn down here.
async fn sign_out(
    db: &sea_orm::DatabaseConnection,
    slot: &AccountSlot,
    pending_pairing: &tokio::sync::Mutex<Option<String>>,
) -> Result<(), String> {
    let mut account = slot.closing().await;

    // Demote the replicated tables from CRRs back to plain tables so the database is
    // no longer locked to cr-sqlite builds (writable by any build), reversing the
    // enrollment lock-in. Done before clearing the session row so the invariant
    // "CRRs present OR account_session row == sync mode" never leaves CRRs behind
    // without a session to explain them. Best-effort: a failure must not block sign-out.
    #[cfg(feature = "account_sync")]
    if let Err(e) = crate::infrastructure::crsqlite_crr::teardown_crrs(db).await {
        tracing::warn!("crsql teardown on logout failed: {e}");
    }

    crate::services::account_session_service::clear(db)
        .await
        .map_err(|e| e.to_string())?;
    account.close();
    *pending_pairing.lock().await = None;
    Ok(())
}

/// What the serving side of the local exchange tells the E2EE endpoint.
pub(crate) enum AccountLan {
    /// The sealed answer, sent with a 200. Only a build with the merge engine produces one.
    #[cfg_attr(not(feature = "account_sync"), allow(dead_code))]
    Answer(Box<crate::crypto::envelope::EncryptedEnvelope>),
    /// Too many requests, or this device cannot take a request to pull while it runs an
    /// exchange of its own, or its session is being taken away: the requester
    /// asks again after a random delay (ADR-075, "Before PR 2", point 2).
    Busy,
    /// Not for this device to serve: the reply of any unknown sender.
    Refused(crate::crypto::errors::CryptoError),
}

/// The serving side of the local exchange for the process: [`serve_account_lan`] on the
/// running session.
///
/// `source` is the address the request came from, when the server knows it: each address
/// has its own count, taken before the one all the network shares.
pub(crate) async fn account_lan_serve<N: crate::services::crypto_service::NonceStore>(
    db: &DatabaseConnection,
    crypto: &crate::services::crypto_service::CryptoService<N>,
    input: crate::services::account_lan_service::LanInput<'_>,
    source: Option<std::net::IpAddr>,
) -> AccountLan {
    use crate::services::account_lan_exchange::Deliver;
    use crate::services::account_lan_http::HttpDeliver;

    if let Some(ip) = source
        && !crate::services::account_lan_service::LAN_SOURCE_GATE
            .allow(ip, std::time::Instant::now())
    {
        return AccountLan::Busy;
    }
    let gate = &*crate::services::account_lan_service::LAN_GATE;
    let covers_dir = covers_dir().map(|dir| dir.as_path());
    // The view of the network is read once a request is in, and used only if that request
    // asks this device to pull.
    let on_network = crate::services::mdns::peers_on_network();
    let deliver_to = |device: &crate::services::account_lan_http::SeenDevice| {
        Ok(Box::new(HttpDeliver::new(&device.url)?) as Box<dyn Deliver>)
    };
    let automatic_deliver_to = |device: &crate::services::account_lan_http::SeenDevice| {
        Ok(Box::new(HttpDeliver::automatic(&device.url)?) as Box<dyn Deliver>)
    };
    let road = LanRoad {
        on_network: &on_network,
        deliver_to: &deliver_to,
        automatic_deliver_to: &automatic_deliver_to,
    };
    serve_account_lan_on(
        db,
        &ACCOUNT_SESSION,
        gate,
        covers_dir,
        crypto,
        input,
        Some(&road),
    )
    .await
}

/// Answer an account device that asks for the lanes this device authored (ADR-075 D3).
///
/// Lanes are served without the session lock, so a sync cycle or an exchange of this device
/// does not turn its peers away (phase 2). A page reads `db_version` before it is built: a
/// row written meanwhile comes back at the next exchange. A request to pull does write
/// cursors and takes the session lock, with `try_lock`, never awaited: two devices that ask
/// each other together would wait out the timeout. It is answered `Busy` when taken.
///
/// Phase 1 serves only a device whose session is open in RAM (D5): the trousseau is not
/// restored from disk for a request, which would let any sender on the network make this
/// device run Argon2id (64 MiB) before it knew who asked. Then it answers `Refused`, the
/// reply of an unknown sender.
#[cfg(all(test, feature = "account_sync"))]
async fn serve_account_lan<N: crate::services::crypto_service::NonceStore>(
    db: &DatabaseConnection,
    slot: &AccountSlot,
    gate: &crate::services::account_lan_service::RateLimiter,
    covers_dir: Option<&std::path::Path>,
    crypto: &crate::services::crypto_service::CryptoService<N>,
    input: crate::services::account_lan_service::LanInput<'_>,
) -> AccountLan {
    serve_account_lan_on(db, slot, gate, covers_dir, crypto, input, None).await
}

/// What a device needs to pull from a peer when one asks it to: its view of the network and
/// how to carry a request to a device seen on it.
///
/// `DeliverTo` is invariant in its lifetime (the closure's return type), so the road keeps
/// the lifetime of the carrying apart from the one of the borrow.
#[cfg_attr(not(feature = "account_sync"), allow(dead_code))]
pub(crate) struct LanRoad<'a, 'd> {
    on_network: &'a [crate::services::mdns::DiscoveredPeer],
    deliver_to: &'a DeliverTo<'d>,
    /// The carrying of a pull asked by an automatic exchange: short waits.
    automatic_deliver_to: &'a DeliverTo<'d>,
}

/// [`serve_account_lan`], with the road to pull back when a peer asks for it. Without one
/// (`None`) the device answers that it cannot pull.
async fn serve_account_lan_on<N: crate::services::crypto_service::NonceStore>(
    db: &DatabaseConnection,
    slot: &AccountSlot,
    gate: &crate::services::account_lan_service::RateLimiter,
    covers_dir: Option<&std::path::Path>,
    crypto: &crate::services::crypto_service::CryptoService<N>,
    input: crate::services::account_lan_service::LanInput<'_>,
    road: Option<&LanRoad<'_, '_>>,
) -> AccountLan {
    // Before the locks and before the registry: naming the sender costs both, and nobody
    // is authenticated yet.
    if !gate.allow(
        crate::services::account_lan_service::GATE_KEY,
        std::time::Instant::now(),
    ) {
        return AccountLan::Busy;
    }
    // Not awaited: a sign-out or a restore waiting for the write side goes first.
    let Ok(serving) = slot.serving.try_read() else {
        return AccountLan::Busy;
    };
    let Some(open) = serving.as_ref() else {
        return AccountLan::Refused(crate::crypto::errors::CryptoError::UnknownSender);
    };

    #[cfg(feature = "account_sync")]
    {
        use crate::services::account_lan_service::{
            LAN_RATE, LanCovers, LanOutcome, LanServer, NoCovers, NoPullBack, PullBack, handle,
        };

        let engine = crate::services::crsqlite_engine::CrSqliteMergeEngine::new(db.clone());
        let state = crate::services::account_sync_engine::DbSyncStateStore::new(db.clone());
        // Custom covers are files: without the covers directory (the server binary) there
        // are none to serve.
        let db_covers = covers_dir.map(|dir| {
            crate::services::cover_sync::DbLanCovers::new(db.clone(), dir.to_path_buf())
        });
        let dating = covers_dir
            .zip(db_covers.as_ref())
            .map(|(dir, inner)| DatingCovers {
                inner,
                db,
                covers_dir: dir,
                bundle: &open.bundle,
                account_id: &open.account_id,
                device_id: &open.device_id,
            });
        let covers: &dyn LanCovers = match &dating {
            Some(covers) => covers,
            None => &NoCovers,
        };
        let pull = road.map(|road| PullFromPeer {
            db,
            session: &slot.session,
            on_network: road.on_network,
            covers_dir,
            crypto,
            deliver_to: road.deliver_to,
            automatic_deliver_to: road.automatic_deliver_to,
        });
        let pull_back: &dyn PullBack = match &pull {
            Some(pull) => pull,
            None => &NoPullBack {},
        };
        let server = LanServer {
            engine: &engine,
            state: &state,
            bundle: &open.bundle,
            account_id: &open.account_id,
            device_id: &open.device_id,
            covers,
            pull_back,
        };
        match handle(&server, crypto, &LAN_RATE, std::time::Instant::now(), input).await {
            LanOutcome::Answer(envelope) => AccountLan::Answer(envelope),
            LanOutcome::Refused(e) => AccountLan::Refused(e),
            LanOutcome::Busy => AccountLan::Busy,
        }
    }

    // No merge engine in this binary: there is nothing to serve.
    #[cfg(not(feature = "account_sync"))]
    {
        let _ = (db, open, covers_dir, crypto, input, road);
        AccountLan::Refused(crate::crypto::errors::CryptoError::UnknownSender)
    }
}

/// The signed device registry this device holds, with no call to the hub.
async fn lan_registry(
    db: &DatabaseConnection,
    session: &AccountSession,
) -> Result<Option<crate::crypto::device_registry::DeviceRegistry>, String> {
    let state = crate::services::account_sync_engine::DbSyncStateStore::new(db.clone());
    crate::services::account_sync_engine::local_registry_copy(
        &state,
        &session.account_id,
        &session.bundle,
    )
    .await
    .map(|found| found.map(|(registry, _)| registry))
    .map_err(|e| e.to_string())
}

/// The other devices of the account that announce themselves on the local network now.
///
/// JSON `{"devices":[{"device_id","name"}]}`, empty when the registry is not held yet. The
/// address of each stays inside: the app picks a device by its id (ADR-075, D5).
pub async fn account_lan_devices_ffi() -> Result<String, String> {
    let db = db().ok_or("Database not initialized")?;
    let mut guard = ACCOUNT_SESSION.lock().await;
    let session = ensure_account_session(&mut guard).await?;
    let seen = lan_devices_seen(db, session, &crate::services::mdns::peers_on_network()).await?;
    let devices: Vec<_> = seen
        .iter()
        .map(|d| serde_json::json!({ "device_id": d.device_id, "name": d.name }))
        .collect();
    Ok(serde_json::json!({ "devices": devices }).to_string())
}

async fn lan_devices_seen(
    db: &DatabaseConnection,
    session: &AccountSession,
    on_network: &[crate::services::mdns::DiscoveredPeer],
) -> Result<Vec<crate::services::account_lan_http::SeenDevice>, String> {
    Ok(match lan_registry(db, session).await? {
        Some(registry) => crate::services::account_lan_http::devices_seen(
            &registry,
            &session.device_id,
            on_network,
        ),
        None => Vec::new(),
    })
}

/// Pull from another device of the account, over the local network, what it authored
/// (ADR-075, D1 to D3). One direction: this device asks, the other answers.
///
/// The session lock is held from the start to the end, as the hub cycle holds it: the
/// cursors written at the end cannot interleave with a sign-out. Meanwhile this device still
/// serves its lanes, and turns away a request to pull.
///
/// JSON `{"synced":true,"applied","covers","failed","registry_adopted","restarted"}`, or
/// `{"synced":false,"reason"}` for `restart_required`, `peer_not_seen`, `peer_busy` (the peer
/// turned every try away: past its rate limit, or signing out), `signed_out` and
/// `data_engine_unavailable`: states the UI explains, not failures.
pub async fn account_lan_sync_ffi(peer_device_id: String) -> Result<String, String> {
    #[cfg(feature = "account_sync")]
    {
        use crate::services::account_lan_exchange::Deliver;
        use crate::services::account_lan_http::HttpDeliver;

        let db = db().ok_or("Database not initialized")?;
        let covers_dir = covers_dir().map(|dir| dir.as_path());
        let crypto = lan_crypto(db)?;
        let mut guard = ACCOUNT_SESSION.lock().await;
        let session = ensure_account_session(&mut guard)
            .await
            .map_err(log_sync_failure)?;
        lan_sync(
            db,
            session,
            &crate::services::mdns::peers_on_network(),
            covers_dir,
            &crypto,
            &|device| Ok(Box::new(HttpDeliver::new(&device.url)?) as Box<dyn Deliver>),
            &peer_device_id,
        )
        .await
    }

    #[cfg(not(feature = "account_sync"))]
    {
        let _ = peer_device_id;
        Ok(serde_json::json!({
            "synced": false,
            "reason": "data_engine_unavailable",
        })
        .to_string())
    }
}

/// A tap on "Sync with the device next to me": pull from the device, then ask it to pull
/// from this one, and say whether it did (ADR-075, D5).
///
/// JSON as [`account_lan_sync_ffi`] for this device's own pull, plus `"peer"` and
/// `"all_up_to_date"` once it completed: `"peer":{"pulled":true}` when the other device
/// confirmed its own pull, so `"all_up_to_date":true`; `"peer":{"pulled":false,"reason"}`
/// when it answered busy (`busy`), could not (`peer_not_seen`, `restart_required`, ...), was
/// asked too often (`rate_limited`), pulled but had lanes it could not merge
/// (`lanes_failed`) or did not answer (`no_answer`). Then only this device
/// is up to date, and the other one's screen offers the pull in its turn.
pub async fn account_lan_sync_both_ffi(peer_device_id: String) -> Result<String, String> {
    #[cfg(feature = "account_sync")]
    {
        use crate::services::account_lan_exchange::Deliver;
        use crate::services::account_lan_http::HttpDeliver;

        let db = db().ok_or("Database not initialized")?;
        let covers_dir = covers_dir().map(|dir| dir.as_path());
        let crypto = lan_crypto(db)?;
        {
            // Open the session if it is not (restored from disk), then let go of it.
            let mut guard = ACCOUNT_SESSION.lock().await;
            ensure_account_session(&mut guard)
                .await
                .map_err(log_sync_failure)?;
        }
        lan_sync_both(
            db,
            &ACCOUNT_SESSION,
            &crate::services::mdns::peers_on_network(),
            covers_dir,
            &crypto,
            &|device| Ok(Box::new(HttpDeliver::new(&device.url)?) as Box<dyn Deliver>),
            &|device| Ok(Box::new(HttpDeliver::for_pull(&device.url)?) as Box<dyn Deliver>),
            &peer_device_id,
            ExchangeKind::Tap,
        )
        .await
    }

    #[cfg(not(feature = "account_sync"))]
    {
        let _ = peer_device_id;
        Ok(serde_json::json!({
            "synced": false,
            "reason": "data_engine_unavailable",
        })
        .to_string())
    }
}

/// An exchange the app starts by itself (ADR-075, phase 2): when a device of the account
/// appears on the network, at launch, on resume, and on a timer. `ask_peer` also asks the
/// other device to pull, as a tap does; the periodic run leaves it false.
///
/// It gives way: skipped when the session is taken, one try per request, short timeouts, so
/// a silent peer is given up on quickly. The timeouts bound each request, not the whole
/// exchange: during a large catch-up a tap or a sign-out waits for its end.
///
/// JSON as [`account_lan_sync_both_ffi`] with `ask_peer`, as [`account_lan_sync_ffi`]
/// without, plus the reason `session_busy`: try again a little later. A device that does
/// not answer is an error: leave it alone until it is announced again or the next run.
///
/// An exchange stopped after it wrote something is not an error: `{"synced":false,"reason",
/// "applied","covers"}`, with `peer_busy` or `interrupted` (leave the device alone, as for
/// an error). Reload what is on screen.
pub async fn account_lan_auto_sync_ffi(
    peer_device_id: String,
    ask_peer: bool,
) -> Result<String, String> {
    #[cfg(feature = "account_sync")]
    {
        use crate::services::account_lan_exchange::Deliver;
        use crate::services::account_lan_http::HttpDeliver;

        let db = db().ok_or("Database not initialized")?;
        let covers_dir = covers_dir().map(|dir| dir.as_path());
        let crypto = lan_crypto(db)?;
        {
            // Open the session if it is not (restored from disk), then let go of it.
            let Ok(mut guard) = ACCOUNT_SESSION.try_lock() else {
                return Ok(LanSync::NotSynced("session_busy").into_json());
            };
            ensure_account_session(&mut guard)
                .await
                .map_err(log_sync_failure)?;
        }
        lan_sync_both(
            db,
            &ACCOUNT_SESSION,
            &crate::services::mdns::peers_on_network(),
            covers_dir,
            &crypto,
            &|device| Ok(Box::new(HttpDeliver::automatic(&device.url)?) as Box<dyn Deliver>),
            &|device| {
                Ok(Box::new(HttpDeliver::for_automatic_pull(&device.url)?) as Box<dyn Deliver>)
            },
            &peer_device_id,
            ExchangeKind::Automatic { ask_peer },
        )
        .await
    }

    #[cfg(not(feature = "account_sync"))]
    {
        let _ = (peer_device_id, ask_peer);
        Ok(serde_json::json!({
            "synced": false,
            "reason": "data_engine_unavailable",
        })
        .to_string())
    }
}

/// This device's keys with the replay store of the database, for the envelopes of an exchange.
#[cfg(feature = "account_sync")]
fn lan_crypto(
    db: &DatabaseConnection,
) -> Result<
    crate::services::crypto_service::CryptoService<
        crate::infrastructure::nonce_store::SqliteNonceStore,
    >,
    String,
> {
    let identity = IDENTITY_SERVICE
        .get()
        .ok_or("Identity not initialized")?
        .identity()?;
    let (signing, x25519) = identity.export_secret_bytes();
    Ok(crate::services::crypto_service::CryptoService::new(
        crate::crypto::identity::NodeIdentity::from_bytes(&signing, &x25519),
        crate::infrastructure::nonce_store::SqliteNonceStore::new(db.clone()),
    ))
}

/// How [`lan_sync`] gets the carrying to a device: HTTP in the app, the serving side in the
/// same process in the tests.
type DeliverTo<'a> = dyn Fn(
        &crate::services::account_lan_http::SeenDevice,
    ) -> Result<
        Box<dyn crate::services::account_lan_exchange::Deliver + 'a>,
        crate::services::account_sync_engine::SyncError,
    > + Sync
    + 'a;

/// What one pull from a peer came to.
#[cfg(feature = "account_sync")]
enum LanSync {
    /// The exchange completed: the JSON object the app reads (`"synced":true` and the counts).
    Synced(serde_json::Value),
    /// A state the UI explains, not a failure (`restart_required`, `peer_not_seen`,
    /// `peer_busy`).
    NotSynced(&'static str),
    /// The exchange stopped after it had written something.
    Cut {
        /// `peer_busy` or `interrupted`.
        reason: &'static str,
        applied: usize,
        covers: usize,
        /// The failure that stopped it; `None` for a busy peer.
        error: Option<String>,
    },
}

#[cfg(feature = "account_sync")]
impl LanSync {
    /// A cut exchange as the tap has always reported it: a failure is an error. Only an
    /// automatic exchange, which nobody watches, turns it into counts.
    fn or_error(self) -> Result<Self, String> {
        match self {
            LanSync::Cut {
                error: Some(error), ..
            } => Err(error),
            other => Ok(other),
        }
    }

    fn into_json(self) -> String {
        match self {
            LanSync::Cut {
                reason,
                applied,
                covers,
                ..
            } => serde_json::json!({
                "synced": false,
                "reason": reason,
                "applied": applied,
                "covers": covers,
            })
            .to_string(),
            LanSync::Synced(report) => report.to_string(),
            LanSync::NotSynced(reason) => {
                serde_json::json!({ "synced": false, "reason": reason }).to_string()
            }
        }
    }
}

/// The device `peer_device_id` as the registry and the network agree on it, with its keys:
/// `None` when the network does not show it now.
#[cfg(feature = "account_sync")]
async fn lan_peer(
    db: &DatabaseConnection,
    session: &AccountSession,
    on_network: &[crate::services::mdns::DiscoveredPeer],
    peer_device_id: &str,
) -> Result<
    Option<(
        crate::services::account_lan_http::SeenDevice,
        crate::services::crypto_service::PeerInfo,
    )>,
    String,
> {
    let registry = lan_registry(db, session)
        .await?
        .ok_or_else(|| log_sync_failure("no device registry: nobody is authorized"))?;
    let seen =
        crate::services::account_lan_http::devices_seen(&registry, &session.device_id, on_network);
    // A list drawn before the device joined again may still hold its older id.
    let peer_device_id = registry
        .current_id_of(peer_device_id)
        .unwrap_or(peer_device_id);
    let Some(device) = seen.into_iter().find(|d| d.device_id == peer_device_id) else {
        return Ok(None);
    };
    let peer = registry
        .device(peer_device_id)
        .and_then(crate::services::account_lan_service::peer_info_of)
        .ok_or_else(|| log_sync_failure("the peer's key is not valid"))?;
    Ok(Some((device, peer)))
}

/// The exchange with `peer_device_id`, on a session the caller holds. `deliver_to` carries
/// the requests to a device the registry and the network agree on: HTTP in the app, the
/// serving side in the same process in the tests.
///
/// This is one direction of the exchange and it never asks the peer for anything in turn:
/// the pull a peer's request sets off comes through here too.
#[cfg(feature = "account_sync")]
#[allow(clippy::too_many_arguments)]
async fn lan_sync_report<'a, N: crate::services::crypto_service::NonceStore>(
    db: &DatabaseConnection,
    session: &AccountSession,
    on_network: &[crate::services::mdns::DiscoveredPeer],
    covers_dir: Option<&std::path::Path>,
    crypto: &crate::services::crypto_service::CryptoService<N>,
    deliver_to: &DeliverTo<'a>,
    peer_device_id: &str,
    retry: crate::services::account_lan_exchange::RetryPolicy,
) -> Result<LanSync, String> {
    use crate::services::account_lan_exchange::{LanExchange, LanExchangeStats, SealedTransport};
    use crate::services::account_lan_service::{LanCovers, NoCovers};
    use crate::services::account_sync_engine::{CoverSink, NoopCovers};

    // The tables are not CRRs until the restart that follows enrollment: say so, as the hub
    // cycle does, rather than failing on a missing `crsql_*` function.
    if !crate::infrastructure::crsqlite_crr::crrs_present(db)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(LanSync::NotSynced("restart_required"));
    }

    let Some((device, peer)) = lan_peer(db, session, on_network, peer_device_id).await? else {
        return Ok(LanSync::NotSynced("peer_not_seen"));
    };
    let deliver = deliver_to(&device).map_err(log_sync_failure)?;
    let transport = SealedTransport::new(crypto, peer, deliver.as_ref());

    let engine = crate::services::crsqlite_engine::CrSqliteMergeEngine::new(db.clone());
    let state = crate::services::account_sync_engine::DbSyncStateStore::new(db.clone());
    // Custom covers are files: without the covers directory (the server binary) there are
    // none to take or to give.
    if let Some(dir) = covers_dir {
        date_own_covers(
            db,
            dir,
            &session.bundle,
            &session.account_id,
            &session.device_id,
        )
        .await;
    }
    let fs_sink = covers_dir
        .map(|dir| crate::services::cover_sync::FsCoverSink::new(db.clone(), dir.to_path_buf()));
    let own_covers = covers_dir
        .map(|dir| crate::services::cover_sync::DbLanCovers::new(db.clone(), dir.to_path_buf()));
    let noop = NoopCovers {};
    let sink: &dyn CoverSink = match &fs_sink {
        Some(sink) => sink,
        None => &noop,
    };
    let own: &dyn LanCovers = match &own_covers {
        Some(covers) => covers,
        None => &NoCovers,
    };

    let mut stats = LanExchangeStats::default();
    let outcome = LanExchange {
        engine: &engine,
        state: &state,
        bundle: &session.bundle,
        account_id: &session.account_id,
        device_id: &session.device_id,
        cover_sink: sink,
        own_covers: own,
        retry,
    }
    .exchange_into(&transport, peer_device_id, &mut stats)
    .await;

    let applied = stats.rows_applied + stats.retried_applied;
    tracing::info!(
        applied,
        covers = stats.covers_applied,
        failed = stats.failed,
        complete = outcome.is_ok(),
        "account_lan_sync: exchange over"
    );
    // The hub cycle merges a second favorites collection a lane may have brought in; so
    // does this road, with the same idempotent merge.
    if applied > 0
        && let Err(e) = crate::services::favorites_service::resolve_favorites_collection(db).await
    {
        tracing::warn!(error = ?e, "favorites merge after sync failed; next favorites access retries");
    }
    if let Err(e) = outcome {
        // The peer is past its rate limit or letting go of its session. Not a failure: the
        // person taps again.
        let (reason, error) = match e {
            crate::services::account_sync_engine::SyncError::PeerBusy => ("peer_busy", None),
            e => ("interrupted", Some(log_sync_failure(e))),
        };
        if applied == 0 && stats.covers_applied == 0 {
            return match error {
                Some(error) => Err(error),
                None => Ok(LanSync::NotSynced(reason)),
            };
        }
        return Ok(LanSync::Cut {
            reason,
            applied,
            covers: stats.covers_applied,
            error,
        });
    }
    Ok(LanSync::Synced(serde_json::json!({
        "synced": true,
        "applied": applied,
        "covers": stats.covers_applied,
        "failed": stats.failed,
        "registry_adopted": stats.registry_adopted,
        "restarted": stats.restarted,
    })))
}

/// [`lan_sync_report`] as the JSON the app reads.
#[cfg(feature = "account_sync")]
async fn lan_sync<'a, N: crate::services::crypto_service::NonceStore>(
    db: &DatabaseConnection,
    session: &AccountSession,
    on_network: &[crate::services::mdns::DiscoveredPeer],
    covers_dir: Option<&std::path::Path>,
    crypto: &crate::services::crypto_service::CryptoService<N>,
    deliver_to: &DeliverTo<'a>,
    peer_device_id: &str,
) -> Result<String, String> {
    lan_sync_report(
        db,
        session,
        on_network,
        covers_dir,
        crypto,
        deliver_to,
        peer_device_id,
        retry_policy(false),
    )
    .await
    .and_then(LanSync::or_error)
    .map(LanSync::into_json)
}

/// What a device does when a peer asks it to pull: the one-direction exchange it would run
/// if its person had tapped, on the session, taken for the time of the pull.
#[cfg(feature = "account_sync")]
struct PullFromPeer<'a, 'd, N: crate::services::crypto_service::NonceStore> {
    db: &'a DatabaseConnection,
    session: &'a tokio::sync::Mutex<Option<AccountSession>>,
    on_network: &'a [crate::services::mdns::DiscoveredPeer],
    covers_dir: Option<&'a std::path::Path>,
    crypto: &'a crate::services::crypto_service::CryptoService<N>,
    deliver_to: &'a DeliverTo<'d>,
    automatic_deliver_to: &'a DeliverTo<'d>,
}

#[cfg(feature = "account_sync")]
#[async_trait::async_trait]
impl<N: crate::services::crypto_service::NonceStore> crate::services::account_lan_service::PullBack
    for PullFromPeer<'_, '_, N>
{
    fn begin(&self) -> Option<Box<dyn crate::services::account_lan_service::PendingPull + '_>> {
        let guard = self.session.try_lock().ok()?;
        Some(Box::new(PullWithSession { from: self, guard }))
    }
}

/// A pull that holds the session it needs.
#[cfg(feature = "account_sync")]
struct PullWithSession<'p, 'a, 'd, N: crate::services::crypto_service::NonceStore> {
    from: &'p PullFromPeer<'a, 'd, N>,
    guard: tokio::sync::MutexGuard<'a, Option<AccountSession>>,
}

#[cfg(feature = "account_sync")]
#[async_trait::async_trait]
impl<N: crate::services::crypto_service::NonceStore>
    crate::services::account_lan_service::PendingPull for PullWithSession<'_, '_, '_, N>
{
    async fn pull_from(&self, peer_device_id: &str, automatic: bool) -> Result<(), String> {
        let Some(session) = self.guard.as_ref() else {
            return Err("signed_out".to_string());
        };
        let from = self.from;
        match lan_sync_report(
            from.db,
            session,
            from.on_network,
            from.covers_dir,
            from.crypto,
            if automatic {
                from.automatic_deliver_to
            } else {
                from.deliver_to
            },
            peer_device_id,
            retry_policy(automatic),
        )
        .await
        {
            Ok(LanSync::Synced(report)) => {
                // Nobody tapped here: tell the app, which shows the exchange and reloads.
                crate::services::account_lan_events::bus().emit(
                    crate::services::account_lan_events::AccountLanPulled::from_report(
                        peer_device_id,
                        &report,
                        automatic,
                    ),
                );
                pull_answer(&report)
            }
            Ok(LanSync::NotSynced(reason)) => Err(reason.to_string()),
            Ok(LanSync::Cut {
                reason,
                applied,
                covers,
                error,
            }) => {
                // Rows were written here: the app reloads, complete or not.
                crate::services::account_lan_events::bus().emit(
                    crate::services::account_lan_events::AccountLanPulled::from_report(
                        peer_device_id,
                        &serde_json::json!({ "applied": applied, "covers": covers }),
                        automatic,
                    ),
                );
                Err(if error.is_some() { "failed" } else { reason }.to_string())
            }
            Err(_) => Err("failed".to_string()),
        }
    }
}

/// Whether an exchange report says every lane the peer served was merged: a lane the engine
/// refused is queued for retry, not lost, but the device is not up to date with the peer yet.
#[cfg(feature = "account_sync")]
fn nothing_failed(report: &serde_json::Value) -> bool {
    report["failed"].as_u64().unwrap_or(0) == 0
}

/// What this device answers the peer that asked it to pull, once its pull is over.
#[cfg(feature = "account_sync")]
fn pull_answer(report: &serde_json::Value) -> Result<(), String> {
    if nothing_failed(report) {
        Ok(())
    } else {
        Err("lanes_failed".to_string())
    }
}

/// Who set an exchange off, which says how much it may wait.
#[cfg(feature = "account_sync")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExchangeKind {
    /// The person tapped: it waits for the session, retries a busy peer and asks the peer
    /// to pull in turn.
    Tap,
    /// The app started it by itself (ADR-075, phase 2): it gives way to whatever holds the
    /// session and tries once. `ask_peer` is false for the periodic run, which only pulls.
    Automatic { ask_peer: bool },
}

/// The tries of one request: the person who tapped is waiting for the result, an automatic
/// exchange comes back by itself.
#[cfg(feature = "account_sync")]
fn retry_policy(automatic: bool) -> crate::services::account_lan_exchange::RetryPolicy {
    let mut retry = crate::services::account_lan_exchange::RetryPolicy::default();
    if automatic {
        retry.attempts = 1;
    }
    retry
}

/// A tap: pull from the peer, then ask it to pull from this device (ADR-075, D5).
///
/// The session lock is held for the pull and let go BEFORE the peer is asked: the answer
/// comes after the peer's own pull, and a device that holds its lock meanwhile turns away
/// the peer's request to pull, as when both devices tap together. The request
/// to the peer is made only once this device's own pull completed, and only for the peer's
/// confirmation does the app say both are up to date.
///
/// An automatic exchange (`kind`) takes the lock only if it is free (`session_busy`
/// otherwise), and may stop after its own pull.
#[cfg(feature = "account_sync")]
#[allow(clippy::too_many_arguments)]
async fn lan_sync_both<'a, N: crate::services::crypto_service::NonceStore>(
    db: &DatabaseConnection,
    slot: &AccountSlot,
    on_network: &[crate::services::mdns::DiscoveredPeer],
    covers_dir: Option<&std::path::Path>,
    crypto: &crate::services::crypto_service::CryptoService<N>,
    pull_via: &DeliverTo<'a>,
    ask_via: &DeliverTo<'a>,
    peer_device_id: &str,
    kind: ExchangeKind,
) -> Result<String, String> {
    use crate::services::account_lan_exchange::{PeerPull, ask_to_pull};

    let automatic = kind != ExchangeKind::Tap;
    let (report, asked) = {
        let guard = if automatic {
            match slot.try_lock() {
                Ok(guard) => guard,
                Err(_) => return Ok(LanSync::NotSynced("session_busy").into_json()),
            }
        } else {
            slot.lock().await
        };
        // The session was opened a moment ago; a sign-out since leaves nothing to tap with.
        let Some(session) = guard.as_ref() else {
            return Ok(LanSync::NotSynced("signed_out").into_json());
        };
        let report = lan_sync_report(
            db,
            session,
            on_network,
            covers_dir,
            crypto,
            pull_via,
            peer_device_id,
            retry_policy(automatic),
        )
        .await?;
        let report = if automatic {
            report
        } else {
            report.or_error()?
        };
        if kind == (ExchangeKind::Automatic { ask_peer: false }) {
            return Ok(report.into_json());
        }
        // What the second half needs, read while the session is in hand.
        let asked = match report {
            LanSync::Synced(_) => lan_peer(db, session, on_network, peer_device_id).await?,
            LanSync::NotSynced(_) | LanSync::Cut { .. } => None,
        };
        (report, asked)
    };
    let (mut out, device, peer) = match (report, asked) {
        (LanSync::Synced(out), Some((device, peer))) => (out, device, peer),
        // The pull went through but the peer left the network since: nobody to ask.
        (LanSync::Synced(mut out), None) => {
            out["peer"] = serde_json::json!({ "pulled": false, "reason": "peer_not_seen" });
            out["all_up_to_date"] = serde_json::json!(false);
            return Ok(out.to_string());
        }
        // This device's own pull did not happen (restart needed, peer not seen): say so.
        (other, _) => return Ok(other.into_json()),
    };
    let outcome = match ask_via(&device) {
        Ok(deliver) => ask_to_pull(crypto, &peer, deliver.as_ref(), automatic).await,
        Err(e) => Err(e),
    };
    let reason = match outcome {
        Ok(PeerPull::Done) => None,
        Ok(PeerPull::Busy) => Some("busy".to_string()),
        Ok(PeerPull::RateLimited) => Some("rate_limited".to_string()),
        Ok(PeerPull::Unavailable(reason)) => Some(reason),
        Err(e) => {
            tracing::warn!(error = %e, "account_lan_sync: the peer did not confirm its pull");
            Some("no_answer".to_string())
        }
    };
    let pulled = reason.is_none();
    out["peer"] = serde_json::json!({ "pulled": pulled, "reason": reason });
    out["all_up_to_date"] = serde_json::json!(pulled && nothing_failed(&out));
    Ok(out.to_string())
}

/// Score a candidate passphrase locally for the signup strength meter. No network, no DB,
/// no logging (SECURITY_GUIDELINES F7: the check is 100% local). Returns JSON
/// `{score 0-4, length, acceptable, warning, suggestions}`; the UI gates the signup button
/// on `acceptable` (zxcvbn 4/4 AND length >= 12).
pub async fn account_check_passphrase_ffi(passphrase: String) -> Result<String, String> {
    let s = crate::services::account_signup_service::check_passphrase(&passphrase);
    Ok(serde_json::json!({
        "score": s.score,
        "length": s.length,
        "acceptable": s.acceptable,
        "warning": s.warning,
        "suggestions": s.suggestions,
    })
    .to_string())
}

/// Create a NEW account on this (first) device with a passphrase (Path A). Enforces the
/// strength floor, generates and double-wraps the trousseau, publishes the first signed
/// registry, persists the session, and returns the one-time BIP39 recovery phrase inside the
/// status JSON (`recovery_phrase`) for the UI to display ONCE. The phrase is never persisted
/// or logged; losing both passphrase and kit means permanent account loss (ADR-042 §8).
pub async fn account_signup_ffi(
    email: String,
    passphrase: String,
    device_name: String,
) -> Result<String, String> {
    let db = db().ok_or("Database not initialized")?;
    let lib = account_library_uuid()?;
    let device_id = crate::services::account_session_service::generate_device_id();
    let entry = account_device_entry(&device_id, &device_name)?;

    let mut client = crate::services::account_sync_client::AccountSyncClient::new()
        .map_err(|e| e.to_string())?;
    let pass = secrecy::SecretString::new(passphrase);
    let outcome =
        match crate::services::account_signup_service::signup(&mut client, &email, &pass, entry)
            .await
        {
            Ok(o) => o,
            // Stable, routable prefixes so the Flutter layer can recover instead of dead-ending:
            // a duplicate email should offer "sign in" (the user can join with their passphrase).
            Err(crate::services::account_signup_service::SignupError::AccountExists) => {
                return Err(format!(
                    "{}: an account already exists for this email",
                    crate::services::account_signup_service::E_ACCOUNT_EXISTS
                ));
            }
            Err(crate::services::account_signup_service::SignupError::WeakPassphrase(_)) => {
                return Err(format!(
                    "{}: passphrase does not meet the strength floor",
                    crate::services::account_signup_service::E_WEAK_PASSPHRASE
                ));
            }
            Err(e) => return Err(e.to_string()),
        };

    crate::services::account_session_service::persist(
        db,
        &lib,
        &outcome.account_id,
        &email,
        &device_id,
        &outcome.bundle,
    )
    .await
    .map_err(|e| e.to_string())?;

    let restart_required = enrollment_restart_required(db).await;
    let status = serde_json::json!({
        "signed_in": true,
        "email": email,
        "account_id": outcome.account_id,
        "device_id": device_id,
        "recovery_phrase": outcome.recovery_phrase,
        "restart_required": restart_required,
    })
    .to_string();
    store_account_session(outcome.bundle, client, outcome.account_id, device_id, email).await;
    Ok(status)
}

/// Change the account passphrase from this already-enrolled device (ADR-042 section 7
/// and 16.2, lot B). The OLD passphrase is not needed: the device holds the unlocked
/// trousseau, re-wraps it under the new passphrase, and the hub authenticates the change
/// with a fresh challenge signed by the account key. Nothing changes locally, no entity
/// blob is re-encrypted, the recovery copy is untouched, and the other enrolled devices
/// keep working. The section 12 strength floor applies (`E_WEAK_PASSPHRASE` prefix on
/// refusal, a backstop to the live meter). Returns JSON `{"rotated": true}`.
pub async fn account_change_passphrase_ffi(new_passphrase: String) -> Result<String, String> {
    let mut guard = ACCOUNT_SESSION.lock().await;
    let session = ensure_account_session(&mut guard).await?;
    let pass = secrecy::SecretString::new(new_passphrase);
    match crate::services::account_passphrase_rotation::rotate_passphrase(
        &session.client,
        &session.email,
        &session.bundle,
        &pass,
    )
    .await
    {
        Ok(()) => Ok(serde_json::json!({ "rotated": true }).to_string()),
        Err(crate::services::account_passphrase_rotation::RotationError::WeakPassphrase(_)) => {
            Err(format!(
                "{}: passphrase does not meet the strength floor",
                crate::services::account_signup_service::E_WEAK_PASSPHRASE
            ))
        }
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod account_devices_json_tests {
    use super::account_devices_json;
    use crate::crypto::device_registry::DeviceEntry;

    fn entry(id: &str, pk: u8, name: &str) -> DeviceEntry {
        DeviceEntry {
            device_id: id.to_string(),
            ed25519_pk: [pk; 32],
            x25519_pk: [0u8; 32],
            name: name.to_string(),
        }
    }

    fn rows(devices: &[DeviceEntry], self_id: &str) -> Vec<serde_json::Value> {
        let json: serde_json::Value =
            serde_json::from_str(&account_devices_json(devices, self_id)).unwrap();
        json["devices"].as_array().unwrap().clone()
    }

    #[test]
    fn a_device_that_signed_in_again_is_one_row_with_its_latest_id() {
        let devices = [
            entry("phone-1", 7, "android"),
            entry("mac", 9, "mac"),
            entry("phone-2", 7, "android"),
        ];
        let rows = rows(&devices, "mac");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["device_id"], "phone-2");
        assert_eq!(rows[0]["connection_count"], 2);
        assert_eq!(rows[0]["is_self"], false);
        assert_eq!(rows[1]["device_id"], "mac");
        assert_eq!(rows[1]["connection_count"], 1);
        assert_eq!(rows[1]["is_self"], true);
    }

    #[test]
    fn the_row_of_the_current_device_carries_its_own_id() {
        // The current device is an older entry of its group: the row is still "this
        // device" and names the current id, not the group's most recent one.
        let devices = [
            entry("phone-now", 7, "android"),
            entry("phone-later", 7, "android"),
        ];
        let rows = rows(&devices, "phone-now");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["device_id"], "phone-now");
        assert_eq!(rows[0]["is_self"], true);
        assert_eq!(rows[0]["connection_count"], 2);
    }
}

#[cfg(test)]
mod restore_account_session_tests {
    use super::restore_account_session;
    use crate::crypto::account_keys::AccountKeyBundle;
    use crate::services::account_session_service::{generate_device_id, persist};
    use crate::services::account_sync_client::AccountSyncClient;
    use sea_orm::Database;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn db_with_session(lib: &str) -> (sea_orm::DatabaseConnection, String) {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        crate::infrastructure::db::run_migrations(&db)
            .await
            .unwrap();
        let device_id = generate_device_id();
        persist(
            &db,
            lib,
            "acct-1",
            "r@e.org",
            &device_id,
            &AccountKeyBundle::generate(),
        )
        .await
        .unwrap();
        (db, device_id)
    }

    /// The account opens with the hub down: no request leaves, and the session carries the
    /// stored identity and trousseau.
    #[tokio::test]
    async fn opens_the_account_without_reaching_the_hub() {
        let (db, device_id) = db_with_session("lib-1").await;
        // Nothing listens here: any request would fail.
        let client = AccountSyncClient::with_base_url("http://127.0.0.1:1");

        let session = restore_account_session(&db, "lib-1", client).await.unwrap();

        assert_eq!(session.account_id, "acct-1");
        assert_eq!(session.email, "r@e.org");
        assert_eq!(session.device_id, device_id);
        assert!(!session.client.is_authenticated());
    }

    /// The first protected call logs in with the stored trousseau, then goes through.
    #[tokio::test]
    async fn the_first_call_logs_in_by_itself() {
        let (db, _) = db_with_session("lib-2").await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/account/challenge"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "challenge": "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc",
                "expires_at": "2026-01-01T00:00:00Z",
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/account/login"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "token": "fresh",
                "account_id": "acct-1",
                "descriptor": {
                    "account_salt": "c2FsdA",
                    "kdf_params": {"algo":"argon2id","version":19,"m":65536,"t":3,"p":1},
                    "schema_version": 1,
                    "auth_method": "passphrase",
                    "aead_alg": "AES-256-GCM",
                    "account_auth_pk": "cGs",
                    "descriptor_sig": "c2ln",
                },
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/account/registry"))
            .and(header("authorization", "Bearer fresh"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"registry_seq": 0, "blob": null})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AccountSyncClient::with_base_url(server.uri());
        let session = restore_account_session(&db, "lib-2", client).await.unwrap();

        session.client.get_registry().await.unwrap();
        assert!(session.client.is_authenticated());
    }

    #[tokio::test]
    async fn refuses_when_no_session_is_stored() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        crate::infrastructure::db::run_migrations(&db)
            .await
            .unwrap();
        let client = AccountSyncClient::with_base_url("http://127.0.0.1:1");
        let err = restore_account_session(&db, "lib-3", client)
            .await
            .err()
            .expect("no session stored");
        assert!(err.contains("No account session"));
    }
}

#[cfg(test)]
mod sign_out_tests {
    use super::{AccountSession, sign_out};
    use crate::crypto::account_keys::AccountKeyBundle;
    use crate::services::account_session_service::{generate_device_id, load, persist};
    use crate::services::account_sync_client::AccountSyncClient;
    use crate::services::account_sync_engine::{DbSyncStateStore, PeerCursor, SyncStateStore};
    use sea_orm::Database;
    use std::sync::Arc;
    use std::time::Duration;

    async fn signed_in_db() -> sea_orm::DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        crate::infrastructure::db::run_migrations(&db)
            .await
            .unwrap();
        persist(
            &db,
            "lib",
            "acct-1",
            "r@e.org",
            &generate_device_id(),
            &AccountKeyBundle::generate(),
        )
        .await
        .unwrap();
        db
    }

    fn no_pairing() -> tokio::sync::Mutex<Option<String>> {
        tokio::sync::Mutex::new(None)
    }

    fn session() -> AccountSession {
        AccountSession {
            bundle: Arc::new(AccountKeyBundle::generate()),
            client: AccountSyncClient::with_base_url("http://127.0.0.1:1"),
            account_id: "acct-1".to_string(),
            device_id: "dev-a".to_string(),
            email: "r@e.org".to_string(),
        }
    }

    /// An exchange in progress holds the session lock while it writes its cursors. Sign-out
    /// waits for it: it never clears the state under the exchange, which would write its
    /// cursor after the reset.
    #[tokio::test]
    async fn sign_out_waits_for_the_exchange_holding_the_lock() {
        let db = Arc::new(signed_in_db().await);
        let lock = Arc::new(super::AccountSlot::holding(session()));

        let exchange = lock.lock().await;
        let waiting = {
            let (db, lock) = (db.clone(), lock.clone());
            tokio::spawn(async move { sign_out(&db, &lock, &no_pairing()).await })
        };

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!waiting.is_finished(), "sign-out overtook the exchange");
        assert!(load(&db, "lib").await.unwrap().is_some());

        drop(exchange);
        waiting.await.unwrap().unwrap();
        assert!(load(&db, "lib").await.unwrap().is_none());
        assert!(lock.lock().await.is_none());
    }

    #[tokio::test]
    async fn opening_serves_the_session_and_closing_stops_serving_it() {
        let slot = super::AccountSlot::empty();
        {
            let mut guard = slot.lock().await;
            slot.open(&mut guard, session()).await;
        }
        assert!(slot.lock().await.is_some());
        assert_eq!(
            slot.serving
                .read()
                .await
                .as_ref()
                .map(|s| s.device_id.clone()),
            Some("dev-a".to_string())
        );

        slot.closing().await.close();

        assert!(slot.lock().await.is_none());
        assert!(slot.serving.read().await.is_none());
    }

    /// A request being served reads the tables a sign-out tears down: sign-out waits for it,
    /// and nothing is served once it is over.
    #[tokio::test]
    async fn sign_out_waits_for_the_request_being_served() {
        let db = Arc::new(signed_in_db().await);
        let slot = Arc::new(super::AccountSlot::holding(session()));

        let request = slot.serving.read().await;
        let waiting = {
            let (db, slot) = (db.clone(), slot.clone());
            tokio::spawn(async move { sign_out(&db, &slot, &no_pairing()).await })
        };

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!waiting.is_finished(), "sign-out overtook the request");
        assert!(load(&db, "lib").await.unwrap().is_some());

        drop(request);
        waiting.await.unwrap().unwrap();
        assert!(slot.serving.read().await.is_none());
    }

    /// The local copy of the registry holds the devices' names and keys, and the peer
    /// cursors belong to a replication the device left. Both go; `registry_seq` stays so a
    /// hub cannot serve back an old registry that still lists a removed device.
    #[tokio::test]
    async fn sign_out_clears_the_registry_blob_and_cursors_but_keeps_the_sequence() {
        let db = signed_in_db().await;
        let store = DbSyncStateStore::new(db.clone());
        store.store_registry("acct-1", 6, &[1, 2, 3]).await.unwrap();
        let at_b = PeerCursor {
            row_version: 12,
            cover_hlc: 34,
        };
        store.set_peer_cursor("acct-1", "devB", at_b).await.unwrap();

        sign_out(&db, &super::AccountSlot::holding(session()), &no_pairing())
            .await
            .unwrap();

        assert_eq!(store.registry_blob("acct-1").await.unwrap(), None);
        assert_eq!(store.registry_seq("acct-1").await.unwrap(), 6);
        assert_eq!(
            store.peer_cursor("acct-1", "devB").await.unwrap(),
            PeerCursor::default()
        );
    }

    /// Opening the account again settles the covers recorded before the origin column
    /// existed, while the floors that tell them apart are still there.
    #[cfg(feature = "account_sync")]
    #[tokio::test]
    async fn opening_the_session_settles_the_origin_of_older_covers() {
        use super::restore_account_session;
        use crate::infrastructure::cover_sync_state;
        use sea_orm::ConnectionTrait;

        let db = signed_in_db().await;
        let persisted = load(&db, "lib").await.unwrap().unwrap();
        db.execute_unprepared(
            "INSERT INTO cover_sync_state (book_uuid, file_mtime) \
             VALUES ('c-received', 10), ('c-own', 20)",
        )
        .await
        .unwrap();
        DbSyncStateStore::new(db.clone())
            .set_lane_hlc(
                "acct-1",
                &persisted.bundle.opaque_id_b64("cover", "c-received"),
                "devB",
                7,
            )
            .await
            .unwrap();

        restore_account_session(
            &db,
            "lib",
            AccountSyncClient::with_base_url("http://127.0.0.1:1"),
        )
        .await
        .unwrap();

        let received = cover_sync_state::received_mtimes(&db).await.unwrap();
        assert_eq!(received.get("c-received"), Some(&10));
        assert!(!received.contains_key("c-own"));
        assert!(
            cover_sync_state::unresolved_origins(&db)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// A pairing started before sign-out must not outlive it: its device id would enroll
    /// the next account under the old lane key.
    #[tokio::test]
    async fn sign_out_forgets_the_pending_pairing_id() {
        let db = signed_in_db().await;
        let pending = tokio::sync::Mutex::new(Some("dev-new".to_string()));

        sign_out(&db, &super::AccountSlot::empty(), &pending)
            .await
            .unwrap();

        assert_eq!(*pending.lock().await, None);
    }
}

/// The serving side of the local exchange, with the session lock the way an exchange in
/// progress holds it (ADR-075, D3 and D5).
#[cfg(all(test, feature = "account_sync"))]
mod account_lan_serving_tests {
    use super::{
        AccountLan, AccountSession, AccountSlot, LanRoad, serve_account_lan, serve_account_lan_on,
    };
    use crate::crypto::account_keys::AccountKeyBundle;
    use crate::crypto::device_registry::{DeviceEntry, DeviceRegistry};
    use crate::crypto::envelope::ClearMessage;
    use crate::crypto::errors::CryptoError;
    use crate::crypto::identity::NodeIdentity;
    use crate::services::account_lan_service::{
        GATE_KEY, LANES_REQUEST, LANES_RESPONSE, LanInput, LanesRequest, LanesResponse,
        LanesStatus, RATE_WINDOW, RateLimiter,
    };
    use crate::services::account_sync_client::AccountSyncClient;
    use crate::services::account_sync_engine::{
        DbSyncStateStore, InboundChange, MergeEngine, SyncStateStore,
    };
    use crate::services::crsqlite_engine::CrSqliteMergeEngine;
    use crate::services::crypto_service::{CryptoService, InMemoryNonceStore, PeerInfo};
    use sea_orm::{ActiveModelTrait, Set};
    use std::sync::Arc;
    use std::time::Duration;

    fn entry(device_id: &str, identity: &NodeIdentity) -> DeviceEntry {
        DeviceEntry {
            device_id: device_id.to_string(),
            ed25519_pk: identity.verifying_key().to_bytes(),
            x25519_pk: identity.x25519_public_key().to_bytes(),
            name: device_id.to_string(),
        }
    }

    /// A gate no test comes near.
    fn open_gate() -> RateLimiter {
        RateLimiter::new(1000, RATE_WINDOW)
    }

    fn copy_of(identity: &NodeIdentity) -> NodeIdentity {
        let (signing, x25519) = identity.export_secret_bytes();
        NodeIdentity::from_bytes(&signing, &x25519)
    }

    struct Fixture {
        engine: CrSqliteMergeEngine,
        lock: AccountSlot,
        bundle: Arc<AccountKeyBundle>,
        server: NodeIdentity,
        requester: NodeIdentity,
    }

    /// A device with a real schema, three authors, and a registry listing it and one more.
    async fn fixture() -> Fixture {
        let engine = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        for i in 0..3 {
            crate::models::author::ActiveModel {
                id: Set(format!("a-{i}")),
                name: Set(format!("Author {i}")),
                created_at: Set("2026-06-29T00:00:00Z".to_owned()),
                updated_at: Set("2026-06-29T00:00:00Z".to_owned()),
            }
            .insert(engine.db())
            .await
            .unwrap();
        }
        let bundle = Arc::new(AccountKeyBundle::generate());
        let (server, requester) = (NodeIdentity::generate(), NodeIdentity::generate());
        let registry = DeviceRegistry {
            account_id: "acct-1".to_string(),
            registry_seq: 2,
            devices: vec![
                entry("dev-server", &server),
                entry("dev-requester", &requester),
            ],
        };
        DbSyncStateStore::new(engine.db().clone())
            .store_registry("acct-1", 2, &registry.sign(&bundle.signing_key()).unwrap())
            .await
            .unwrap();
        let session = AccountSession {
            bundle: bundle.clone(),
            client: AccountSyncClient::with_base_url("http://127.0.0.1:1"),
            account_id: "acct-1".to_string(),
            device_id: "dev-server".to_string(),
            email: "r@e.org".to_string(),
        };
        Fixture {
            engine,
            lock: AccountSlot::holding(session),
            bundle,
            server,
            requester,
        }
    }

    fn lanes_request(f: &Fixture) -> crate::crypto::envelope::EncryptedEnvelope {
        lanes_request_for(f, &LanesRequest::default())
    }

    fn lanes_request_for(
        f: &Fixture,
        request: &LanesRequest,
    ) -> crate::crypto::envelope::EncryptedEnvelope {
        CryptoService::new(copy_of(&f.requester), InMemoryNonceStore::new())
            .seal(
                &f.server.x25519_public_key(),
                &ClearMessage {
                    message_type: LANES_REQUEST.to_string(),
                    payload: serde_json::to_value(request).unwrap(),
                    timestamp: chrono::Utc::now().timestamp(),
                    message_id: "m-1".to_string(),
                    correlation_id: None,
                    reply_to_mailbox: None,
                    reply_to_write_token: None,
                },
            )
            .unwrap()
    }

    fn server_crypto(f: &Fixture) -> CryptoService<InMemoryNonceStore> {
        CryptoService::new(copy_of(&f.server), InMemoryNonceStore::new())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_open_session_serves_what_the_device_authored() {
        let f = fixture().await;
        let envelope = lanes_request(&f);

        let AccountLan::Answer(sealed) = serve_account_lan(
            f.engine.db(),
            &f.lock,
            &open_gate(),
            None,
            &server_crypto(&f),
            LanInput::Envelope(&envelope),
        )
        .await
        else {
            panic!("a device of the account is served");
        };

        let server_peer = PeerInfo {
            verifying_key: f.server.verifying_key(),
            x25519_public: f.server.x25519_public_key(),
        };
        let requester = CryptoService::new(copy_of(&f.requester), InMemoryNonceStore::new());
        let (message, _) = requester.open(&sealed, &[server_peer]).unwrap();
        assert_eq!(message.message_type, LANES_RESPONSE);
        let answer: LanesResponse = serde_json::from_value(message.payload).unwrap();
        assert_eq!(answer.status, LanesStatus::Ok);
        assert_eq!(answer.lanes.len(), 3);
        assert_eq!(answer.db_version, f.engine.local_version().await.unwrap());
        assert!(answer.lanes.iter().all(|l| l.device_id == "dev-server"));
        assert!(
            answer
                .lanes
                .iter()
                .any(|l| l.opaque_id == f.bundle.opaque_id_b64("authors", "a-1"))
        );
        f.engine.finalize().await.unwrap();
    }

    /// A sync cycle or an exchange of this device holds the session lock for as long as it
    /// lasts. Its peers are served all the same: with exchanges running by themselves on
    /// both sides, "busy" would be the common answer otherwise.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_in_the_middle_of_its_own_exchange_still_serves_its_lanes() {
        let f = fixture().await;
        let envelope = lanes_request(&f);
        let exchange = f.lock.lock().await;

        let answer = tokio::time::timeout(
            Duration::from_secs(5),
            serve_account_lan(
                f.engine.db(),
                &f.lock,
                &open_gate(),
                None,
                &server_crypto(&f),
                LanInput::Envelope(&envelope),
            ),
        )
        .await
        .expect("the serving side waited for the session lock");

        assert!(matches!(answer, AccountLan::Answer(_)));
        drop(exchange);
        f.engine.finalize().await.unwrap();
    }

    /// A sync cycle applies the rows of other devices while a peer is served: every answer
    /// is complete, and holds this device's own rows alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn rows_applied_during_a_cycle_do_not_disturb_what_is_served() {
        let f = fixture().await;
        let other = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        for i in 0..50 {
            crate::models::author::ActiveModel {
                id: Set(format!("b-{i}")),
                name: Set(format!("Other {i}")),
                created_at: Set("2026-06-29T00:00:00Z".to_owned()),
                updated_at: Set("2026-06-29T00:00:00Z".to_owned()),
            }
            .insert(other.db())
            .await
            .unwrap();
        }
        let incoming = other.changes_since(0).await.unwrap();
        // One request per row: under the rate limit of one sender.
        assert_eq!(incoming.len(), 50);
        let requester = CryptoService::new(copy_of(&f.requester), InMemoryNonceStore::new());
        let server_peer = PeerInfo {
            verifying_key: f.server.verifying_key(),
            x25519_public: f.server.x25519_public_key(),
        };

        let cycle = f.lock.lock().await;
        // Each request runs together with the apply of one row, so that they do overlap.
        for change in incoming {
            let inbound = InboundChange {
                entity: change.entity,
                deleted: change.deleted,
                changeset: change.changeset,
            };
            let envelope = lanes_request(&f);
            let gate = open_gate();
            let crypto = server_crypto(&f);
            let (applied, served) = tokio::join!(
                f.engine.apply(&inbound),
                serve_account_lan(
                    f.engine.db(),
                    &f.lock,
                    &gate,
                    None,
                    &crypto,
                    LanInput::Envelope(&envelope),
                )
            );
            applied.unwrap();
            let AccountLan::Answer(sealed) = served else {
                panic!("served while the cycle runs");
            };
            let (message, _) = requester
                .open(&sealed, std::slice::from_ref(&server_peer))
                .unwrap();
            let answer: LanesResponse = serde_json::from_value(message.payload).unwrap();
            assert_eq!(answer.status, LanesStatus::Ok);
            assert_eq!(answer.lanes.len(), 3);
        }
        drop(cycle);
        other.finalize().await.unwrap();
        f.engine.finalize().await.unwrap();
    }

    /// A sign-out or a restore holds the write side: nothing is served meanwhile, and the
    /// request is not held up.
    #[tokio::test(flavor = "multi_thread")]
    async fn while_the_session_is_being_taken_away_it_answers_busy() {
        let f = fixture().await;
        let envelope = lanes_request(&f);
        let leaving = f.lock.serving.write().await;

        let answer = serve_account_lan(
            f.engine.db(),
            &f.lock,
            &open_gate(),
            None,
            &server_crypto(&f),
            LanInput::Envelope(&envelope),
        )
        .await;

        assert!(matches!(answer, AccountLan::Busy));
        drop(leaving);
        f.engine.finalize().await.unwrap();
    }

    /// Phase 1 serves a device whose session is open. It does not restore the trousseau
    /// from disk for a request: that costs an Argon2id before it knows who asks.
    #[tokio::test(flavor = "multi_thread")]
    async fn without_an_open_session_it_is_an_unknown_sender() {
        let mut f = fixture().await;
        let envelope = lanes_request(&f);
        f.lock = AccountSlot::empty();

        let answer = serve_account_lan(
            f.engine.db(),
            &f.lock,
            &open_gate(),
            None,
            &server_crypto(&f),
            LanInput::Envelope(&envelope),
        )
        .await;

        assert!(matches!(
            answer,
            AccountLan::Refused(CryptoError::UnknownSender)
        ));
        f.engine.finalize().await.unwrap();
    }

    /// Naming the sender takes the session lock and reads the registry, so the gate comes
    /// first: past it, a request is turned away without touching either.
    #[tokio::test(flavor = "multi_thread")]
    async fn past_the_gate_a_request_never_reaches_the_session() {
        let f = fixture().await;
        let gate = RateLimiter::new(1, RATE_WINDOW);
        let server = server_crypto(&f);

        let first = serve_account_lan(
            f.engine.db(),
            &f.lock,
            &gate,
            None,
            &server,
            LanInput::Envelope(&lanes_request(&f)),
        )
        .await;
        assert!(matches!(first, AccountLan::Answer(_)));

        // The session is empty: only the gate can explain "busy" rather than "unknown".
        *f.lock.lock().await = None;
        let second = serve_account_lan(
            f.engine.db(),
            &f.lock,
            &gate,
            None,
            &server,
            LanInput::Envelope(&lanes_request(&f)),
        )
        .await;
        assert!(matches!(second, AccountLan::Busy));
        assert!(!gate.allow(GATE_KEY, std::time::Instant::now()));
        f.engine.finalize().await.unwrap();
    }

    /// The covers go in two steps, as the ADR says: the list of what the device authored,
    /// then the bytes of the ones the requester asks for.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_open_session_serves_its_covers_in_two_steps() {
        use crate::services::account_lan_service::LanesPart;
        use base64::Engine;

        let f = fixture().await;
        let dir = std::env::temp_dir().join(format!("bg_lan_serve_covers_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::models::book::ActiveModel {
            id: Set("b-cover".to_string()),
            title: Set("T".to_string()),
            reading_status: Set("to_read".to_string()),
            owned: Set(true),
            private: Set(false),
            created_at: Set("2026-06-30T00:00:00Z".to_string()),
            updated_at: Set("2026-06-30T00:00:00Z".to_string()),
            cover_url: Set(Some("b-cover.jpg".to_string())),
            ..Default::default()
        }
        .insert(f.engine.db())
        .await
        .unwrap();
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            120,
            180,
            image::Rgb([9, 9, 9]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut jpeg),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
        std::fs::write(dir.join("b-cover.jpg"), &jpeg).unwrap();

        let requester = CryptoService::new(copy_of(&f.requester), InMemoryNonceStore::new());
        let server_peer = PeerInfo {
            verifying_key: f.server.verifying_key(),
            x25519_public: f.server.x25519_public_key(),
        };
        let ask = |part: LanesPart| {
            let envelope = lanes_request_for(
                &f,
                &LanesRequest {
                    part,
                    ..Default::default()
                },
            );
            let server = server_crypto(&f);
            let (db, lock, dir) = (f.engine.db().clone(), &f.lock, dir.clone());
            let requester = &requester;
            let server_peer = server_peer.clone();
            async move {
                let AccountLan::Answer(sealed) = serve_account_lan(
                    &db,
                    lock,
                    &open_gate(),
                    Some(dir.as_path()),
                    &server,
                    LanInput::Envelope(&envelope),
                )
                .await
                else {
                    panic!("a device of the account is served");
                };
                let (message, _) = requester.open(&sealed, &[server_peer]).unwrap();
                serde_json::from_value::<LanesResponse>(message.payload).unwrap()
            }
        };

        let list = ask(LanesPart::CoverList).await;
        assert_eq!(list.status, LanesStatus::Ok);
        assert_eq!(list.cover_list.len(), 1);
        assert_eq!(list.cover_list[0].book_uuid, "b-cover");
        let h = list.cover_list[0].h;

        let bytes = ask(LanesPart::Covers {
            book_uuids: vec!["b-cover".to_string()],
        })
        .await;
        assert_eq!(bytes.status, LanesStatus::Ok);
        assert_eq!(bytes.lanes.len(), 1);
        let lane = &bytes.lanes[0];
        assert_eq!(lane.opaque_id, f.bundle.opaque_id_b64("cover", "b-cover"));
        let oid: [u8; 32] = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&lane.opaque_id)
            .unwrap()
            .try_into()
            .unwrap();
        let blob = crate::services::account_sync_client::decode_blob_standard(
            lane.blob.as_deref().unwrap(),
        )
        .unwrap();
        let plain = f
            .bundle
            .open_entity(b"acct-1", &oid, lane.device_id.as_bytes(), &blob)
            .unwrap();
        let frame: crate::services::account_sync_engine::LaneBlob =
            rmp_serde::from_slice(&plain).unwrap();
        assert_eq!(
            (frame.t.as_str(), frame.u.as_str(), frame.h),
            ("cover", "b-cover", h)
        );
        assert!(image::load_from_memory(&frame.c).is_ok());

        // A cover that is not this device's own is not served, whatever is asked.
        let other = ask(LanesPart::Covers {
            book_uuids: vec!["nobody".to_string()],
        })
        .await;
        assert!(other.lanes.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
        f.engine.finalize().await.unwrap();
    }

    // -- the requesting side ------------------------------------------------

    use super::lan_sync;
    use crate::services::account_lan_exchange::{Deliver, Delivered};
    use crate::services::account_sync_engine::SyncError;
    use crate::services::mdns::DiscoveredPeer;
    use async_trait::async_trait;
    use sea_orm::{EntityTrait, PaginatorTrait};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The serving device of a fixture, reached in the same process.
    struct ToServer<'a> {
        server: &'a Fixture,
        asked: &'a AtomicUsize,
    }

    #[async_trait]
    impl Deliver for ToServer<'_> {
        async fn deliver(
            &self,
            envelope: &crate::crypto::envelope::EncryptedEnvelope,
        ) -> Result<Delivered, SyncError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            match serve_account_lan(
                self.server.engine.db(),
                &self.server.lock,
                &open_gate(),
                None,
                &server_crypto(self.server),
                LanInput::Envelope(envelope),
            )
            .await
            {
                AccountLan::Answer(answer) => Ok(Delivered::Envelope(*answer)),
                AccountLan::Busy => Ok(Delivered::Busy),
                AccountLan::Refused(e) => Err(SyncError::Transport(e.to_string())),
            }
        }
    }

    /// The requesting device: its own database, the account's key, the same registry.
    async fn requester_of(server: &Fixture) -> Fixture {
        let engine = CrSqliteMergeEngine::open_real_schema_in_memory()
            .await
            .unwrap();
        let registry = DeviceRegistry {
            account_id: "acct-1".to_string(),
            registry_seq: 2,
            devices: vec![
                entry("dev-server", &server.server),
                entry("dev-requester", &server.requester),
            ],
        };
        DbSyncStateStore::new(engine.db().clone())
            .store_registry(
                "acct-1",
                2,
                &registry.sign(&server.bundle.signing_key()).unwrap(),
            )
            .await
            .unwrap();
        let session = AccountSession {
            bundle: server.bundle.clone(),
            client: AccountSyncClient::with_base_url("http://127.0.0.1:1"),
            account_id: "acct-1".to_string(),
            device_id: "dev-requester".to_string(),
            email: "r@e.org".to_string(),
        };
        Fixture {
            engine,
            lock: AccountSlot::holding(session),
            bundle: server.bundle.clone(),
            server: copy_of(&server.server),
            requester: copy_of(&server.requester),
        }
    }

    fn announced(identity: &NodeIdentity, address: &str) -> DiscoveredPeer {
        DiscoveredPeer {
            name: "lib".to_string(),
            host: "host.local.".to_string(),
            port: 8080,
            addresses: vec![address.to_string()],
            library_id: None,
            ed25519_public_key: Some(hex::encode(identity.verifying_key().to_bytes())),
            x25519_public_key: Some(hex::encode(identity.x25519_public_key().to_bytes())),
            discovered_at: "2026-12-19T00:00:00Z".to_string(),
        }
    }

    async fn authors_of(f: &Fixture) -> u64 {
        crate::models::author::Entity::find()
            .count(f.engine.db())
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_seen_on_the_network_is_pulled_from() {
        let server = fixture().await;
        let me = requester_of(&server).await;
        let asked = AtomicUsize::new(0);
        let crypto = CryptoService::new(copy_of(&me.requester), InMemoryNonceStore::new());
        let guard = me.lock.lock().await;
        let session = guard.as_ref().unwrap();

        let out = lan_sync(
            me.engine.db(),
            session,
            &[announced(&server.server, "192.168.1.20")],
            None,
            &crypto,
            &|_| {
                Ok(Box::new(ToServer {
                    server: &server,
                    asked: &asked,
                }) as Box<dyn Deliver + '_>)
            },
            "dev-server",
        )
        .await
        .unwrap();

        let out: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["synced"], true);
        assert_eq!(out["applied"], 3);
        assert_eq!(out["failed"], 0);
        assert_eq!(authors_of(&me).await, 3);
        assert!(
            asked.load(Ordering::SeqCst) >= 2,
            "the rows, then the covers"
        );
        drop(guard);
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    /// The app sends what its own discovery found, as `FrbDiscoveredPeer`; the device must be
    /// recognised through that conversion, keys included.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_the_app_saw_is_offered_by_its_keys() {
        let server = fixture().await;
        let me = requester_of(&server).await;
        let seen = announced(&server.server, "192.168.1.20");
        let from_the_app = super::FrbDiscoveredPeer {
            name: seen.name,
            host: seen.host,
            port: seen.port,
            addresses: seen.addresses,
            library_id: seen.library_id,
            ed25519_public_key: seen.ed25519_public_key,
            x25519_public_key: seen.x25519_public_key,
            discovered_at: seen.discovered_at,
        };
        let guard = me.lock.lock().await;
        let session = guard.as_ref().unwrap();

        let offered = super::lan_devices_seen(
            me.engine.db(),
            session,
            &[DiscoveredPeer::from(from_the_app)],
        )
        .await
        .unwrap();

        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0].device_id, "dev-server");
        drop(guard);
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_that_is_not_on_the_network_is_not_asked() {
        let server = fixture().await;
        let me = requester_of(&server).await;
        let asked = AtomicUsize::new(0);
        let crypto = CryptoService::new(copy_of(&me.requester), InMemoryNonceStore::new());
        let guard = me.lock.lock().await;
        let session = guard.as_ref().unwrap();
        let stranger = NodeIdentity::generate();

        for on_network in [
            Vec::new(),
            // Announced by someone who has not the keys of the entry.
            vec![announced(&stranger, "192.168.1.20")],
            // The right keys at an address that leaves the local network.
            vec![announced(&server.server, "8.8.8.8")],
        ] {
            let out = lan_sync(
                me.engine.db(),
                session,
                &on_network,
                None,
                &crypto,
                &|_| {
                    Ok(Box::new(ToServer {
                        server: &server,
                        asked: &asked,
                    }) as Box<dyn Deliver + '_>)
                },
                "dev-server",
            )
            .await
            .unwrap();
            let out: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert_eq!(out["synced"], false);
            assert_eq!(out["reason"], "peer_not_seen");
        }
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert_eq!(authors_of(&me).await, 0);
        drop(guard);
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    /// Only the other devices of the account are offered, never this one.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_devices_offered_are_the_other_ones_that_announce_themselves() {
        use super::lan_devices_seen;
        let server = fixture().await;
        let me = requester_of(&server).await;
        let guard = me.lock.lock().await;
        let session = guard.as_ref().unwrap();

        let seen = lan_devices_seen(
            me.engine.db(),
            session,
            &[
                announced(&server.server, "192.168.1.20"),
                announced(&server.requester, "192.168.1.21"),
            ],
        )
        .await
        .unwrap();

        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].device_id, "dev-server");
        drop(guard);
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    // -- the tap: pull, then ask the peer to pull ---------------------------

    use super::{ExchangeKind, lan_sync_both};

    /// A device of the fixtures reached in the same process, serving as the real endpoint
    /// does, with the road it would pull back on.
    struct ToDevice<'a> {
        device: &'a Fixture,
        identity: &'a NodeIdentity,
        road: Option<&'a LanRoad<'a, 'a>>,
    }

    #[async_trait]
    impl Deliver for ToDevice<'_> {
        async fn deliver(
            &self,
            envelope: &crate::crypto::envelope::EncryptedEnvelope,
        ) -> Result<Delivered, SyncError> {
            let crypto = CryptoService::new(copy_of(self.identity), InMemoryNonceStore::new());
            match serve_account_lan_on(
                self.device.engine.db(),
                &self.device.lock,
                &open_gate(),
                None,
                &crypto,
                LanInput::Envelope(envelope),
                self.road,
            )
            .await
            {
                AccountLan::Answer(answer) => Ok(Delivered::Envelope(*answer)),
                AccountLan::Busy => Ok(Delivered::Busy),
                AccountLan::Refused(e) => Err(SyncError::Transport(e.to_string())),
            }
        }
    }

    /// How a stub peer answers.
    type Reply = fn() -> Result<Delivered, SyncError>;

    /// A peer that answers the request to pull the way the test says, and counts the asks.
    struct Stub<'a> {
        reply: Reply,
        asked: &'a AtomicUsize,
    }

    #[async_trait]
    impl Deliver for Stub<'_> {
        async fn deliver(
            &self,
            _: &crate::crypto::envelope::EncryptedEnvelope,
        ) -> Result<Delivered, SyncError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            (self.reply)()
        }
    }

    async fn add_authors(f: &Fixture, ids: &[&str]) {
        for id in ids {
            crate::models::author::ActiveModel {
                id: Set(id.to_string()),
                name: Set(format!("Author {id}")),
                created_at: Set("2026-06-29T00:00:00Z".to_owned()),
                updated_at: Set("2026-06-29T00:00:00Z".to_owned()),
            }
            .insert(f.engine.db())
            .await
            .unwrap();
        }
    }

    /// "Everything is up to date" is said only when no lane failed, on either side: the
    /// peer's own pull answers `lanes_failed` instead of `done` when one did.
    #[test]
    fn a_pull_with_failed_lanes_is_not_a_complete_one() {
        let clean = serde_json::json!({ "synced": true, "failed": 0 });
        let partial = serde_json::json!({ "synced": true, "failed": 2 });

        assert!(super::nothing_failed(&clean));
        assert!(!super::nothing_failed(&partial));
        assert_eq!(super::pull_answer(&clean), Ok(()));
        assert_eq!(
            super::pull_answer(&partial),
            Err("lanes_failed".to_string())
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tap_leaves_both_devices_with_everything_when_the_peer_confirms() {
        let server = fixture().await;
        let me = requester_of(&server).await;
        add_authors(&me, &["m-0", "m-1"]).await;
        let crypto = CryptoService::new(copy_of(&me.requester), InMemoryNonceStore::new());

        // The peer pulls from this device on the road it sees: this device, on the network.
        let to_me = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(ToDevice {
                device: &me,
                identity: &me.requester,
                road: None,
            }) as Box<dyn Deliver + '_>)
        };
        let seen_by_server = [announced(&me.requester, "192.168.1.21")];
        let road = LanRoad {
            on_network: &seen_by_server,
            deliver_to: &to_me,
            automatic_deliver_to: &to_me,
        };
        let to_server = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(ToDevice {
                device: &server,
                identity: &server.server,
                road: Some(&road),
            }) as Box<dyn Deliver + '_>)
        };

        let mut pulls = crate::services::account_lan_events::bus().subscribe();

        let out = lan_sync_both(
            me.engine.db(),
            &me.lock,
            &[announced(&server.server, "192.168.1.20")],
            None,
            &crypto,
            &to_server,
            &to_server,
            "dev-server",
            ExchangeKind::Tap,
        )
        .await
        .unwrap();

        let out: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["synced"], true);
        assert_eq!(out["peer"]["pulled"], true, "{out}");
        assert_eq!(out["all_up_to_date"], true);
        // The server device pulled because it was asked: its app is told, with the counts.
        let told = std::iter::from_fn(|| pulls.try_recv().ok())
            .find(|event| event.peer_device_id == "dev-requester")
            .expect("the device that was asked to pull announces it");
        assert!(told.applied > 0, "{told:?}");
        assert_eq!(told.failed, 0);
        // Both hold the three authors of the server and the two of this device: the peer
        // could pull because this device had let go of its session.
        assert_eq!(authors_of(&me).await, 5);
        assert_eq!(authors_of(&server).await, 5);
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tap_whose_peer_does_not_confirm_says_only_this_device_is_up_to_date() {
        let server = fixture().await;
        let me = requester_of(&server).await;
        let crypto = CryptoService::new(copy_of(&me.requester), InMemoryNonceStore::new());
        let asked = AtomicUsize::new(0);
        let pulled = AtomicUsize::new(0);
        let to_server = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(ToServer {
                server: &server,
                asked: &pulled,
            }) as Box<dyn Deliver + '_>)
        };
        let on_network = [announced(&server.server, "192.168.1.20")];

        // Busy, then no answer at all: the other device's screen offers the pull.
        let replies: [(Reply, &str); 2] = [
            (|| Ok(Delivered::Busy), "busy"),
            (
                || Err(SyncError::Transport("timed out".to_string())),
                "no_answer",
            ),
        ];
        for (reply, reason) in replies {
            let asked = &asked;
            let ask = move |_: &crate::services::account_lan_http::SeenDevice| {
                Ok(Box::new(Stub { reply, asked }) as Box<dyn Deliver + '_>)
            };
            let out = lan_sync_both(
                me.engine.db(),
                &me.lock,
                &on_network,
                None,
                &crypto,
                &to_server,
                &ask,
                "dev-server",
                ExchangeKind::Tap,
            )
            .await
            .unwrap();

            let out: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert_eq!(out["synced"], true, "this device's own pull went through");
            assert_eq!(out["peer"]["pulled"], false);
            assert_eq!(out["peer"]["reason"], reason);
            assert_eq!(out["all_up_to_date"], false);
        }
        assert_eq!(authors_of(&me).await, 3);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_cannot_pull_is_not_asked_twice_and_a_peer_not_seen_is_not_asked() {
        let server = fixture().await;
        let me = requester_of(&server).await;
        let crypto = CryptoService::new(copy_of(&me.requester), InMemoryNonceStore::new());
        let asked = AtomicUsize::new(0);
        let pulled = AtomicUsize::new(0);
        let to_server = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(ToServer {
                server: &server,
                asked: &pulled,
            }) as Box<dyn Deliver + '_>)
        };
        let ask = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(Stub {
                reply: || Ok(Delivered::Busy),
                asked: &asked,
            }) as Box<dyn Deliver + '_>)
        };

        // Not on the network: this device's own pull did not happen, so nobody is asked.
        let out = lan_sync_both(
            me.engine.db(),
            &me.lock,
            &[],
            None,
            &crypto,
            &to_server,
            &ask,
            "dev-server",
            ExchangeKind::Tap,
        )
        .await
        .unwrap();

        let out: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["synced"], false);
        assert_eq!(out["reason"], "peer_not_seen");
        assert!(out.get("peer").is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    /// A peer that turns every try away (here, because it is signing out): the tap says so
    /// with a reason the screen can show, instead of failing, and asks nobody to pull since
    /// its own pull did not happen.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tap_against_a_peer_that_stays_busy_says_so_and_asks_nobody() {
        let server = fixture().await;
        let me = requester_of(&server).await;
        let crypto = CryptoService::new(copy_of(&me.requester), InMemoryNonceStore::new());
        let (pulled, asked) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let to_server = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(ToServer {
                server: &server,
                asked: &pulled,
            }) as Box<dyn Deliver + '_>)
        };
        let ask = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(Stub {
                reply: || Ok(Delivered::Busy),
                asked: &asked,
            }) as Box<dyn Deliver + '_>)
        };
        // The peer is signing out for as long as this one tries.
        let peer_busy = server.lock.serving.write().await;

        let out = lan_sync_both(
            me.engine.db(),
            &me.lock,
            &[announced(&server.server, "192.168.1.20")],
            None,
            &crypto,
            &to_server,
            &ask,
            "dev-server",
            ExchangeKind::Tap,
        )
        .await
        .unwrap();

        let out: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["synced"], false);
        assert_eq!(out["reason"], "peer_busy");
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert_eq!(authors_of(&me).await, 0);
        drop(peer_busy);
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    /// The session is opened, then let go of, then taken again for the tap: a sign-out in
    /// between leaves nothing to tap with, and says so.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tap_after_a_sign_out_says_so() {
        let server = fixture().await;
        let me = requester_of(&server).await;
        let crypto = CryptoService::new(copy_of(&me.requester), InMemoryNonceStore::new());
        let pulled = AtomicUsize::new(0);
        let to_server = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(ToServer {
                server: &server,
                asked: &pulled,
            }) as Box<dyn Deliver + '_>)
        };
        *me.lock.lock().await = None;

        let out = lan_sync_both(
            me.engine.db(),
            &me.lock,
            &[announced(&server.server, "192.168.1.20")],
            None,
            &crypto,
            &to_server,
            &to_server,
            "dev-server",
            ExchangeKind::Tap,
        )
        .await
        .unwrap();

        let out: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["synced"], false);
        assert_eq!(out["reason"], "signed_out");
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    // -- automatic exchanges (phase 2) --------------------------------------

    /// What a test expects of one automatic exchange against stub or real peers.
    async fn automatic<'a>(
        me: &Fixture,
        server: &Fixture,
        pull_via: &super::DeliverTo<'a>,
        ask_via: &super::DeliverTo<'a>,
        ask_peer: bool,
    ) -> serde_json::Value {
        let crypto = CryptoService::new(copy_of(&me.requester), InMemoryNonceStore::new());
        let out = lan_sync_both(
            me.engine.db(),
            &me.lock,
            &[announced(&server.server, "192.168.1.20")],
            None,
            &crypto,
            pull_via,
            ask_via,
            "dev-server",
            ExchangeKind::Automatic { ask_peer },
        )
        .await
        .unwrap();
        serde_json::from_str(&out).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_automatic_exchange_is_skipped_while_the_session_is_held() {
        let server = fixture().await;
        let me = requester_of(&server).await;
        let asked = AtomicUsize::new(0);
        let stub = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(Stub {
                reply: || Ok(Delivered::Busy),
                asked: &asked,
            }) as Box<dyn Deliver + '_>)
        };
        // A tap, a hub cycle or a sign-out of this device.
        let held = me.lock.lock().await;

        // Not awaited: the lock is still held when this returns.
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            automatic(&me, &server, &stub, &stub, true),
        )
        .await
        .expect("it does not wait for the lock");

        assert_eq!(out["synced"], false);
        assert_eq!(out["reason"], "session_busy");
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        drop(held);
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_automatic_exchange_asks_a_busy_peer_once() {
        let server = fixture().await;
        let me = requester_of(&server).await;
        let asked = AtomicUsize::new(0);
        let stub = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(Stub {
                reply: || Ok(Delivered::Busy),
                asked: &asked,
            }) as Box<dyn Deliver + '_>)
        };

        let out = automatic(&me, &server, &stub, &stub, true).await;

        assert_eq!(out["reason"], "peer_busy");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_periodic_run_pulls_and_asks_nothing_of_the_peer() {
        let server = fixture().await;
        let me = requester_of(&server).await;
        let (pulled, asked) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let to_server = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(ToServer {
                server: &server,
                asked: &pulled,
            }) as Box<dyn Deliver + '_>)
        };
        let ask = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(Stub {
                reply: || Ok(Delivered::Busy),
                asked: &asked,
            }) as Box<dyn Deliver + '_>)
        };

        let out = automatic(&me, &server, &to_server, &ask, false).await;

        assert_eq!(out["synced"], true, "{out}");
        assert!(out.get("peer").is_none());
        assert!(out.get("all_up_to_date").is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert_eq!(authors_of(&me).await, 3);
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    /// The pull set off by an automatic exchange waits as little as the exchange that asked
    /// for it, and its app is told nobody tapped.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_automatic_arrival_leaves_both_devices_with_everything() {
        let server = fixture().await;
        let me = requester_of(&server).await;
        add_authors(&me, &["m-0"]).await;
        let (tapped, short) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let tap_road = |_: &crate::services::account_lan_http::SeenDevice| {
            tapped.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(ToDevice {
                device: &me,
                identity: &me.requester,
                road: None,
            }) as Box<dyn Deliver + '_>)
        };
        let short_road = |_: &crate::services::account_lan_http::SeenDevice| {
            short.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(ToDevice {
                device: &me,
                identity: &me.requester,
                road: None,
            }) as Box<dyn Deliver + '_>)
        };
        let seen_by_server = [announced(&me.requester, "192.168.1.21")];
        let road = LanRoad {
            on_network: &seen_by_server,
            deliver_to: &tap_road,
            automatic_deliver_to: &short_road,
        };
        let to_server = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(ToDevice {
                device: &server,
                identity: &server.server,
                road: Some(&road),
            }) as Box<dyn Deliver + '_>)
        };
        let mut pulls = crate::services::account_lan_events::bus().subscribe();

        let out = automatic(&me, &server, &to_server, &to_server, true).await;

        assert_eq!(out["all_up_to_date"], true, "{out}");
        assert_eq!(authors_of(&server).await, 4);
        assert_eq!(
            (tapped.load(Ordering::SeqCst), short.load(Ordering::SeqCst)),
            (0, 1)
        );
        // The bus is shared by every test of the process: only an automatic pull is this one.
        assert!(
            std::iter::from_fn(|| pulls.try_recv().ok())
                .any(|event| event.peer_device_id == "dev-requester" && event.automatic),
            "the pulled device says the exchange was automatic"
        );
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    // -- an exchange cut after it applied something -------------------------

    /// Carries the first `served` requests to the device behind it, then answers `then`.
    struct CutAfter<'a> {
        to: ToDevice<'a>,
        served: usize,
        then: Reply,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Deliver for CutAfter<'_> {
        async fn deliver(
            &self,
            envelope: &crate::crypto::envelope::EncryptedEnvelope,
        ) -> Result<Delivered, SyncError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) < self.served {
                self.to.deliver(envelope).await
            } else {
                (self.then)()
            }
        }
    }

    /// The page of rows gets through, then the peer turns the next request away or stops
    /// answering: what was applied must be said, or the screens are not reloaded.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_exchange_cut_after_a_page_says_what_it_applied() {
        let replies: [(Reply, &str); 2] = [
            (|| Ok(Delivered::Busy), "peer_busy"),
            (
                || Err(SyncError::Transport("timed out".to_string())),
                "interrupted",
            ),
        ];
        for (then, reason) in replies {
            let server = fixture().await;
            let me = requester_of(&server).await;
            let cut = |_: &crate::services::account_lan_http::SeenDevice| {
                Ok(Box::new(CutAfter {
                    to: ToDevice {
                        device: &server,
                        identity: &server.server,
                        road: None,
                    },
                    served: 1,
                    then,
                    calls: AtomicUsize::new(0),
                }) as Box<dyn Deliver + '_>)
            };

            let out = automatic(&me, &server, &cut, &cut, true).await;

            assert_eq!(out["synced"], false, "{out}");
            assert_eq!(out["reason"], reason);
            assert_eq!(out["applied"], 3);
            assert_eq!(out["covers"], 0);
            assert!(out.get("peer").is_none(), "its own pull did not complete");
            assert_eq!(authors_of(&me).await, 3);
            me.engine.finalize().await.unwrap();
            server.engine.finalize().await.unwrap();
        }
    }

    /// The tap keeps its error, as before: only an automatic exchange turns it into counts.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tap_cut_after_a_page_is_still_an_error() {
        let server = fixture().await;
        let me = requester_of(&server).await;
        let crypto = CryptoService::new(copy_of(&me.requester), InMemoryNonceStore::new());
        let cut = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(CutAfter {
                to: ToDevice {
                    device: &server,
                    identity: &server.server,
                    road: None,
                },
                served: 1,
                then: || Err(SyncError::Transport("timed out".to_string())),
                calls: AtomicUsize::new(0),
            }) as Box<dyn Deliver + '_>)
        };

        let out = lan_sync_both(
            me.engine.db(),
            &me.lock,
            &[announced(&server.server, "192.168.1.20")],
            None,
            &crypto,
            &cut,
            &cut,
            "dev-server",
            ExchangeKind::Tap,
        )
        .await;

        assert!(out.unwrap_err().contains("timed out"));
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }

    /// The device that was asked to pull tells its app even when its pull was cut: rows
    /// were written there and nobody tapped.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pull_cut_on_the_asked_device_still_tells_its_app() {
        // More than any other test serves, to tell this event apart on the shared bus.
        const AUTHORS: [&str; 17] = [
            "c-00", "c-01", "c-02", "c-03", "c-04", "c-05", "c-06", "c-07", "c-08", "c-09", "c-10",
            "c-11", "c-12", "c-13", "c-14", "c-15", "c-16",
        ];
        let server = fixture().await;
        let me = requester_of(&server).await;
        add_authors(&me, &AUTHORS).await;
        let back = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(CutAfter {
                to: ToDevice {
                    device: &me,
                    identity: &me.requester,
                    road: None,
                },
                served: 1,
                then: || Ok(Delivered::Busy),
                calls: AtomicUsize::new(0),
            }) as Box<dyn Deliver + '_>)
        };
        let seen_by_server = [announced(&me.requester, "192.168.1.21")];
        let road = LanRoad {
            on_network: &seen_by_server,
            deliver_to: &back,
            automatic_deliver_to: &back,
        };
        let to_server = |_: &crate::services::account_lan_http::SeenDevice| {
            Ok(Box::new(ToDevice {
                device: &server,
                identity: &server.server,
                road: Some(&road),
            }) as Box<dyn Deliver + '_>)
        };
        let mut pulls = crate::services::account_lan_events::bus().subscribe();

        let out = automatic(&me, &server, &to_server, &to_server, true).await;

        assert_eq!(out["peer"]["pulled"], false, "{out}");
        assert_eq!(out["peer"]["reason"], "peer_busy");
        assert!(
            std::iter::from_fn(|| pulls.try_recv().ok())
                .any(|event| event.applied == AUTHORS.len() as u64),
            "the asked device says what it applied"
        );
        me.engine.finalize().await.unwrap();
        server.engine.finalize().await.unwrap();
    }
}
