// Hub directory service plumbing, DTOs, config, registration, recovery.
// Included by api/frb.rs (include!, not a module): items must stay in
// crate::api::frb so the generated bindings keep their names, and file order
// mirrors the include! order because the generated Dart facade follows
// declaration order. Shared imports live in frb.rs.

// =============================================================================
// Hub Directory (ADR-015)
// =============================================================================

use crate::services::hub_catalog_sync::{CatalogSyncMode, HubCatalogToPush};
use crate::services::hub_directory_service::{
    CatalogEntry, DirectoryConfig, HubBorrowRequest, HubDirectoryError, HubDirectoryService,
    HubFollow, HubProfile, RegisterParams,
};

static HUB_DIRECTORY_SVC: OnceLock<HubDirectoryService> = OnceLock::new();

fn hub_directory_svc() -> &'static HubDirectoryService {
    HUB_DIRECTORY_SVC.get_or_init(HubDirectoryService::new)
}

fn hub_db() -> Result<&'static sea_orm::DatabaseConnection, String> {
    db().ok_or_else(|| "Database not initialized".to_string())
}

/// At-rest store of the directory catalog key (ADR-072): the process-wide
/// instance, shared with the embedded HTTP server so a purge done on
/// either side empties the same cache.
fn catalog_key_store() -> &'static crate::services::hub_catalog_key_store::CatalogKeyStore {
    crate::services::hub_catalog_key_store::CatalogKeyStore::shared()
}

/// The library uuid the identity was initialized with: the catalog key is
/// stored under the same Argon2 protection as the identity keys.
fn identity_library_uuid() -> Result<String, String> {
    IDENTITY_SERVICE
        .get()
        .and_then(|svc| svc.library_uuid())
        .map(str::to_string)
        .ok_or_else(|| "Identity not initialized".to_string())
}

/// The local X25519 static secret, when the identity is loaded. A reader
/// opens its wrap of an owner's catalog key with it.
fn identity_x25519_secret() -> Option<&'static x25519_dalek::StaticSecret> {
    IDENTITY_SERVICE
        .get()
        .and_then(|svc| svc.identity().ok())
        .map(|identity| identity.x25519_static_secret())
}

// ---------------------------------------------------------------------------
// FFI structs
// ---------------------------------------------------------------------------

#[frb(dart_metadata=("freezed"))]
pub struct FrbDirectoryConfig {
    pub node_id: String,
    pub is_listed: bool,
    pub requires_approval: bool,
    pub accept_from: String,
    pub allow_borrowing: bool,
}

impl From<DirectoryConfig> for FrbDirectoryConfig {
    fn from(c: DirectoryConfig) -> Self {
        Self {
            node_id: c.node_id,
            is_listed: c.is_listed,
            requires_approval: c.requires_approval,
            accept_from: c.accept_from,
            allow_borrowing: c.allow_borrowing,
        }
    }
}

#[frb(dart_metadata=("freezed"))]
pub struct FrbHubProfile {
    pub node_id: String,
    pub display_name: String,
    pub description: Option<String>,
    pub book_count: i32,
    pub location_country: Option<String>,
    pub location_city_id: Option<i64>,
    pub requires_approval: bool,
    pub allow_borrowing: Option<bool>,
    pub last_seen_at: Option<String>,
    pub x25519_public_key: Option<String>,
    pub website: Option<String>,
    pub device_model: Option<String>,
    pub device_fingerprint: Option<String>,
    pub app_version: Option<String>,
    pub avatar_config: Option<String>,
}

impl From<HubProfile> for FrbHubProfile {
    fn from(p: HubProfile) -> Self {
        Self {
            node_id: p.node_id,
            display_name: p.display_name,
            description: p.description,
            book_count: p.book_count,
            location_country: p.location_country,
            location_city_id: p.location_city_id,
            requires_approval: p.requires_approval,
            allow_borrowing: p.allow_borrowing,
            last_seen_at: p.last_seen_at,
            x25519_public_key: p.x25519_public_key,
            website: p.website,
            device_model: p.device_model,
            device_fingerprint: p.device_fingerprint,
            app_version: p.app_version,
            avatar_config: p.avatar_config,
        }
    }
}

