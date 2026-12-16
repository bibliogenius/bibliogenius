//! The catalogue is not readable on the Wi-Fi before pairing, unless the owner
//! opts in (ADR-051, catalogue amendment).
//!
//! A plaintext request carries no identity, so the routes cannot tell a paired
//! library from a stranger: closed means closed to every host on the network.
//! Paired libraries read the catalogue through the encrypted endpoint instead.
//! The device itself stays served, because the "what others see" preview reads
//! the same route over loopback, on purpose without a token.

use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use rust_lib_app::api::api_router;
use rust_lib_app::db;
use rust_lib_app::models::{book, installation_profile};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use serde_json::{Value, json};
use std::net::SocketAddr;
use tower::ServiceExt;

const LOOPBACK: &str = "127.0.0.1:54321";
const LAN_HOST: &str = "192.168.1.50:54321";
const SHARE_FLAG: &str = "share_catalogue_before_pairing";

async fn setup_db() -> DatabaseConnection {
    db::init_db("sqlite::memory:")
        .await
        .expect("init_db in memory")
}

async fn set_modules(db: &DatabaseConnection, modules: &[&str]) {
    let now = chrono::Utc::now().to_rfc3339();
    let modules = json!(modules).to_string();
    match installation_profile::Entity::find_by_id(1)
        .one(db)
        .await
        .expect("profile query")
    {
        Some(existing) => {
            let mut active: installation_profile::ActiveModel = existing.into();
            active.enabled_modules = Set(modules);
            active.update(db).await.expect("update profile");
        }
        None => {
            installation_profile::ActiveModel {
                id: Set(1),
                profile_type: Set("individual".to_string()),
                enabled_modules: Set(modules),
                theme: Set(None),
                avatar_config: Set(None),
                api_keys: Set(None),
                created_at: Set(now.clone()),
                updated_at: Set(now),
            }
            .insert(db)
            .await
            .expect("insert profile");
        }
    }
}

async fn insert_annotated_book(db: &DatabaseConnection) -> String {
    let now = chrono::Utc::now().to_rfc3339();
    book::ActiveModel {
        title: Set("Martin Eden".to_string()),
        owned: Set(true),
        private: Set(false),
        reading_status: Set("reading".to_string()),
        user_rating: Set(Some(9)),
        price: Set(Some(19.90)),
        cataloguing_notes: Set(Some("Personal thoughts".to_string())),
        finished_reading_at: Set(Some("2026-03-01".to_string())),
        started_reading_at: Set(Some("2026-02-15".to_string())),
        created_at: Set(now.clone()),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert book")
    .id
}

async fn call(
    db: &DatabaseConnection,
    method: &str,
    uri: &str,
    from: &str,
    origin: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(origin) = origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    let body = if method == "POST" {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        Body::from(r#"{"query":"Martin"}"#)
    } else {
        Body::empty()
    };
    let mut request = builder.body(body).expect("request");
    request
        .extensions_mut()
        .insert(ConnectInfo(from.parse::<SocketAddr>().expect("address")));

    let response = api_router(db.clone())
        .oneshot(request)
        .await
        .expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The routes the setting governs, for one book.
fn catalogue_routes(book_id: &str) -> Vec<(&'static str, String)> {
    vec![
        ("GET", "/books".to_string()),
        ("GET", format!("/books/{book_id}")),
        ("POST", "/peers/search".to_string()),
    ]
}

#[tokio::test]
async fn the_catalogue_is_closed_to_the_network_by_default() {
    let db = setup_db().await;
    let id = insert_annotated_book(&db).await;

    for (method, uri) in catalogue_routes(&id) {
        let (status, body) = call(&db, method, &uri, LAN_HOST, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_eq!(body["error"], "catalogue_not_shared", "{method} {uri}");
    }
}

#[tokio::test]
async fn the_device_itself_is_served_without_a_token() {
    let db = setup_db().await;
    let id = insert_annotated_book(&db).await;

    for (method, uri) in catalogue_routes(&id) {
        let (status, _) = call(&db, method, &uri, LOOPBACK, None).await;
        assert_eq!(status, StatusCode::OK, "{method} {uri}");
    }
}

#[tokio::test]
async fn a_web_page_open_on_the_device_is_refused() {
    let db = setup_db().await;
    let (status, _) = call(&db, "GET", "/books", LOOPBACK, Some("https://evil.example")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_setting_applies_both_ways_without_a_restart() {
    let db = setup_db().await;
    let id = insert_annotated_book(&db).await;

    set_modules(&db, &["network", SHARE_FLAG]).await;
    for (method, uri) in catalogue_routes(&id) {
        let (status, _) = call(&db, method, &uri, LAN_HOST, None).await;
        assert_eq!(status, StatusCode::OK, "opted in: {method} {uri}");
    }

    set_modules(&db, &["network"]).await;
    let (status, _) = call(&db, "GET", "/books", LAN_HOST, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "opted out again");
}

#[tokio::test]
async fn pairing_and_covers_do_not_depend_on_the_setting() {
    let db = setup_db().await;
    let id = insert_annotated_book(&db).await;

    let (status, _) = call(&db, "GET", "/config", LAN_HOST, None).await;
    assert_eq!(status, StatusCode::OK, "the handshake reads /config");

    // The book has no cover, so the handler answers 404: what matters is that
    // the request reaches it. Paired libraries fetch photographed covers here.
    let (status, _) = call(&db, "GET", &format!("/books/{id}/cover"), LAN_HOST, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_search_answer_never_carries_personal_annotations() {
    let db = setup_db().await;
    insert_annotated_book(&db).await;
    set_modules(&db, &[SHARE_FLAG]).await;

    let (status, body) = call(&db, "POST", "/peers/search", LAN_HOST, None).await;

    assert_eq!(status, StatusCode::OK);
    let found = &body.as_array().expect("array")[0];
    assert_eq!(found["title"], "Martin Eden");
    for field in [
        "reading_status",
        "user_rating",
        "price",
        "cataloguing_notes",
        "finished_reading_at",
        "started_reading_at",
    ] {
        assert!(found[field].is_null(), "{field} leaked: {}", found[field]);
    }
}
