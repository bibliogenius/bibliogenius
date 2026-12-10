//! Integration tests for the 401 auto-recovery path in
//! `HubDirectoryService::register_or_update`.
//!
//! A profile upsert may hit 401 when the local `write_token` drifts away
//! from the hub (reinstall, old build that purged `hub_directory_config`
//! on a same-URL relay re-setup, etc.). If a `recovery_code` is stored
//! locally (migration 064+), the service exchanges it for a fresh
//! `write_token` via `/api/directory/recover` and retries the upsert once
//! so the user never lands in a 401 loop.

use rust_lib_app::db;
use rust_lib_app::services::hub_directory_service::{HubDirectoryService, RegisterParams};
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use serial_test::serial;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn setup_test_db() -> DatabaseConnection {
    // These tests play a library registered on the hub: the hub gate
    // (ADR-073), closed by default, is open for them.
    rust_lib_app::services::hub_gate::set_open(true);
    db::init_db("sqlite::memory:")
        .await
        .expect("Failed to init DB")
}

/// Seed `hub_directory_config` as if the client had previously registered.
async fn seed_directory_config(
    db: &DatabaseConnection,
    node_id: &str,
    write_token: &str,
    recovery_code: Option<&str>,
) {
    let now = chrono::Utc::now().to_rfc3339();
    let rc_sql = match recovery_code {
        Some(rc) => format!("'{}'", rc.replace('\'', "''")),
        None => "NULL".to_string(),
    };
    db.execute(Statement::from_string(
        db.get_database_backend(),
        format!(
            "INSERT INTO hub_directory_config
                 (id, node_id, write_token, is_listed, requires_approval,
                  accept_from, allow_borrowing, recovery_code,
                  created_at, updated_at)
             VALUES
                 (1, '{node_id}', '{write_token}', 0, 1,
                  'everyone', 1, {rc_sql},
                  '{now}', '{now}')"
        ),
    ))
    .await
    .expect("seed hub_directory_config");
}

async fn stored_write_token(db: &DatabaseConnection) -> Option<String> {
    db.query_one(Statement::from_string(
        db.get_database_backend(),
        "SELECT write_token FROM hub_directory_config WHERE id = 1".to_owned(),
    ))
    .await
    .unwrap()
    .and_then(|row| row.try_get::<String>("", "write_token").ok())
}

async fn stored_recovery_code(db: &DatabaseConnection) -> Option<String> {
    db.query_one(Statement::from_string(
        db.get_database_backend(),
        "SELECT recovery_code FROM hub_directory_config WHERE id = 1".to_owned(),
    ))
    .await
    .unwrap()
    .and_then(|row| row.try_get::<String>("", "recovery_code").ok())
}

fn base_params(node_id: &str) -> RegisterParams {
    RegisterParams {
        node_id: node_id.to_string(),
        display_name: "Eve's Library".to_string(),
        is_listed: Some(false),
        requires_approval: Some(true),
        accept_from: "everyone".to_string(),
        allow_borrowing: Some(true),
        ..Default::default()
    }
}

fn profile_json(node_id: &str, write_token: Option<&str>) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "node_id": node_id,
        "display_name": "Eve's Library",
        "description": null,
        "book_count": 70,
        "location_country": null,
        "requires_approval": true,
        "allow_borrowing": true,
        "last_seen_at": null,
        "view_count": 0,
    });
    if let Some(tok) = write_token {
        obj["write_token"] = serde_json::Value::String(tok.to_string());
    }
    obj
}