#[frb(dart_metadata=("freezed"))]
pub struct FrbRegisterParams {
    pub node_id: String,
    pub display_name: String,
    /// Ignored. The public count is derived from the hub catalog at upsert
    /// time so the profile header and the catalog cannot disagree; the field
    /// stays on the FFI struct to keep the Dart call sites compiling.
    pub book_count: i32,
    /// The three visibility settings. `None` leaves the hub's stored value
    /// untouched; only a settings change sends `Some`. The hub's answer may
    /// close the local copy of `is_listed` and `requires_approval`, never
    /// open it, unless `adopt_hub_visibility` is set.
    pub is_listed: Option<bool>,
    pub requires_approval: Option<bool>,
    pub accept_from: String,
    pub description: Option<String>,
    pub location_country: Option<String>,
    pub location_city_id: Option<i64>,
    pub allow_borrowing: Option<bool>,
    pub x25519_public_key: Option<String>,
    pub website: Option<String>,
    pub device_model: Option<String>,
    pub device_fingerprint: Option<String>,
    pub app_version: Option<String>,
    pub relay_url: Option<String>,
    pub relay_mailbox_id: Option<String>,
    pub relay_write_token: Option<String>,
    pub avatar_config: Option<String>,
    /// Set only on the profile update that follows a write token restored
    /// from the Keychain: see `RegisterParams::adopt_hub_visibility`.
    pub adopt_hub_visibility: bool,
}

impl From<FrbRegisterParams> for RegisterParams {
    fn from(p: FrbRegisterParams) -> Self {
        Self {
            node_id: p.node_id,
            display_name: p.display_name,
            is_listed: p.is_listed,
            requires_approval: p.requires_approval,
            accept_from: p.accept_from,
            description: p.description,
            location_country: p.location_country,
            location_city_id: p.location_city_id,
            allow_borrowing: p.allow_borrowing,
            x25519_public_key: p.x25519_public_key,
            website: p.website,
            device_model: p.device_model,
            device_fingerprint: p.device_fingerprint,
            app_version: p.app_version,
            relay_url: p.relay_url,
            relay_mailbox_id: p.relay_mailbox_id,
            relay_write_token: p.relay_write_token,
            avatar_config: p.avatar_config,
            // Set by `hub_directory_register` from the loaded identity only.
            declare_sealed_borrow: false,
            adopt_hub_visibility: p.adopt_hub_visibility,
        }
    }
}

#[frb(dart_metadata=("freezed"))]
pub struct FrbHubFollow {
    pub id: i64,
    pub follower_node_id: String,
    pub followed_node_id: String,
    pub status: String,
    pub created_at: String,
    pub resolved_at: Option<String>,
    pub follower_display_name: Option<String>,
    pub encrypted_contact: Option<String>,
    pub follower_x25519_public_key: Option<String>,
    /// App version of the follower, on the followers and pending lists
    /// (ADR-072 D8: the owner encrypts only when every reader can decrypt).
    pub follower_app_version: Option<String>,
    /// The followed library's catalog key wrapped for this follower, on the
    /// following list (ADR-072 D3). Opaque: the Rust side opens it.
    pub encrypted_catalog_key: Option<String>,
    /// Where this follower stands toward the encrypted catalog, on the
    /// followers list only: "reader", "key_mismatch" or "not_reader"
    /// (ADR-072 D8 counts readers only, and a key mismatch as unable to
    /// read). None on the other lists.
    pub catalog_reader_status: Option<String>,
}

impl From<HubFollow> for FrbHubFollow {
    fn from(f: HubFollow) -> Self {
        Self {
            id: f.id,
            follower_node_id: f.follower_node_id,
            followed_node_id: f.followed_node_id,
            status: f.status,
            created_at: f.created_at,
            resolved_at: f.resolved_at,
            follower_display_name: f.follower_display_name,
            encrypted_contact: f.encrypted_contact,
            follower_x25519_public_key: f.follower_x25519_public_key,
            follower_app_version: f.follower_app_version,
            encrypted_catalog_key: f.encrypted_catalog_key,
            catalog_reader_status: None,
        }
    }
}

#[frb(dart_metadata=("freezed"))]
pub struct FrbCatalogEntry {
    pub isbn: String,
    pub title: String,
    pub author: Option<String>,
    pub cover_url: Option<String>,
    /// Owner's `books.created_at` broadcast through the catalog payload.
    /// Source of truth for the "NEW" badge: every viewer agrees on what's
    /// recent because the timestamp lives on the owner's side.
    pub added_at: Option<String>,
}

