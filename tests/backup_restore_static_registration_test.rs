//! A restore must not leave cr-sqlite registered for the whole process.
//!
//! On the static build the extension is a SQLite auto-extension: registered,
//! it loads on every connection opened afterwards, and it cannot load on a
//! read-only one. A signed-out process that demotes the replicated tables of
//! an archive needs it on that single connection only.
//!
//! One test, alone in its file: the registration is process-wide, so any other
//! test that opens a library in sync mode would make it permanent.
#![cfg(all(feature = "account_sync", feature = "crsqlite-static"))]

use rust_lib_app::api::backup::{RestoreMode, UnlockKind, restore_backup, write_backup};
use rust_lib_app::db;
use rust_lib_app::infrastructure::crsqlite_crr::{crrs_present, finalize_and_close, setup_crrs};
use rust_lib_app::infrastructure::crsqlite_static::register_scoped;
use sea_orm::{ConnectOptions, ConnectionTrait, Database, Statement};
use tempfile::TempDir;

const LIBRARY_UUID: &str = "550e8400-e29b-41d4-a716-446655440000";
const SECRET: &[u8] = b"correct horse battery staple";

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_leaves_the_process_connections_plain() {
    let tmp = TempDir::new().unwrap();

    // An archive whose tables are replicated, made without registering
    // cr-sqlite for good: one pinned connection, opened under a guard.
    let source_path = tmp.path().join("source.sqlite");
    let source_url = format!("sqlite://{}?mode=rwc", source_path.display());
    db::init_db(&source_url)
        .await
        .unwrap()
        .close()
        .await
        .unwrap();
    let archive = tmp.path().join("replicated.bgbackup");
    {
        let _registration = register_scoped();
        let mut opts = ConnectOptions::new(source_url.clone());
        opts.max_connections(1).min_connections(1);
        let source = Database::connect(opts).await.unwrap();
        setup_crrs(&source).await.unwrap();
        let covers = tmp.path().join("covers-src");
        std::fs::create_dir_all(&covers).unwrap();
        write_backup(
            &source,
            &archive,
            SECRET,
            UnlockKind::Passphrase,
            LIBRARY_UUID,
            None,
            "{}",
            &covers,
        )
        .await
        .expect("write_backup");
        finalize_and_close(source).await.unwrap();
    }

    let live_path = tmp.path().join("live.sqlite");
    let live_url = format!("sqlite://{}?mode=rwc", live_path.display());
    db::init_db(&live_url).await.unwrap().close().await.unwrap();
    let cover_dir = tmp.path().join("live-covers");
    std::fs::create_dir_all(&cover_dir).unwrap();

    restore_backup(
        &archive,
        SECRET,
        RestoreMode::Replace,
        false,
        Some(LIBRARY_UUID.to_string()),
        &live_path,
        &cover_dir,
    )
    .await
    .expect("replace");

    // Read-only: the connection cr-sqlite cannot load on.
    let read_only = Database::connect(format!("sqlite://{}?mode=ro", live_path.display()))
        .await
        .expect("a read-only connection must still open after a restore");
    assert!(!crrs_present(&read_only).await.unwrap());
    let crsql = read_only
        .query_one(Statement::from_string(
            read_only.get_database_backend(),
            "SELECT crsql_db_version()".to_owned(),
        ))
        .await;
    assert!(
        crsql.is_err(),
        "cr-sqlite must not be loaded on a connection opened after the restore"
    );
    read_only.close().await.unwrap();
}