/// End-to-end self-heal: a stale write_token receives 401, the service
/// exchanges the stored recovery_code for a fresh write_token via
/// `/recover`, retries the upsert with the new Bearer, and persists the
/// new `recovery_code` returned by the hub.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_recovers_on_401_with_local_recovery_code() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    seed_directory_config(&db, node_id, "stale-token", Some("RC-OLD")).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };

    // 1. Initial upsert with the stale Bearer -> 401.
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .and(header("authorization", "Bearer stale-token"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_json(serde_json::json!({ "error": "invalid token" })),
        )
        .expect(1)
        .mount(&hub)
        .await;

    // 2. /recover exchanges RC-OLD for a fresh token + fresh recovery code.
    Mock::given(method("POST"))
        .and(path("/api/directory/recover"))
        .and(body_partial_json(serde_json::json!({
            "node_id": node_id,
            "recovery_code": "RC-OLD",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "node_id": node_id,
            "display_name": "Eve's Library",
            "description": null,
            "book_count": 48,
            "location_country": null,
            "requires_approval": true,
            "allow_borrowing": true,
            "last_seen_at": null,
            "view_count": 0,
            "write_token": "fresh-token",
            "recovery_code": "RC-NEW",
        })))
        .expect(1)
        .mount(&hub)
        .await;

    // 3. Retry upsert with the fresh Bearer -> 200.
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .and(header("authorization", "Bearer fresh-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(profile_json(node_id, None)))
        .expect(1)
        .mount(&hub)
        .await;

    let svc = HubDirectoryService::new();
    let result = svc
        .register_or_update(&db, base_params(node_id))
        .await
        .expect("register_or_update should self-heal via /recover");

    assert_eq!(result.write_token, "fresh-token");
    assert_eq!(result.recovery_code.as_deref(), Some("RC-NEW"));

    assert_eq!(
        stored_write_token(&db).await.as_deref(),
        Some("fresh-token"),
        "new write_token must be persisted locally",
    );
    assert_eq!(
        stored_recovery_code(&db).await.as_deref(),
        Some("RC-NEW"),
        "new recovery_code must replace the burned one",
    );
}

/// The profile update that follows a write token restored from the
/// Keychain on a reinstall sends no flag to the hub and takes the hub's
/// answer as its local copy: a published library stays published on the
/// new installation, whose local row was a default.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_after_keychain_restore_adopts_the_hub_visibility() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    // The local row says unlisted, approval required: a default left by a
    // Keychain import after a purge, not the owner's settings.
    seed_directory_config(&db, node_id, "good-token", Some("RC")).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };

    let mut published = profile_json(node_id, None);
    published["is_listed"] = serde_json::json!(true);
    published["requires_approval"] = serde_json::json!(false);
    published["allow_borrowing"] = serde_json::json!(false);
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .and(header("authorization", "Bearer good-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(published))
        .expect(1)
        .mount(&hub)
        .await;

    let params = RegisterParams {
        is_listed: None,
        requires_approval: None,
        allow_borrowing: None,
        adopt_hub_visibility: true,
        ..base_params(node_id)
    };
    let result = HubDirectoryService::new()
        .register_or_update(&db, params)
        .await
        .expect("register_or_update");

    // Nothing about visibility left the device.
    let request = &hub.received_requests().await.unwrap()[0];
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    assert!(body.get("is_listed").is_none());
    assert!(body.get("requires_approval").is_none());
    assert!(body.get("allow_borrowing").is_none());

    // The local copy now says what the hub holds.
    assert!(result.is_listed);
    assert!(!result.requires_approval);
    assert!(!result.allow_borrowing);
    let stored = HubDirectoryService::get_config(&db).await.unwrap().unwrap();
    assert!(stored.is_listed);
    assert!(!stored.requires_approval);
    assert!(!stored.allow_borrowing);
}

/// Mark the seeded row as one that lived through a confirmed catalog push,
/// which is what tells the owner's settings from the default row a
/// Keychain import writes.
async fn mark_catalog_pushed(db: &DatabaseConnection) {
    db.execute(Statement::from_string(
        db.get_database_backend(),
        "UPDATE hub_directory_config
            SET last_catalog_hash = 'abc', last_catalog_pushed_at = '2026-10-01T00:00:00Z'
          WHERE id = 1"
            .to_owned(),
    ))
    .await
    .expect("mark catalog pushed");
}

/// What the hub answers when it creates a profile: its own defaults
/// (approval required, borrowing off, unlisted) and a fresh write token.
fn created_profile_json(node_id: &str) -> serde_json::Value {
    let mut created = profile_json(node_id, Some("fresh-token"));
    created["is_listed"] = serde_json::json!(false);
    created["requires_approval"] = serde_json::json!(true);
    created["allow_borrowing"] = serde_json::json!(false);
    created["recovery_code"] = serde_json::json!("RC-NEW");
    created
}

fn flagless_params(node_id: &str) -> RegisterParams {
    RegisterParams {
        is_listed: None,
        requires_approval: None,
        allow_borrowing: None,
        ..base_params(node_id)
    }
}

/// ADR-073: the hub removes a profile nobody may read after 30 days of
/// silence. The installation still holds its local copy, so its next
/// flag-less upsert is answered "created", with the hub's defaults. The
/// owner's borrowing and approval settings are sent back right away, so
/// nothing changes for them; the directory listing never is.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_restores_the_owner_settings_when_the_hub_recreated_the_profile() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    // Seeded: unlisted, approval required, borrowing ON.
    seed_directory_config(&db, node_id, "stale-token", Some("RC-OLD")).await;
    mark_catalog_pushed(&db).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };

    // 1. The stale Bearer names no profile any more: the hub registers anew.
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .and(header("authorization", "Bearer stale-token"))
        .respond_with(ResponseTemplate::new(201).set_body_json(created_profile_json(node_id)))
        .expect(1)
        .mount(&hub)
        .await;
    // 2. The settings go back under the fresh token.
    let mut restored = profile_json(node_id, None);
    restored["is_listed"] = serde_json::json!(false);
    restored["requires_approval"] = serde_json::json!(true);
    restored["allow_borrowing"] = serde_json::json!(true);
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .and(header("authorization", "Bearer fresh-token"))
        .and(body_partial_json(serde_json::json!({
            "node_id": node_id,
            "requires_approval": true,
            "allow_borrowing": true,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(restored))
        .expect(1)
        .mount(&hub)
        .await;

    let result = HubDirectoryService::new()
        .register_or_update(&db, flagless_params(node_id))
        .await
        .expect("register_or_update");

    assert!(
        result.allow_borrowing,
        "the owner's borrowing choice survives"
    );
    assert!(result.requires_approval);
    assert!(!result.is_listed);
    assert_eq!(
        stored_write_token(&db).await.as_deref(),
        Some("fresh-token")
    );
    assert_eq!(stored_recovery_code(&db).await.as_deref(), Some("RC-NEW"));

    let requests = hub.received_requests().await.unwrap();
    let second: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert!(
        second.get("is_listed").is_none(),
        "a recreated profile never lists itself again on its own"
    );

    // The hub holds no catalog for a profile it just created: the next
    // push must reach it, whatever the local skip remembers.
    let stored = HubDirectoryService::get_config(&db).await.unwrap().unwrap();
    assert!(stored.last_catalog_hash.is_none());
    assert!(stored.last_catalog_pushed_at.is_none());
}

/// After a reinstall the local row is a default written by the Keychain
/// import (borrowing on), not the owner's settings. Sending it back would
/// turn borrowing on for someone who never asked: the hub's defaults stay.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_does_not_send_back_a_default_local_row() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    // No confirmed push: the row never mirrored the hub.
    seed_directory_config(&db, node_id, "stale-token", None).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .respond_with(ResponseTemplate::new(201).set_body_json(created_profile_json(node_id)))
        .expect(1)
        .mount(&hub)
        .await;

    let result = HubDirectoryService::new()
        .register_or_update(&db, flagless_params(node_id))
        .await
        .expect("register_or_update");

    assert!(!result.allow_borrowing, "the hub default stands");
    assert!(result.requires_approval);
}

/// A failed second request never undoes the registration: the local copy
/// then mirrors what the hub holds, its defaults.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_keeps_the_new_registration_when_restoring_settings_fails() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    seed_directory_config(&db, node_id, "stale-token", Some("RC-OLD")).await;
    mark_catalog_pushed(&db).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .and(header("authorization", "Bearer stale-token"))
        .respond_with(ResponseTemplate::new(201).set_body_json(created_profile_json(node_id)))
        .expect(1)
        .mount(&hub)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .and(header("authorization", "Bearer fresh-token"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&hub)
        .await;

    let result = HubDirectoryService::new()
        .register_or_update(&db, flagless_params(node_id))
        .await
        .expect("the registration itself succeeded");

    // The local copy says what the hub holds, not what was wished for.
    assert!(!result.allow_borrowing);
    assert_eq!(
        stored_write_token(&db).await.as_deref(),
        Some("fresh-token")
    );
}

/// An older hub does not return `is_listed`. The local copy then falls
/// back on what was sent, and on the previous local value when nothing
/// was sent: never on a default that would flip a published library.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_on_a_hub_without_is_listed_falls_back_on_the_sent_then_local_value() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    seed_directory_config(&db, node_id, "good-token", Some("RC")).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    // profile_json carries no is_listed, like a hub predating the field.
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(profile_json(node_id, None)))
        .expect(2)
        .mount(&hub)
        .await;
    let svc = HubDirectoryService::new();

    // Sent: the local copy takes it.
    let listed = svc
        .register_or_update(
            &db,
            RegisterParams {
                is_listed: Some(true),
                ..base_params(node_id)
            },
        )
        .await
        .expect("register with the flag");
    assert!(listed.is_listed);

    // Not sent: the previous local value stays, the default never wins.
    let kept = svc
        .register_or_update(
            &db,
            RegisterParams {
                is_listed: None,
                ..base_params(node_id)
            },
        )
        .await
        .expect("register without the flag");
    assert!(kept.is_listed);
    let stored = HubDirectoryService::get_config(&db).await.unwrap().unwrap();
    assert!(stored.is_listed);
}

