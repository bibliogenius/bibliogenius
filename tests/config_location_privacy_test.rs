//! `GET /api/config` is a public route (ADR-051 allow-list): any host on the
//! LAN can call it without credentials. The library's coordinates must only
//! leave the device when the owner chose to share them; filtering on the
//! receiving peer is not enough, since a stranger simply ignores the flag.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use rust_lib_app::db;
use rust_lib_app::infrastructure::AppState;
use rust_lib_app::models::library_config;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use serde_json::Value;
use tower::ServiceExt;

async fn setup_db() -> DatabaseConnection {
    db::init_db("sqlite::memory:")
        .await
        .expect("init_db in memory")
}

async fn set_location(db: &DatabaseConnection, share_location: bool) {
    let existing = library_config::Entity::find_by_id(1)
        .one(db)
        .await
        .expect("load library_config")
        .expect("library_config row seeded by migration 001");
    let mut active: library_config::ActiveModel = existing.into();
    active.latitude = Set(Some(48.9226));
    active.longitude = Set(Some(2.2522));
    active.share_location = Set(Some(share_location));
    active.update(db).await.expect("update library_config");
}

async fn get_config(db: DatabaseConnection) -> Value {
    let app = axum::Router::new()
        .route(
            "/api/config",
            axum::routing::get(rust_lib_app::api::setup::get_config),
        )
        .with_state(AppState::new(db));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/config")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn config_omits_coordinates_when_location_is_not_shared() {
    let db = setup_db().await;
    set_location(&db, false).await;

    let body = get_config(db).await;

    assert_eq!(body["share_location"], Value::Bool(false));
    assert!(body["latitude"].is_null(), "latitude leaked: {body}");
    assert!(body["longitude"].is_null(), "longitude leaked: {body}");
}

#[tokio::test]
async fn config_returns_coordinates_when_location_is_shared() {
    let db = setup_db().await;
    set_location(&db, true).await;

    let body = get_config(db).await;

    assert_eq!(body["share_location"], Value::Bool(true));
    // Individual profiles are rounded to two decimals (about 1 km).
    assert_eq!(body["latitude"].as_f64(), Some(48.92));
    assert_eq!(body["longitude"].as_f64(), Some(2.25));
}
