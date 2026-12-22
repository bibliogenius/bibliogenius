//! `GET /api/config` is a public route (ADR-051 allow-list): any host on the
//! network can call it without credentials, and a plaintext request carries no
//! identity. The relay address, the mailbox id and its write token therefore
//! leave through it only towards this device, whose app reads them over
//! loopback to build its invitation and its handshake. Paired libraries get
//! them through the invitation, the handshake answer or the encrypted
//! endpoint, which knows who is asking.

use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use rust_lib_app::api::api_router;
use rust_lib_app::db;
use rust_lib_app::models::relay_config;
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
use serde_json::Value;
use std::net::SocketAddr;
use tower::ServiceExt;

const LOOPBACK: &str = "127.0.0.1:54321";
const LAN_HOST: &str = "192.168.1.50:54321";
const RELAY_URL: &str = "https://hub.example.org";
const MAILBOX: &str = "11111111-2222-3333-4444-555555555555";
const WRITE_TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const READ_TOKEN: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const RELAY_FIELDS: [&str; 3] = ["relay_url", "mailbox_id", "relay_write_token"];

async fn setup_db_with_relay() -> DatabaseConnection {
    let db = db::init_db("sqlite::memory:")
        .await
        .expect("init_db in memory");
    relay_config::ActiveModel {
        id: Set(1),
        relay_url: Set(RELAY_URL.to_string()),
        mailbox_uuid: Set(MAILBOX.to_string()),
        read_token: Set(READ_TOKEN.to_string()),
        write_token: Set(WRITE_TOKEN.to_string()),
        created_at: Set(chrono::Utc::now().to_rfc3339()),
    }
    .insert(&db)
    .await
    .expect("insert relay config");
    db
}

/// The raw `/config` answer for a caller at `from`; `None` sends the request
/// without any caller address.
async fn get_config(db: &DatabaseConnection, from: Option<&str>, origin: Option<&str>) -> String {
    let mut builder = Request::builder().method("GET").uri("/config");
    if let Some(origin) = origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    let mut request = builder.body(Body::empty()).expect("request");
    if let Some(from) = from {
        request
            .extensions_mut()
            .insert(ConnectInfo(from.parse::<SocketAddr>().expect("address")));
    }

    let response = api_router(db.clone())
        .oneshot(request)
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    String::from_utf8(bytes.to_vec()).expect("utf-8 body")
}

/// Fails when the answer carries any relay credential, under any field name.
fn assert_no_relay_credentials(raw: &str, caller: &str) {
    let body: Value = serde_json::from_str(raw).expect("json body");
    for field in RELAY_FIELDS {
        assert!(
            body.get(field).is_none_or(Value::is_null),
            "{field} served to {caller}"
        );
    }
    for secret in [WRITE_TOKEN, MAILBOX, RELAY_URL, READ_TOKEN] {
        assert!(!raw.contains(secret), "a relay value served to {caller}");
    }
}

#[tokio::test]
async fn a_network_host_gets_no_relay_credentials() {
    let db = setup_db_with_relay().await;

    let raw = get_config(&db, Some(LAN_HOST), None).await;

    assert_no_relay_credentials(&raw, "a network host");
    // The rest of the answer still serves the pairing handshake.
    let body: Value = serde_json::from_str(&raw).expect("json body");
    assert!(body.get("library_name").is_some());
}

#[tokio::test]
async fn this_device_gets_its_relay_credentials() {
    let db = setup_db_with_relay().await;

    let raw = get_config(&db, Some(LOOPBACK), None).await;

    let body: Value = serde_json::from_str(&raw).expect("json body");
    assert_eq!(body["relay_url"], RELAY_URL);
    assert_eq!(body["mailbox_id"], MAILBOX);
    assert_eq!(body["relay_write_token"], WRITE_TOKEN);
    assert!(!raw.contains(READ_TOKEN), "the read token never leaves");
}

#[tokio::test]
async fn a_browser_page_on_this_device_gets_no_relay_credentials() {
    let db = setup_db_with_relay().await;

    let raw = get_config(&db, Some(LOOPBACK), Some("https://evil.example")).await;

    assert_no_relay_credentials(&raw, "a browser page");
}

#[tokio::test]
async fn a_caller_without_an_address_gets_no_relay_credentials() {
    let db = setup_db_with_relay().await;

    let raw = get_config(&db, None, None).await;

    assert_no_relay_credentials(&raw, "a caller without an address");
}