/// No recovery_code locally -> we can't self-heal; the 401 must surface
/// verbatim so an admin can intervene (delete hub profile, etc.). This is
/// the pre-migration-064 legacy case and must not regress.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_surfaces_401_when_no_recovery_code() {
    let db = setup_test_db().await;
    let node_id = "2d89e00b-dcd0-4485-82b1-5950888d6c9d";
    seed_directory_config(&db, node_id, "stale-token", None).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };

    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_json(serde_json::json!({ "error": "Valid write_token required" })),
        )
        .expect(1) // recover must NOT be attempted
        .mount(&hub)
        .await;

    let svc = HubDirectoryService::new();
    let err = svc
        .register_or_update(&db, base_params(node_id))
        .await
        .expect_err("register_or_update must not swallow the 401");

    let msg = format!("{err}");
    assert!(msg.contains("401"), "expected 401 to surface, got {msg}");
}

/// Recovery_code is invalid on the hub -> `/recover` 401s. We surface a
/// clear "auto-recovery failed" error so the caller can stop retrying and
/// surface the issue to the user (recovery code was rotated out-of-band,
/// or the profile was deleted server-side).
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_reports_when_recovery_code_is_rejected() {
    let db = setup_test_db().await;
    let node_id = "7193342b-76a9-458d-82ee-e711bea11c7b";
    seed_directory_config(&db, node_id, "stale-token", Some("RC-BAD")).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };

    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&hub)
        .await;

    Mock::given(method("POST"))
        .and(path("/api/directory/recover"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_json(serde_json::json!({ "error": "Invalid recovery code" })),
        )
        .expect(1)
        .mount(&hub)
        .await;

    let svc = HubDirectoryService::new();
    let err = svc
        .register_or_update(&db, base_params(node_id))
        .await
        .expect_err("recovery failure must surface");

    let msg = format!("{err}");
    assert!(msg.contains("401"), "expected 401 in error, got {msg}");
    assert!(
        msg.to_lowercase().contains("auto-recovery"),
        "expected auto-recovery mention, got {msg}"
    );

    // The stale creds must stay in place; /recover didn't rotate them.
    assert_eq!(
        stored_write_token(&db).await.as_deref(),
        Some("stale-token"),
    );
    assert_eq!(stored_recovery_code(&db).await.as_deref(), Some("RC-BAD"));
}