impl From<CatalogEntry> for FrbCatalogEntry {
    fn from(e: CatalogEntry) -> Self {
        Self {
            isbn: e.isbn,
            title: e.title,
            author: e.author,
            cover_url: e.cover_url,
            added_at: e.added_at,
        }
    }
}

#[frb(dart_metadata=("freezed"))]
pub struct FrbHubBorrowRequest {
    pub id: i64,
    pub requester_node_id: String,
    pub lender_node_id: String,
    pub isbn: String,
    pub book_title: String,
    pub status: String,
    pub created_at: String,
    pub resolved_at: Option<String>,
    pub requester_display_name: Option<String>,
    pub lender_display_name: Option<String>,
    /// The request went through the hub sealed (ADR-076). Not shown.
    pub sealed: bool,
    /// The sealed copy could not be opened: `isbn` and `book_title` are
    /// empty, the screens show "content unavailable" (ADR-076 D6).
    pub unreadable: bool,
    /// The request is accepted and no loan is recorded on this device for
    /// it: the screens say so and ask the user to note it by hand (ADR-078
    /// D2). Computed by the core, for both lists and for the answer of an
    /// acceptance.
    pub loan_not_recorded: bool,
    /// This read recorded the loan of the request as a borrowed copy
    /// (ADR-078 D4): the library lists are worth refreshing.
    pub loan_just_recorded: bool,
    /// Incoming request: the title of this library's own book an
    /// acceptance would lend, for the acceptance dialog (ADR-078 D3).
    pub local_book_title: Option<String>,
}

impl From<HubBorrowRequest> for FrbHubBorrowRequest {
    fn from(r: HubBorrowRequest) -> Self {
        Self {
            id: r.id,
            requester_node_id: r.requester_node_id,
            lender_node_id: r.lender_node_id,
            isbn: r.isbn,
            book_title: r.book_title,
            status: r.status,
            created_at: r.created_at,
            resolved_at: r.resolved_at,
            requester_display_name: r.requester_display_name,
            lender_display_name: r.lender_display_name,
            sealed: r.sealed,
            unreadable: r.unreadable,
            loan_not_recorded: r.loan_not_recorded,
            loan_just_recorded: r.loan_just_recorded,
            local_book_title: r.local_book_title,
        }
    }
}

// ---------------------------------------------------------------------------
// FFI functions
// ---------------------------------------------------------------------------

/// Returns the local hub directory settings, or None if not yet registered.
pub async fn hub_directory_get_config() -> Result<Option<FrbDirectoryConfig>, String> {
    let db = hub_db()?;
    HubDirectoryService::get_config(db)
        .await
        .map(|opt| opt.map(FrbDirectoryConfig::from))
        .map_err(|e| e.to_string())
}

/// Returns the local relay configuration (relay_url, mailbox_uuid, write_token).
/// Returns None if relay is not configured yet.
/// Note: read_token is intentionally excluded (S2: never leaves the device).
pub async fn get_relay_config_ffi() -> Result<Option<FrbRelayConfig>, String> {
    let db = hub_db()?;
    let config = crate::api::relay::get_my_relay_config(db).await;
    Ok(config.map(|c| FrbRelayConfig {
        relay_url: c.relay_url,
        mailbox_uuid: c.mailbox_uuid,
        write_token: c.write_token,
    }))
}

/// Relay config exposed via FFI. Excludes read_token (S2).
#[frb(dart_metadata=("freezed"))]
pub struct FrbRelayConfig {
    pub relay_url: String,
    pub mailbox_uuid: String,
    pub write_token: String,
}

/// Exports the hub directory write_token for Keychain backup.
/// Used by Flutter to persist the token in platform-secure storage
/// so it survives app reinstalls (critical on iOS).
/// Returns None if not yet registered.
pub async fn hub_directory_export_write_token() -> Result<Option<String>, String> {
    let db = hub_db()?;
    HubDirectoryService::get_write_token(db)
        .await
        .map_err(|e| e.to_string())
}

/// Imports a write_token recovered from Keychain after app reinstall.
/// Restores hub authentication without requiring a new registration.
pub async fn hub_directory_import_write_token(
    node_id: String,
    write_token: String,
) -> Result<(), String> {
    let db = hub_db()?;
    HubDirectoryService::import_write_token(db, &node_id, &write_token)
        .await
        .map_err(|e| e.to_string())
}

