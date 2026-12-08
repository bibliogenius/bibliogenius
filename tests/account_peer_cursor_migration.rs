//! Migration 109 (`account_peer_cursor`) against the store that reads it.
//!
//! The account sync engine's unit test recreates the table by hand; this one
//! drives the real `run_migrations`, so the store's SQL and the migration's
//! schema cannot drift apart, and a second boot keeps the recorded cursors.

use rust_lib_app::db;
use rust_lib_app::services::account_sync_engine::{DbSyncStateStore, PeerCursor, SyncStateStore};
use sea_orm::{ConnectOptions, Database, DatabaseConnection};

async fn single_conn() -> DatabaseConnection {
    // One connection, so the in-memory database persists across queries.
    let mut opts = ConnectOptions::new("sqlite::memory:".to_owned());
    opts.max_connections(1).min_connections(1);
    Database::connect(opts).await.expect("connect")
}

#[tokio::test]
async fn migration_109_stores_peer_cursors_and_survives_a_second_boot() {
    let db = single_conn().await;
    db::run_migrations(&db).await.expect("run_migrations");

    let store = DbSyncStateStore::new(db.clone());
    let at_b = PeerCursor {
        row_version: 12,
        cover_hlc: 1_700_000_000,
    };
    store
        .set_peer_cursor("acct-1", "devB", at_b)
        .await
        .expect("set_peer_cursor");

    // A second boot runs every migration again: the table is kept, not rebuilt.
    db::run_migrations(&db).await.expect("run_migrations again");
    assert_eq!(store.peer_cursor("acct-1", "devB").await.unwrap(), at_b);

    store.reset_peer_cursors("acct-1").await.unwrap();
    assert_eq!(
        store.peer_cursor("acct-1", "devB").await.unwrap(),
        PeerCursor::default()
    );
}