/// Defensive scenario: `/recover` succeeds (fresh token + code persisted)
/// but the retry upsert still returns 401 (hub misbehaving, or the fresh
/// token got immediately revoked). The second 401 must surface as-is — we
/// do not recurse — and the freshly rotated credentials must remain
/// persisted so the next caller authenticates with them instead of
/// re-burning another recovery code.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_does_not_recurse_when_retry_also_fails() {
    let db = setup_test_db().await;
    let node_id = "00000000-0000-0000-0000-00000000dead";
    seed_directory_config(&db, node_id, "stale-token", Some("RC-OLD")).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };

    // Profile upsert always 401, whatever the Bearer. Two hits expected:
    // the initial one with stale-token, and the retry with fresh-token.
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .respond_with(ResponseTemplate::new(401))
        .expect(2)
        .mount(&hub)
        .await;

    // /recover genuinely rotates the creds server-side.
    Mock::given(method("POST"))
        .and(path("/api/directory/recover"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "node_id": node_id,
            "display_name": "Test",
            "description": null,
            "book_count": 0,
            "location_country": null,
            "requires_approval": true,
            "allow_borrowing": true,
            "last_seen_at": null,
            "view_count": 0,
            "write_token": "fresh-token",
            "recovery_code": "RC-NEW",
        })))
        .expect(1)
        .mount(&hub)
        .await;

    let svc = HubDirectoryService::new();
    let err = svc
        .register_or_update(&db, base_params(node_id))
        .await
        .expect_err("second 401 must surface");

    let msg = format!("{err}");
    assert!(msg.contains("401"), "expected 401 in error, got {msg}");

    // Rotation did happen; do not revert it. Next caller must use the
    // fresh credentials rather than replaying the already-burned RC-OLD.
    assert_eq!(
        stored_write_token(&db).await.as_deref(),
        Some("fresh-token"),
        "rotated write_token must survive the retry failure",
    );
    assert_eq!(
        stored_recovery_code(&db).await.as_deref(),
        Some("RC-NEW"),
        "rotated recovery_code must survive the retry failure",
    );
}