/// Purges the local hub_directory_config row, forcing a fresh registration
/// on the next ensureRegistered() call. Used for 401 recovery when the
/// stored write_token is no longer valid on the hub.
pub async fn hub_directory_purge_config() -> Result<(), String> {
    let db = hub_db()?;
    // The row and the catalog key leave together (ADR-072): the next
    // registration gets a fresh key id, hence a fresh version history.
    // With them go the cover upload failures and the covers this run
    // already uploaded: the next registration starts from nothing.
    hub_directory_svc()
        .forget_registration(db, catalog_key_store())
        .await
        .map_err(|e| format!("Failed to purge hub_directory_config: {e}"))?;
    tracing::info!("hub_directory_config purged for 401 recovery");
    Ok(())
}

/// Returns the locally stored recovery code for display in settings.
/// Returns None if not yet registered or if registration predates recovery codes.
pub async fn hub_directory_get_recovery_code() -> Result<Option<String>, String> {
    let db = hub_db()?;
    HubDirectoryService::get_recovery_code(db)
        .await
        .map_err(|e| e.to_string())
}

/// Recovers a hub profile using a one-time recovery code.
/// On success: stores the new write_token + recovery_code locally and returns the config.
pub async fn hub_directory_recover(
    node_id: String,
    recovery_code: String,
) -> Result<FrbDirectoryConfig, String> {
    let db = hub_db()?;
    hub_directory_svc()
        .recover(db, &node_id, &recovery_code)
        .await
        .map(FrbDirectoryConfig::from)
        .map_err(|e| e.to_string())
}

/// Registers with the hub directory (first call) or updates the profile.
/// On first registration, the write_token is persisted automatically.
pub async fn hub_directory_register(
    params: FrbRegisterParams,
) -> Result<FrbDirectoryConfig, String> {
    let db = hub_db()?;
    let mut params: RegisterParams = params.into();
    // ADR-076 D5: the body declares the capability to open sealed borrow
    // requests next to the key that opens them. That key is the identity's
    // current one, the key the core opens with, whatever the app sent; with
    // no identity loaded the core cannot open, so nothing is declared.
    if let Some(secret) = identity_x25519_secret() {
        params.x25519_public_key = Some(hex::encode(
            x25519_dalek::PublicKey::from(secret).as_bytes(),
        ));
        params.declare_sealed_borrow = true;
    }
    hub_directory_svc()
        .register_or_update(db, params)
        .await
        .map(FrbDirectoryConfig::from)
        .map_err(|e| e.to_string())
}

/// Withdraw this installation's registration on the hub (ADR-073 D4).
///
/// The core goes silent first, then asks the hub to delete the profile
/// `node_id` and the relay mailbox `mailbox_uuid`, the two the app read on
/// this device before calling. A registration found here under another id
/// is dropped without a request. Returns `"done"` when the hub holds
/// nothing any more, `"pending"` when it could not be asked (the device is
/// silent all the same: call again later with the same ids), and
/// `"unconfirmed"` when the hub refused every credential of this device
/// (nothing is left here and nothing more can be tried: whether the hub
/// still holds the profile cannot be told). Fails with
/// `"account_signed_in"` while an encrypted account is on this device, and
/// changes nothing then.
///
/// FFI only, on purpose: an HTTP route would let any device of the local
/// network delete this library's registration.
pub async fn withdraw_hub_registration(
    node_id: Option<String>,
    mailbox_uuid: Option<String>,
) -> Result<String, String> {
    use crate::services::hub_withdrawal::{
        HubRegistration, WithdrawalError, WithdrawalOutcome, withdraw,
    };

    let db = hub_db()?;
    let poll_lock = global_app_state().map(|state| state.relay_poll_lock().as_ref());
    let named = HubRegistration {
        node_id,
        mailbox_uuid,
    };
    match withdraw(
        db,
        poll_lock,
        hub_directory_svc(),
        catalog_key_store(),
        &named,
    )
    .await
    {
        Ok(WithdrawalOutcome::Done) => Ok("done".to_string()),
        Ok(WithdrawalOutcome::Pending) => Ok("pending".to_string()),
        Ok(WithdrawalOutcome::Unconfirmed) => Ok("unconfirmed".to_string()),
        Err(WithdrawalError::AccountSignedIn) => Err("account_signed_in".to_string()),
        Err(e @ WithdrawalError::Database(_)) => Err(e.to_string()),
    }
}