// ---------------------------------------------------------------------------
// Visibility flags: only the owner opens, a hub answer may only close
// ---------------------------------------------------------------------------

/// Overwrite the local visibility flags of the seeded row.
async fn set_local_visibility(db: &DatabaseConnection, listed: bool, requires_approval: bool) {
    db.execute(Statement::from_string(
        db.get_database_backend(),
        format!(
            "UPDATE hub_directory_config
                SET is_listed = {}, requires_approval = {}
              WHERE id = 1",
            i32::from(listed),
            i32::from(requires_approval),
        ),
    ))
    .await
    .expect("set local visibility");
}

fn public_profile_json(node_id: &str, write_token: Option<&str>) -> serde_json::Value {
    let mut profile = profile_json(node_id, write_token);
    profile["is_listed"] = serde_json::json!(true);
    profile["requires_approval"] = serde_json::json!(false);
    profile
}

async fn assert_stored_private(db: &DatabaseConnection) {
    let stored = HubDirectoryService::get_config(db).await.unwrap().unwrap();
    assert!(!stored.is_listed, "stored copy must stay unlisted");
    assert!(
        stored.requires_approval,
        "stored copy must keep approval required"
    );
}

/// A profile update that sets no visibility flag (rename, relay refresh)
/// on a library the owner keeps private: whatever the hub answers, the
/// local copy stays private.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_without_flags_never_opens_a_private_library() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    seed_directory_config(&db, node_id, "good-token", Some("RC")).await;
    mark_catalog_pushed(&db).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(public_profile_json(node_id, None)))
        .expect(1)
        .mount(&hub)
        .await;

    let result = HubDirectoryService::new()
        .register_or_update(&db, flagless_params(node_id))
        .await
        .expect("register_or_update");

    assert!(!result.is_listed);
    assert!(result.requires_approval);
    assert_stored_private(&db).await;
}

/// The owner chose "private" in the settings: the hub cannot answer
/// "public" and have the local copy believe it.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_with_private_flags_ignores_a_public_answer() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    seed_directory_config(&db, node_id, "good-token", Some("RC")).await;
    set_local_visibility(&db, true, false).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(public_profile_json(node_id, None)))
        .expect(1)
        .mount(&hub)
        .await;

    // base_params sends is_listed = false, requires_approval = true.
    let result = HubDirectoryService::new()
        .register_or_update(&db, base_params(node_id))
        .await
        .expect("register_or_update");

    assert!(!result.is_listed);
    assert!(result.requires_approval);
    assert_stored_private(&db).await;
}

/// The owner publishes: the flags were sent, the hub confirms, the local
/// copy opens.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_with_public_flags_opens_the_library() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    seed_directory_config(&db, node_id, "good-token", Some("RC")).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(public_profile_json(node_id, None)))
        .expect(1)
        .mount(&hub)
        .await;

    let result = HubDirectoryService::new()
        .register_or_update(
            &db,
            RegisterParams {
                is_listed: Some(true),
                requires_approval: Some(false),
                ..base_params(node_id)
            },
        )
        .await
        .expect("register_or_update");

    assert!(result.is_listed);
    assert!(!result.requires_approval);
}

/// A public library stays public through a flag-less update: the hub keeps
/// the owner's settings and the local copy keeps them too.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_without_flags_keeps_a_public_library_public() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    seed_directory_config(&db, node_id, "good-token", Some("RC")).await;
    set_local_visibility(&db, true, false).await;
    mark_catalog_pushed(&db).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(public_profile_json(node_id, None)))
        .expect(1)
        .mount(&hub)
        .await;

    let result = HubDirectoryService::new()
        .register_or_update(&db, flagless_params(node_id))
        .await
        .expect("register_or_update");

    assert!(result.is_listed);
    assert!(!result.requires_approval);
}

/// The hub answers "unlisted, approval required" to a public library: the
/// local copy closes with it, so the catalog is no longer pushed in clear.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn register_without_flags_follows_a_hub_that_closes() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    seed_directory_config(&db, node_id, "good-token", Some("RC")).await;
    set_local_visibility(&db, true, false).await;
    mark_catalog_pushed(&db).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    let mut closed = profile_json(node_id, None);
    closed["is_listed"] = serde_json::json!(false);
    closed["requires_approval"] = serde_json::json!(true);
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(closed))
        .expect(1)
        .mount(&hub)
        .await;

    let result = HubDirectoryService::new()
        .register_or_update(&db, flagless_params(node_id))
        .await
        .expect("register_or_update");

    assert!(!result.is_listed);
    assert!(result.requires_approval);
    assert_stored_private(&db).await;
}

/// A 401 sends the core through `/recover`: neither the recovery answer
/// nor the retried upsert may open a private library.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn recovery_after_401_never_opens_a_private_library() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    seed_directory_config(&db, node_id, "stale-token", Some("RC-OLD")).await;
    mark_catalog_pushed(&db).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .and(header("authorization", "Bearer stale-token"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&hub)
        .await;
    let mut recovered = public_profile_json(node_id, Some("fresh-token"));
    recovered["recovery_code"] = serde_json::json!("RC-NEW");
    Mock::given(method("POST"))
        .and(path("/api/directory/recover"))
        .respond_with(ResponseTemplate::new(200).set_body_json(recovered))
        .expect(1)
        .mount(&hub)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .and(header("authorization", "Bearer fresh-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(public_profile_json(node_id, None)))
        .expect(1)
        .mount(&hub)
        .await;

    let result = HubDirectoryService::new()
        .register_or_update(&db, flagless_params(node_id))
        .await
        .expect("register_or_update");

    assert!(!result.is_listed);
    assert!(result.requires_approval);
    assert_stored_private(&db).await;
}

/// `/recover` called on its own (the app's 401 handling) keeps the local
/// flags closed when the hub answers "public".
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn recover_never_opens_a_private_library() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    seed_directory_config(&db, node_id, "stale-token", Some("RC-OLD")).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    let mut recovered = public_profile_json(node_id, Some("fresh-token"));
    recovered["recovery_code"] = serde_json::json!("RC-NEW");
    Mock::given(method("POST"))
        .and(path("/api/directory/recover"))
        .respond_with(ResponseTemplate::new(200).set_body_json(recovered))
        .expect(1)
        .mount(&hub)
        .await;

    let result = HubDirectoryService::new()
        .recover(&db, node_id, "RC-OLD")
        .await
        .expect("recover");

    assert!(!result.is_listed);
    assert!(result.requires_approval);
    assert_stored_private(&db).await;
}

/// A profile the hub recreated gets the owner's settings back; an answer
/// that drops "approval required" does not reach the local copy.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn restoring_settings_after_recreation_never_drops_approval() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    seed_directory_config(&db, node_id, "stale-token", Some("RC-OLD")).await;
    mark_catalog_pushed(&db).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    let mut created = created_profile_json(node_id);
    // Borrowing differs from the local row, so the settings go back.
    created["allow_borrowing"] = serde_json::json!(false);
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .and(header("authorization", "Bearer stale-token"))
        .respond_with(ResponseTemplate::new(201).set_body_json(created))
        .expect(1)
        .mount(&hub)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .and(header("authorization", "Bearer fresh-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(public_profile_json(node_id, None)))
        .expect(1)
        .mount(&hub)
        .await;

    let result = HubDirectoryService::new()
        .register_or_update(&db, flagless_params(node_id))
        .await
        .expect("register_or_update");

    assert!(!result.is_listed);
    assert!(result.requires_approval);
    assert_stored_private(&db).await;
}

/// The owner had dropped approval: a profile the hub recreated with its
/// defaults gets that choice back, and the local copy keeps it.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn restoring_settings_after_recreation_keeps_an_open_choice() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    seed_directory_config(&db, node_id, "stale-token", Some("RC-OLD")).await;
    set_local_visibility(&db, false, false).await;
    mark_catalog_pushed(&db).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .and(header("authorization", "Bearer stale-token"))
        .respond_with(ResponseTemplate::new(201).set_body_json(created_profile_json(node_id)))
        .expect(1)
        .mount(&hub)
        .await;
    let mut restored = profile_json(node_id, None);
    restored["is_listed"] = serde_json::json!(false);
    restored["requires_approval"] = serde_json::json!(false);
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .and(header("authorization", "Bearer fresh-token"))
        .and(body_partial_json(
            serde_json::json!({ "requires_approval": false }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(restored))
        .expect(1)
        .mount(&hub)
        .await;

    let result = HubDirectoryService::new()
        .register_or_update(&db, flagless_params(node_id))
        .await
        .expect("register_or_update");

    assert!(!result.requires_approval);
    assert!(!result.is_listed);
}

/// Adopting the hub's flags never overrides a flag the call itself sends:
/// an owner setting stays the owner's, and the answer may only close it.
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn adopting_the_hub_visibility_never_overrides_a_sent_flag() {
    let db = setup_test_db().await;
    let node_id = "26e4b4d9-acff-42cb-8b25-0bf32457a232";
    seed_directory_config(&db, node_id, "good-token", Some("RC")).await;

    let hub = MockServer::start().await;
    unsafe { std::env::set_var("HUB_URL", hub.uri()) };
    Mock::given(method("POST"))
        .and(path("/api/directory/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(public_profile_json(node_id, None)))
        .expect(1)
        .mount(&hub)
        .await;

    // base_params sends is_listed = false, requires_approval = true.
    let result = HubDirectoryService::new()
        .register_or_update(
            &db,
            RegisterParams {
                adopt_hub_visibility: true,
                ..base_params(node_id)
            },
        )
        .await
        .expect("register_or_update");

    assert!(!result.is_listed);
    assert!(result.requires_approval);
    assert_stored_private(&db).await;
}
