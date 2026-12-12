//! Reading a cover photo stored on the hub (ADR-077, "Reader").
//!
//! A cover address of the configured hub is fetched and, when the body is an
//! encrypted blob (`BGK1`), opened with the cover key of the library. A clear
//! JPEG passes through unchanged, so the caller does not need to know which
//! kind it will get.
//!
//! Three outcomes are told apart, because the image cache of the app treats
//! them differently:
//! - the hub answers 404: the cover was withdrawn ([`HubCoverUnread::Withdrawn`]);
//! - the blob cannot be opened with what this reader holds (no key, another
//!   key id, a blob too short or broken): [`HubCoverUnread::NotOpenable`];
//! - anything else (hub gate closed, hub unreachable, another status, bytes
//!   that are neither a JPEG nor a blob): [`HubCoverUnread::Unavailable`].
//!
//! In the last two cases the caller may ask the paired peer on the local
//! network (D6); never after a withdrawal.
//!
//! The cover key of each followed library is kept in memory for the run
//! ([`ReaderCoverKeys`]): zeroized on drop, never written to disk (rule A1),
//! asked from the hub again at most once per library per minute, and
//! dropped as soon as the registration they were obtained under is gone.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use url::Url;
use x25519_dalek::StaticSecret;

use crate::crypto::catalog_key::CatalogKey;
use crate::crypto::cover_blob::{CoverKey, is_cover_blob, key_id_of_blob};
use crate::models::peer;

use super::hub_directory_service::{HubDirectoryError, HubDirectoryService};

/// The first bytes of every JPEG.
pub(crate) const JPEG_MAGIC: &[u8] = &[0xff, 0xd8, 0xff];

/// The most a cover body may weigh. The hub caps a cover at 102 400 bytes;
/// this leaves room for that cap to move without letting an answer of any
/// size into memory.
pub(crate) const MAX_HUB_COVER_BYTES: usize = 512 * 1024;

/// How long the hub is left alone, for one library, after its key was asked.
const KEY_ASK_PAUSE: Duration = Duration::from_secs(60);

/// Above this many remembered libraries, those that hold no key and whose
/// pause is over are forgotten, so the memory cannot grow without bound.
const MAX_REMEMBERED_LIBRARIES: usize = 512;

/// The two identifiers a hub cover address names: the library and the book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubCoverAddress {
    pub node_id: String,
    pub book_id: String,
}

/// Why a hub cover could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubCoverUnread {
    /// Not the address of a cover on the configured hub: nothing was sent.
    NotAHubCover,
    /// The hub answered 404: the cover was withdrawn.
    Withdrawn,
    /// An encrypted cover this reader cannot open for now.
    NotOpenable,
    /// The hub did not give a cover for now.
    Unavailable,
}

/// Whether `id` can stand as one path segment of a request: letters, digits
/// and dashes only (a uuid or an integer), so it can neither leave the path
/// it is placed in nor carry a query.
pub(crate) fn is_plain_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

impl HubCoverAddress {
    /// Reads the two identifiers of `address` when it is a cover address of
    /// the hub at `hub_base`, `None` otherwise. The query (`?v=`) is ignored;
    /// the identifiers are taken byte for byte, without case folding.
    pub fn parse(address: &str, hub_base: &str) -> Option<Self> {
        let hub = Url::parse(hub_base).ok()?;
        let url = Url::parse(address).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || url.scheme() != hub.scheme()
            || url.host() != hub.host()
            || url.port_or_known_default() != hub.port_or_known_default()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let (node_id, book_id) = url
            .path()
            .strip_prefix(hub.path().trim_end_matches('/'))?
            .strip_prefix("/api/directory/")?
            .split_once("/covers/")?;
        (is_plain_id(node_id) && is_plain_id(book_id)).then(|| Self {
            node_id: node_id.to_string(),
            book_id: book_id.to_string(),
        })
    }
}

#[derive(Default)]
struct Library {
    key: Option<Arc<CoverKey>>,
    asked_at: Option<SystemTime>,
}

/// The cover keys of the followed libraries, for the run.
#[derive(Default)]
pub(crate) struct ReaderCoverKeys {
    /// One question to the hub at a time: the others wait for its answer.
    asking: tokio::sync::Mutex<()>,
    libraries: std::sync::Mutex<HashMap<String, Library>>,
    /// The node id of the registration the keys were obtained under.
    held_for: std::sync::Mutex<Option<String>>,
}

/// How long ago `at` was. A clock set back makes it 0: the pause is kept.
fn age(at: SystemTime) -> Duration {
    SystemTime::now().duration_since(at).unwrap_or_default()
}

impl Library {
    fn pause_is_over(&self) -> bool {
        self.asked_at.is_none_or(|at| age(at) >= KEY_ASK_PAUSE)
    }
}

impl ReaderCoverKeys {
    fn libraries(&self) -> std::sync::MutexGuard<'_, HashMap<String, Library>> {
        // A poisoned lock only means a panic elsewhere: the map itself holds
        // no half-written state.
        self.libraries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Drops every key and every pause.
    fn forget(&self) {
        self.libraries().clear();
    }

    /// Keeps the keys only while this library is registered on the hub as
    /// `reader_node_id`, the registration they were obtained under: without
    /// a registration, or under another one, they are dropped. The check is
    /// made at each read because the registration can be purged by another
    /// instance of the service than the one that holds the keys.
    fn keep_only_for(&self, reader_node_id: Option<&str>) {
        let mut held_for = self
            .held_for
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if held_for.as_deref() != reader_node_id {
            self.forget();
            *held_for = reader_node_id.map(str::to_string);
        }
    }

    /// The key held for `node_id`, when it is the one named `key_id_hex`.
    fn key_named(&self, node_id: &str, key_id_hex: &str) -> Option<Arc<CoverKey>> {
        self.libraries()
            .get(node_id)
            .and_then(|library| library.key.clone())
            .filter(|key| key.key_id_hex() == key_id_hex)
    }

    /// Whether the hub may be asked for the key of `node_id` now.
    fn may_ask(&self, node_id: &str) -> bool {
        self.libraries()
            .get(node_id)
            .is_none_or(Library::pause_is_over)
    }

    /// Starts the pause of `node_id`: the hub is being asked for its key.
    fn stamp_ask(&self, node_id: &str) {
        let mut libraries = self.libraries();
        if libraries.len() >= MAX_REMEMBERED_LIBRARIES {
            libraries.retain(|_, library| library.key.is_some() || !library.pause_is_over());
        }
        libraries.entry(node_id.to_string()).or_default().asked_at = Some(SystemTime::now());
    }

    /// Replaces the keys held with those the hub just listed: a library the
    /// list no longer gives a key for loses the one it had. Pauses are kept.
    fn store_answer(&self, mut listed: HashMap<String, Arc<CoverKey>>) {
        let mut libraries = self.libraries();
        for (node_id, library) in libraries.iter_mut() {
            library.key = listed.remove(node_id);
        }
        for (node_id, key) in listed {
            libraries.entry(node_id).or_default().key = Some(key);
        }
    }

    #[cfg(test)]
    fn holds_key(&self, node_id: &str) -> bool {
        self.libraries()
            .get(node_id)
            .is_some_and(|library| library.key.is_some())
    }

    #[cfg(test)]
    fn remembered(&self) -> usize {
        self.libraries().len()
    }

    /// Dates the last question about `node_id` this far in the past.
    #[cfg(test)]
    fn backdate_ask(&self, node_id: &str, by: Duration) {
        self.libraries()
            .entry(node_id.to_string())
            .or_default()
            .asked_at = Some(SystemTime::now() - by);
    }
}

impl HubDirectoryService {
    /// The identifiers of a cover address, when it is one of the configured
    /// hub. Only compares addresses: nothing is sent, so the hub gate
    /// (ADR-073) is not consulted here. [`Self::read_hub_cover`] is gated.
    pub fn hub_cover_address(address: &str) -> Result<HubCoverAddress, HubCoverUnread> {
        let hub_url = Self::hub_base_url().map_err(|_| HubCoverUnread::Unavailable)?;
        HubCoverAddress::parse(address, &hub_url).ok_or(HubCoverUnread::NotAHubCover)
    }

    /// Fetches one cover from the hub and returns its JPEG, decrypted when
    /// the hub holds it encrypted. Never returns bytes that do not start
    /// with the JPEG magic.
    ///
    /// The request is built from the configured hub and the two identifiers
    /// alone: nothing else of the address the caller gave is sent.
    pub async fn read_hub_cover(
        &self,
        db: &DatabaseConnection,
        reader_x25519_secret: Option<&StaticSecret>,
        cover: &HubCoverAddress,
    ) -> Result<Vec<u8>, HubCoverUnread> {
        let HubCoverAddress { node_id, book_id } = cover;
        if !is_plain_id(node_id) || !is_plain_id(book_id) {
            return Err(HubCoverUnread::NotAHubCover);
        }
        let body = self.fetch_hub_cover(node_id, book_id).await?;
        if body.starts_with(JPEG_MAGIC) {
            return Ok(body);
        }
        if !is_cover_blob(&body) {
            return Err(HubCoverUnread::Unavailable);
        }

        let key_id = key_id_of_blob(&body).map_err(|_| HubCoverUnread::NotOpenable)?;
        let secret = reader_x25519_secret.ok_or(HubCoverUnread::NotOpenable)?;
        let registered_as = Self::get_config(db)
            .await
            .ok()
            .flatten()
            .map(|config| config.node_id);
        self.reader_cover_keys
            .keep_only_for(registered_as.as_deref());
        let key = match self.reader_cover_keys.key_named(node_id, &key_id) {
            Some(key) => key,
            None => {
                self.ask_for_cover_keys(db, secret, node_id, &key_id).await;
                self.reader_cover_keys
                    .key_named(node_id, &key_id)
                    .ok_or(HubCoverUnread::NotOpenable)?
            }
        };
        let jpeg = key
            .decrypt(node_id, book_id, &body)
            .map_err(|_| HubCoverUnread::NotOpenable)?;
        if !jpeg.starts_with(JPEG_MAGIC) {
            return Err(HubCoverUnread::Unavailable);
        }
        Ok(jpeg)
    }

    /// The body the hub stores for one cover, within the size cap.
    async fn fetch_hub_cover(
        &self,
        node_id: &str,
        book_id: &str,
    ) -> Result<Vec<u8>, HubCoverUnread> {
        let hub_url = Self::hub_base_url_for_request().map_err(|_| HubCoverUnread::Unavailable)?;
        let response = self
            .http_client
            .get(format!(
                "{hub_url}/api/directory/{node_id}/covers/{book_id}"
            ))
            .send()
            .await
            .map_err(|_| HubCoverUnread::Unavailable)?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(HubCoverUnread::Withdrawn);
        }
        if !status.is_success() {
            return Err(HubCoverUnread::Unavailable);
        }
        // Read piece by piece, so that an answer without a declared length
        // cannot fill the memory before its size is known.
        let mut response = response;
        let mut body = Vec::new();
        while let Some(piece) = response
            .chunk()
            .await
            .map_err(|_| HubCoverUnread::Unavailable)?
        {
            if body.len() + piece.len() > MAX_HUB_COVER_BYTES {
                return Err(HubCoverUnread::Unavailable);
            }
            body.extend_from_slice(&piece);
        }
        Ok(body)
    }

    /// Asks the hub for the following list and keeps the cover key of every
    /// library that gave this reader a wrap. Does nothing when the key
    /// `key_id` of `node_id` arrived meanwhile, or while the pause of
    /// `node_id` runs. A list that cannot be read leaves the keys as they
    /// were and still counts as a question.
    async fn ask_for_cover_keys(
        &self,
        db: &DatabaseConnection,
        secret: &StaticSecret,
        node_id: &str,
        key_id: &str,
    ) {
        let _one_at_a_time = self.reader_cover_keys.asking.lock().await;
        // Another cover may have asked while this one waited: one answer
        // carries the keys of every followed library.
        if self.reader_cover_keys.key_named(node_id, key_id).is_some()
            || !self.reader_cover_keys.may_ask(node_id)
        {
            return;
        }
        self.reader_cover_keys.stamp_ask(node_id);

        let follows = match self.list_following(db).await {
            Ok(follows) => follows,
            Err(e) => {
                log_key_ask_failure(&e);
                return;
            }
        };
        let listed = follows
            .iter()
            .filter_map(|follow| {
                let wrap = follow.encrypted_catalog_key.as_deref()?;
                let catalog_key = CatalogKey::unwrap(secret, wrap).ok()?;
                let cover_key = CoverKey::derive(&catalog_key).ok()?;
                Some((follow.followed_node_id.clone(), Arc::new(cover_key)))
            })
            .collect();
        self.reader_cover_keys.store_answer(listed);
    }
}

/// The addresses of the paired peers that are the library `library_uuid`:
/// `(peer id, stored address)`. A library is named by the same uuid on the
/// hub and in the `peers` table. Accepted pairings only: a peer declares
/// its own uuid when it asks to pair, so a pending row proves nothing about
/// whose library it is.
pub async fn accepted_peer_addresses(
    db: &DatabaseConnection,
    library_uuid: &str,
) -> Vec<(i32, String)> {
    peer::Entity::find()
        .filter(peer::Column::LibraryUuid.eq(library_uuid))
        .filter(peer::Column::ConnectionStatus.eq("accepted"))
        .all(db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|row| (row.id, row.url))
        .collect()
}

fn log_key_ask_failure(error: &HubDirectoryError) {
    tracing::debug!(
        target: "hub_directory",
        "cover keys not refreshed, held keys kept: {error}"
    );
}

#[cfg(test)]
mod tests {
    //! The hub is a wiremock server reached through `HUB_URL`. Tests are
    //! serial because `HUB_URL` is process-wide.

    use sea_orm::ConnectionTrait;
    use serial_test::serial;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use x25519_dalek::PublicKey as X25519PublicKey;

    use super::*;

    const OWNER: &str = "0197f2a4-0000-7000-8000-00000000aaaa";
    const OTHER_OWNER: &str = "0197f2a4-0000-7000-8000-00000000bbbb";
    const BOOK: &str = "0197f2a4-1111-7222-8333-444455556666";
    const OTHER_BOOK: &str = "0197f2a4-9999-7222-8333-444455556666";
    const JPEG: &[u8] = &[
        0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0xff, 0xd9,
    ];

    async fn local_db() -> DatabaseConnection {
        let db = crate::db::init_db("sqlite::memory:").await.unwrap();
        db.execute_unprepared(
            "INSERT INTO hub_directory_config (id, node_id, write_token, created_at, updated_at)
             VALUES (1, 'reader-node', 'reader-token', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .await
        .unwrap();
        db
    }

    fn point_hub_at(server: &MockServer) {
        // Process-wide, hence #[serial] on every test here.
        unsafe { std::env::set_var("HUB_URL", server.uri()) };
    }

    fn reader() -> (StaticSecret, [u8; 32]) {
        let secret = StaticSecret::random_from_rng(rand::rngs::OsRng);
        let public = *X25519PublicKey::from(&secret).as_bytes();
        (secret, public)
    }

    fn follow(followed: &str, wrap: Option<String>) -> serde_json::Value {
        serde_json::json!({
            "id": 1,
            "follower_node_id": "reader-node",
            "followed_node_id": followed,
            "status": "active",
            "created_at": "2026-01-01T00:00:00Z",
            "resolved_at": null,
            "encrypted_contact": null,
            "encrypted_catalog_key": wrap,
        })
    }

    async fn mount_following(server: &MockServer, items: Vec<serde_json::Value>) {
        Mock::given(method("GET"))
            .and(path("/api/directory/follows"))
            .and(query_param("direction", "following"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "items": items })),
            )
            .mount(server)
            .await;
    }

    async fn mount_cover(server: &MockServer, node: &str, book: &str, status: u16, body: &[u8]) {
        Mock::given(method("GET"))
            .and(path(format!("/api/directory/{node}/covers/{book}")))
            .respond_with(ResponseTemplate::new(status).set_body_bytes(body.to_vec()))
            .mount(server)
            .await;
    }

    /// How many times the hub was asked for the following list.
    async fn following_asks(server: &MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/api/directory/follows")
            .count()
    }

    fn cover(node: &str, book: &str) -> HubCoverAddress {
        HubCoverAddress {
            node_id: node.to_string(),
            book_id: book.to_string(),
        }
    }

    fn blob(key: &CatalogKey, node: &str, book: &str, jpeg: &[u8]) -> Vec<u8> {
        CoverKey::derive(key)
            .unwrap()
            .encrypt(node, book, jpeg)
            .unwrap()
    }

    // ── the paired peer of a library ─────────────────────────────────────

    async fn db_with_peer(
        url: &str,
        library_uuid: Option<&str>,
        status: &str,
    ) -> DatabaseConnection {
        use sea_orm::{ActiveModelTrait, Set};
        let db = crate::db::init_db("sqlite::memory:").await.unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        peer::ActiveModel {
            name: Set("Peer".to_string()),
            url: Set(url.to_string()),
            library_uuid: Set(library_uuid.map(str::to_string)),
            connection_status: Set(status.to_string()),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        db
    }

    #[tokio::test]
    async fn the_paired_peer_of_a_library_is_found_by_its_uuid() {
        let address = "http://192.168.1.40:8000";
        let db = db_with_peer(address, Some(OWNER), "accepted").await;

        let found: Vec<String> = accepted_peer_addresses(&db, OWNER)
            .await
            .into_iter()
            .map(|(_, url)| url)
            .collect();

        assert_eq!(found, [address]);
        assert!(accepted_peer_addresses(&db, OTHER_OWNER).await.is_empty());
        let without_uuid = db_with_peer(address, None, "accepted").await;
        assert!(
            accepted_peer_addresses(&without_uuid, OWNER)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_pairing_that_was_not_accepted_names_no_peer() {
        // Anyone on the network can ask to pair and declare any uuid.
        for status in ["pending", "rejected", ""] {
            let db = db_with_peer("http://192.168.1.40:8000", Some(OWNER), status).await;
            assert!(
                accepted_peer_addresses(&db, OWNER).await.is_empty(),
                "status {status:?}"
            );
        }
    }

    // ── the address ──────────────────────────────────────────────────────

    #[test]
    fn a_cover_address_of_the_hub_gives_its_two_identifiers() {
        let expected = Some(cover(OWNER, BOOK));
        let hub = "https://hub.example.org";
        for address in [
            format!("{hub}/api/directory/{OWNER}/covers/{BOOK}"),
            format!("{hub}/api/directory/{OWNER}/covers/{BOOK}?v=20261211103000"),
            format!("{hub}:443/api/directory/{OWNER}/covers/{BOOK}"),
            format!("HTTPS://HUB.example.org/api/directory/{OWNER}/covers/{BOOK}"),
        ] {
            assert_eq!(HubCoverAddress::parse(&address, hub), expected, "{address}");
        }
        // A hub address written with a trailing slash, or served under a path.
        assert_eq!(
            HubCoverAddress::parse(
                &format!("{hub}/api/directory/{OWNER}/covers/{BOOK}"),
                &format!("{hub}/")
            ),
            expected
        );
        assert_eq!(
            HubCoverAddress::parse(
                &format!("{hub}/hub/api/directory/{OWNER}/covers/{BOOK}"),
                &format!("{hub}/hub")
            ),
            expected
        );
    }

    #[test]
    fn the_identifiers_are_read_without_case_folding() {
        let hub = "https://hub.example.org";
        let upper = OWNER.to_uppercase();
        let parsed =
            HubCoverAddress::parse(&format!("{hub}/api/directory/{upper}/covers/{BOOK}"), hub)
                .unwrap();
        assert_eq!(parsed.node_id, upper);
    }

    #[test]
    fn an_address_that_is_not_a_cover_of_the_hub_is_refused() {
        let hub = "https://hub.example.org";
        for address in [
            // Another host, however close its name.
            format!("https://hub.example.org.evil.test/api/directory/{OWNER}/covers/{BOOK}"),
            format!("https://evil.test/api/directory/{OWNER}/covers/{BOOK}"),
            format!("https://hub.example.org@evil.test/api/directory/{OWNER}/covers/{BOOK}"),
            // The hub's host with credentials, another scheme or another port.
            format!("https://user:secret@hub.example.org/api/directory/{OWNER}/covers/{BOOK}"),
            format!("http://hub.example.org/api/directory/{OWNER}/covers/{BOOK}"),
            format!("http://hub.example.org:443/api/directory/{OWNER}/covers/{BOOK}"),
            format!("https://hub.example.org:8443/api/directory/{OWNER}/covers/{BOOK}"),
            // Another route of the hub.
            format!("{hub}/api/directory/{OWNER}/catalog"),
            format!("{hub}/api/directory/{OWNER}/covers"),
            format!("{hub}/api/directory/{OWNER}/covers/"),
            format!("{hub}/api/directory/{OWNER}/covers/{BOOK}/more"),
            format!("{hub}/api/directory//covers/{BOOK}"),
            format!("{hub}/elsewhere/api/directory/{OWNER}/covers/{BOOK}"),
            format!("{hub}/api/relay/mailbox/{OWNER}/covers/{BOOK}"),
            // Identifiers that are not plain ones.
            format!("{hub}/api/directory/{OWNER}/covers/a%2Fb"),
            format!("{hub}/api/directory/{OWNER}/covers/a%3Fb"),
            format!("{hub}/api/directory/a.b/covers/{BOOK}"),
            format!("{hub}/api/directory/{OWNER}/covers/{}", "a".repeat(65)),
            // Not an address.
            "/api/directory/node/covers/book".to_string(),
            "file:///api/directory/node/covers/book".to_string(),
            String::new(),
        ] {
            assert_eq!(HubCoverAddress::parse(&address, hub), None, "{address}");
        }
        // A hub served under a path: the same route at the root is not it.
        assert_eq!(
            HubCoverAddress::parse(
                &format!("{hub}/api/directory/{OWNER}/covers/{BOOK}"),
                &format!("{hub}/hub")
            ),
            None
        );
    }

    #[tokio::test]
    #[serial]
    async fn the_address_is_checked_against_the_configured_hub() {
        let server = MockServer::start().await;
        point_hub_at(&server);

        assert_eq!(
            HubDirectoryService::hub_cover_address(&format!(
                "{}/api/directory/{OWNER}/covers/{BOOK}?v=1",
                server.uri()
            )),
            Ok(cover(OWNER, BOOK))
        );
        assert_eq!(
            HubDirectoryService::hub_cover_address(&format!(
                "https://evil.test/api/directory/{OWNER}/covers/{BOOK}"
            )),
            Err(HubCoverUnread::NotAHubCover)
        );
    }

    // ── what the hub answers ─────────────────────────────────────────────

    #[tokio::test]
    #[serial]
    async fn a_clear_jpeg_passes_through_unchanged_without_asking_for_a_key() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        mount_following(&server, vec![]).await;
        mount_cover(&server, OWNER, BOOK, 200, JPEG).await;
        let db = local_db().await;
        let (secret, _) = reader();

        let read = HubDirectoryService::new()
            .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
            .await;

        assert_eq!(read.as_deref(), Ok(JPEG));
        assert_eq!(following_asks(&server).await, 0);
    }

    #[tokio::test]
    #[serial]
    async fn an_encrypted_cover_opens_with_the_wrap_and_the_key_is_kept_for_the_run() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, public) = reader();
        let key = CatalogKey::generate();
        mount_following(
            &server,
            vec![follow(OWNER, Some(key.wrap_for(&public).unwrap()))],
        )
        .await;
        let stored = blob(&key, OWNER, BOOK, JPEG);
        assert!(!stored.starts_with(JPEG_MAGIC));
        mount_cover(&server, OWNER, BOOK, 200, &stored).await;
        mount_cover(
            &server,
            OWNER,
            OTHER_BOOK,
            200,
            &blob(&key, OWNER, OTHER_BOOK, JPEG),
        )
        .await;
        let db = local_db().await;
        let service = HubDirectoryService::new();

        for book in [BOOK, OTHER_BOOK, BOOK] {
            let read = service
                .read_hub_cover(&db, Some(&secret), &cover(OWNER, book))
                .await;
            assert_eq!(read.as_deref(), Ok(JPEG), "{book}");
        }

        // One question for the three covers: the key stayed in memory.
        assert_eq!(following_asks(&server).await, 1);
    }

    #[tokio::test]
    #[serial]
    async fn only_a_404_of_the_hub_is_a_withdrawal() {
        let db = local_db().await;
        let (secret, _) = reader();
        let service = HubDirectoryService::new();

        for (status, expected) in [
            (404, HubCoverUnread::Withdrawn),
            (403, HubCoverUnread::Unavailable),
            (410, HubCoverUnread::Unavailable),
            (429, HubCoverUnread::Unavailable),
            (500, HubCoverUnread::Unavailable),
            (302, HubCoverUnread::Unavailable),
        ] {
            let server = MockServer::start().await;
            point_hub_at(&server);
            mount_cover(&server, OWNER, BOOK, status, JPEG).await;

            let read = service
                .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
                .await;

            assert_eq!(read, Err(expected), "status {status}");
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_redirection_of_the_hub_is_not_followed() {
        // A hub that could send this device elsewhere could aim it at an
        // address of the local network.
        let server = MockServer::start().await;
        let elsewhere = MockServer::start().await;
        point_hub_at(&server);
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(JPEG.to_vec()))
            .mount(&elsewhere)
            .await;
        for status in [301, 302, 307, 308] {
            server.reset().await;
            Mock::given(method("GET"))
                .and(path(format!("/api/directory/{OWNER}/covers/{BOOK}")))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("Location", format!("{}/cover.jpg", elsewhere.uri())),
                )
                .mount(&server)
                .await;
            let db = local_db().await;
            let (secret, _) = reader();

            let read = HubDirectoryService::new()
                .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
                .await;

            assert_eq!(read, Err(HubCoverUnread::Unavailable), "status {status}");
        }
        assert!(elsewhere.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn a_hub_that_does_not_answer_is_not_a_withdrawal() {
        // Nothing listens on this port.
        unsafe { std::env::set_var("HUB_URL", "http://127.0.0.1:1") };
        let db = local_db().await;
        let (secret, _) = reader();

        let read = HubDirectoryService::new()
            .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
            .await;

        assert_eq!(read, Err(HubCoverUnread::Unavailable));
    }

    #[tokio::test]
    #[serial]
    async fn a_body_that_is_neither_a_jpeg_nor_a_blob_is_never_returned() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        mount_cover(&server, OWNER, BOOK, 200, b"<html>maintenance</html>").await;
        mount_cover(&server, OWNER, OTHER_BOOK, 200, b"").await;
        let db = local_db().await;
        let (secret, _) = reader();
        let service = HubDirectoryService::new();

        for book in [BOOK, OTHER_BOOK] {
            let read = service
                .read_hub_cover(&db, Some(&secret), &cover(OWNER, book))
                .await;
            assert_eq!(read, Err(HubCoverUnread::Unavailable), "{book}");
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_blob_that_opens_on_something_else_than_a_jpeg_is_never_returned() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, public) = reader();
        let key = CatalogKey::generate();
        mount_following(
            &server,
            vec![follow(OWNER, Some(key.wrap_for(&public).unwrap()))],
        )
        .await;
        mount_cover(
            &server,
            OWNER,
            BOOK,
            200,
            &blob(&key, OWNER, BOOK, b"<html>not an image</html>"),
        )
        .await;
        let db = local_db().await;

        let read = HubDirectoryService::new()
            .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
            .await;

        assert_eq!(read, Err(HubCoverUnread::Unavailable));
    }

    #[tokio::test]
    #[serial]
    async fn a_body_over_the_size_cap_is_refused() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let mut at_the_cap = JPEG.to_vec();
        at_the_cap.resize(MAX_HUB_COVER_BYTES, 0);
        let mut over_the_cap = at_the_cap.clone();
        over_the_cap.push(0);
        mount_cover(&server, OWNER, BOOK, 200, &at_the_cap).await;
        mount_cover(&server, OWNER, OTHER_BOOK, 200, &over_the_cap).await;
        let db = local_db().await;
        let (secret, _) = reader();
        let service = HubDirectoryService::new();

        assert!(
            service
                .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
                .await
                .is_ok()
        );
        assert_eq!(
            service
                .read_hub_cover(&db, Some(&secret), &cover(OWNER, OTHER_BOOK))
                .await,
            Err(HubCoverUnread::Unavailable)
        );
    }

    // ── a blob this reader cannot open ───────────────────────────────────

    #[tokio::test]
    #[serial]
    async fn without_a_wrap_the_cover_is_not_openable() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, _) = reader();
        let key = CatalogKey::generate();
        // Followed, but the owner gave no key; and a library not followed.
        mount_following(&server, vec![follow(OWNER, None)]).await;
        mount_cover(&server, OWNER, BOOK, 200, &blob(&key, OWNER, BOOK, JPEG)).await;
        mount_cover(
            &server,
            OTHER_OWNER,
            BOOK,
            200,
            &blob(&key, OTHER_OWNER, BOOK, JPEG),
        )
        .await;
        let db = local_db().await;
        let service = HubDirectoryService::new();

        for node in [OWNER, OTHER_OWNER] {
            let read = service
                .read_hub_cover(&db, Some(&secret), &cover(node, BOOK))
                .await;
            assert_eq!(read, Err(HubCoverUnread::NotOpenable), "{node}");
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_wrap_made_for_someone_else_opens_nothing() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, _) = reader();
        let (_, someone_else) = reader();
        let key = CatalogKey::generate();
        mount_following(
            &server,
            vec![follow(OWNER, Some(key.wrap_for(&someone_else).unwrap()))],
        )
        .await;
        mount_cover(&server, OWNER, BOOK, 200, &blob(&key, OWNER, BOOK, JPEG)).await;
        let db = local_db().await;

        let read = HubDirectoryService::new()
            .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
            .await;

        assert_eq!(read, Err(HubCoverUnread::NotOpenable));
    }

    #[tokio::test]
    #[serial]
    async fn without_an_identity_the_hub_is_not_asked_for_a_key() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let key = CatalogKey::generate();
        mount_following(&server, vec![]).await;
        mount_cover(&server, OWNER, BOOK, 200, &blob(&key, OWNER, BOOK, JPEG)).await;
        let db = local_db().await;

        let read = HubDirectoryService::new()
            .read_hub_cover(&db, None, &cover(OWNER, BOOK))
            .await;

        assert_eq!(read, Err(HubCoverUnread::NotOpenable));
        assert_eq!(following_asks(&server).await, 0);
    }

    #[tokio::test]
    #[serial]
    async fn a_blob_under_another_key_id_is_not_openable() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, public) = reader();
        let held = CatalogKey::generate();
        let rotated = CatalogKey::generate();
        mount_following(
            &server,
            vec![follow(OWNER, Some(held.wrap_for(&public).unwrap()))],
        )
        .await;
        mount_cover(
            &server,
            OWNER,
            BOOK,
            200,
            &blob(&rotated, OWNER, BOOK, JPEG),
        )
        .await;
        let db = local_db().await;

        let read = HubDirectoryService::new()
            .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
            .await;

        assert_eq!(read, Err(HubCoverUnread::NotOpenable));
    }

    #[tokio::test]
    #[serial]
    async fn a_blob_too_short_is_not_openable_and_asks_for_no_key() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, public) = reader();
        let key = CatalogKey::generate();
        mount_following(
            &server,
            vec![follow(OWNER, Some(key.wrap_for(&public).unwrap()))],
        )
        .await;
        // The shortest valid blob is 48 bytes (an empty image); one byte less.
        let shortest = blob(&key, OWNER, BOOK, b"");
        assert_eq!(shortest.len(), 48);
        mount_cover(&server, OWNER, BOOK, 200, &shortest[..47]).await;
        let db = local_db().await;

        let read = HubDirectoryService::new()
            .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
            .await;

        assert_eq!(read, Err(HubCoverUnread::NotOpenable));
        assert_eq!(following_asks(&server).await, 0);
    }

    #[tokio::test]
    #[serial]
    async fn a_broken_or_moved_blob_is_not_openable() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, public) = reader();
        let key = CatalogKey::generate();
        mount_following(
            &server,
            vec![
                follow(OWNER, Some(key.wrap_for(&public).unwrap())),
                follow(OTHER_OWNER, Some(key.wrap_for(&public).unwrap())),
            ],
        )
        .await;
        let good = blob(&key, OWNER, BOOK, JPEG);
        let mut tampered = good.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        // Counter-proof: the untouched blob opens at its own address.
        mount_cover(&server, OWNER, BOOK, 200, &good).await;
        // The same blob served for another book, and for another library
        // that happens to hold the same key.
        mount_cover(&server, OWNER, OTHER_BOOK, 200, &good).await;
        mount_cover(&server, OTHER_OWNER, BOOK, 200, &good).await;
        mount_cover(&server, OTHER_OWNER, OTHER_BOOK, 200, &tampered).await;
        let db = local_db().await;
        let service = HubDirectoryService::new();

        assert_eq!(
            service
                .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
                .await
                .as_deref(),
            Ok(JPEG)
        );
        for (node, book) in [
            (OWNER, OTHER_BOOK),
            (OTHER_OWNER, BOOK),
            (OTHER_OWNER, OTHER_BOOK),
        ] {
            let read = service
                .read_hub_cover(&db, Some(&secret), &cover(node, book))
                .await;
            assert_eq!(read, Err(HubCoverUnread::NotOpenable), "{node} {book}");
        }
    }

    // ── the key memory ───────────────────────────────────────────────────

    #[tokio::test]
    #[serial]
    async fn the_key_is_asked_again_at_most_once_per_library_per_minute() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, public) = reader();
        let held = CatalogKey::generate();
        let rotated = CatalogKey::generate();
        mount_following(
            &server,
            vec![follow(OWNER, Some(held.wrap_for(&public).unwrap()))],
        )
        .await;
        mount_cover(
            &server,
            OWNER,
            BOOK,
            200,
            &blob(&rotated, OWNER, BOOK, JPEG),
        )
        .await;
        let db = local_db().await;
        let service = HubDirectoryService::new();
        let address = cover(OWNER, BOOK);
        let read = || service.read_hub_cover(&db, Some(&secret), &address);

        // The wraps of the rotation have not landed: every cover of the grid
        // names a key this reader does not hold.
        for _ in 0..5 {
            assert_eq!(read().await, Err(HubCoverUnread::NotOpenable));
        }
        assert_eq!(following_asks(&server).await, 1);

        // Just under a minute later: still no new question.
        service
            .reader_cover_keys
            .backdate_ask(OWNER, Duration::from_secs(59));
        assert_eq!(read().await, Err(HubCoverUnread::NotOpenable));
        assert_eq!(following_asks(&server).await, 1);

        // Counter-proof: once the minute is over the hub is asked again, and
        // the wrap of the new key, landed meanwhile, opens the cover.
        server.reset().await;
        mount_following(
            &server,
            vec![follow(OWNER, Some(rotated.wrap_for(&public).unwrap()))],
        )
        .await;
        mount_cover(
            &server,
            OWNER,
            BOOK,
            200,
            &blob(&rotated, OWNER, BOOK, JPEG),
        )
        .await;
        service
            .reader_cover_keys
            .backdate_ask(OWNER, Duration::from_secs(61));
        assert_eq!(read().await.as_deref(), Ok(JPEG));
        assert_eq!(following_asks(&server).await, 1);
    }

    #[tokio::test]
    #[serial]
    async fn the_pause_of_one_library_does_not_hold_another_back() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, _) = reader();
        let key = CatalogKey::generate();
        mount_following(&server, vec![]).await;
        mount_cover(&server, OWNER, BOOK, 200, &blob(&key, OWNER, BOOK, JPEG)).await;
        mount_cover(
            &server,
            OTHER_OWNER,
            BOOK,
            200,
            &blob(&key, OTHER_OWNER, BOOK, JPEG),
        )
        .await;
        let db = local_db().await;
        let service = HubDirectoryService::new();

        for node in [OWNER, OWNER, OTHER_OWNER, OTHER_OWNER] {
            let read = service
                .read_hub_cover(&db, Some(&secret), &cover(node, BOOK))
                .await;
            assert_eq!(read, Err(HubCoverUnread::NotOpenable));
        }

        assert_eq!(following_asks(&server).await, 2);
    }

    #[tokio::test]
    #[serial]
    async fn covers_of_several_libraries_loading_together_ask_once() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, public) = reader();
        let key = CatalogKey::generate();
        let other_key = CatalogKey::generate();
        // The list takes its time: the second cover waits for the first
        // one's question instead of asking its own.
        Mock::given(method("GET"))
            .and(path("/api/directory/follows"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(300))
                    .set_body_json(serde_json::json!({ "items": [
                        follow(OWNER, Some(key.wrap_for(&public).unwrap())),
                        follow(OTHER_OWNER, Some(other_key.wrap_for(&public).unwrap())),
                    ] })),
            )
            .mount(&server)
            .await;
        mount_cover(&server, OWNER, BOOK, 200, &blob(&key, OWNER, BOOK, JPEG)).await;
        mount_cover(
            &server,
            OTHER_OWNER,
            BOOK,
            200,
            &blob(&other_key, OTHER_OWNER, BOOK, JPEG),
        )
        .await;
        let db = local_db().await;
        let service = HubDirectoryService::new();
        let (one, other) = (cover(OWNER, BOOK), cover(OTHER_OWNER, BOOK));

        let (first, second) = tokio::join!(
            service.read_hub_cover(&db, Some(&secret), &one),
            service.read_hub_cover(&db, Some(&secret), &other),
        );

        assert_eq!(first.as_deref(), Ok(JPEG));
        assert_eq!(second.as_deref(), Ok(JPEG));
        assert_eq!(following_asks(&server).await, 1);
    }

    #[tokio::test]
    #[serial]
    async fn the_keys_do_not_outlive_the_registration_they_came_under() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, public) = reader();
        let key = CatalogKey::generate();
        mount_following(
            &server,
            vec![follow(OWNER, Some(key.wrap_for(&public).unwrap()))],
        )
        .await;
        mount_cover(&server, OWNER, BOOK, 200, &blob(&key, OWNER, BOOK, JPEG)).await;
        let db = local_db().await;
        let service = HubDirectoryService::new();
        let address = cover(OWNER, BOOK);
        let read = || service.read_hub_cover(&db, Some(&secret), &address);
        assert_eq!(read().await.as_deref(), Ok(JPEG));
        // Counter-proof: while the registration stands, the key is kept.
        assert_eq!(read().await.as_deref(), Ok(JPEG));
        assert!(service.reader_cover_keys.holds_key(OWNER));

        // The registration is purged, by whatever instance of the service.
        db.execute_unprepared("DELETE FROM hub_directory_config")
            .await
            .unwrap();
        assert_eq!(read().await, Err(HubCoverUnread::NotOpenable));
        assert!(!service.reader_cover_keys.holds_key(OWNER));

        // Registered again under another node id: the keys are asked anew.
        db.execute_unprepared(
            "INSERT INTO hub_directory_config (id, node_id, write_token, created_at, updated_at)
             VALUES (1, 'another-reader-node', 'token', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .await
        .unwrap();
        let asks_before = following_asks(&server).await;
        assert_eq!(read().await.as_deref(), Ok(JPEG));
        assert_eq!(following_asks(&server).await, asks_before + 1);
    }

    #[tokio::test]
    #[serial]
    async fn a_hub_that_fails_to_list_keeps_the_key_and_counts_as_asked() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, public) = reader();
        let held = CatalogKey::generate();
        let rotated = CatalogKey::generate();
        mount_following(
            &server,
            vec![follow(OWNER, Some(held.wrap_for(&public).unwrap()))],
        )
        .await;
        mount_cover(&server, OWNER, BOOK, 200, &blob(&held, OWNER, BOOK, JPEG)).await;
        let db = local_db().await;
        let service = HubDirectoryService::new();
        assert!(
            service
                .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
                .await
                .is_ok()
        );

        // The list now fails, and one cover names another key.
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/api/directory/follows"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        mount_cover(&server, OWNER, BOOK, 200, &blob(&held, OWNER, BOOK, JPEG)).await;
        mount_cover(
            &server,
            OWNER,
            OTHER_BOOK,
            200,
            &blob(&rotated, OWNER, OTHER_BOOK, JPEG),
        )
        .await;
        service
            .reader_cover_keys
            .backdate_ask(OWNER, Duration::from_secs(61));

        for _ in 0..3 {
            assert_eq!(
                service
                    .read_hub_cover(&db, Some(&secret), &cover(OWNER, OTHER_BOOK))
                    .await,
                Err(HubCoverUnread::NotOpenable)
            );
        }
        assert_eq!(following_asks(&server).await, 1);
        // The key held before the failure still opens what it opened.
        assert_eq!(
            service
                .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
                .await
                .as_deref(),
            Ok(JPEG)
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_key_the_owner_withdrew_is_dropped_at_the_next_answer() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, public) = reader();
        let held = CatalogKey::generate();
        let rotated = CatalogKey::generate();
        mount_following(
            &server,
            vec![follow(OWNER, Some(held.wrap_for(&public).unwrap()))],
        )
        .await;
        mount_cover(&server, OWNER, BOOK, 200, &blob(&held, OWNER, BOOK, JPEG)).await;
        let db = local_db().await;
        let service = HubDirectoryService::new();
        assert!(
            service
                .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
                .await
                .is_ok()
        );
        assert!(service.reader_cover_keys.holds_key(OWNER));

        // The owner removed this reader and rotated: no wrap any more.
        server.reset().await;
        mount_following(&server, vec![follow(OWNER, None)]).await;
        mount_cover(
            &server,
            OWNER,
            OTHER_BOOK,
            200,
            &blob(&rotated, OWNER, OTHER_BOOK, JPEG),
        )
        .await;
        service
            .reader_cover_keys
            .backdate_ask(OWNER, Duration::from_secs(61));

        assert_eq!(
            service
                .read_hub_cover(&db, Some(&secret), &cover(OWNER, OTHER_BOOK))
                .await,
            Err(HubCoverUnread::NotOpenable)
        );
        assert!(!service.reader_cover_keys.holds_key(OWNER));
    }

    #[tokio::test]
    #[serial]
    async fn forgetting_drops_the_keys() {
        let server = MockServer::start().await;
        point_hub_at(&server);
        let (secret, public) = reader();
        let key = CatalogKey::generate();
        mount_following(
            &server,
            vec![follow(OWNER, Some(key.wrap_for(&public).unwrap()))],
        )
        .await;
        mount_cover(&server, OWNER, BOOK, 200, &blob(&key, OWNER, BOOK, JPEG)).await;
        let db = local_db().await;
        let service = HubDirectoryService::new();
        assert!(
            service
                .read_hub_cover(&db, Some(&secret), &cover(OWNER, BOOK))
                .await
                .is_ok()
        );
        assert!(service.reader_cover_keys.holds_key(OWNER));

        service.reader_cover_keys.forget();

        assert!(!service.reader_cover_keys.holds_key(OWNER));
    }

    #[test]
    fn libraries_without_a_key_are_forgotten_once_too_many_are_remembered() {
        let keys = ReaderCoverKeys::default();
        let key = Arc::new(CoverKey::derive(&CatalogKey::generate()).unwrap());
        keys.store_answer(HashMap::from([("followed".to_string(), key)]));
        for n in 0..MAX_REMEMBERED_LIBRARIES {
            keys.stamp_ask(&format!("unknown-{n}"));
        }
        // Counter-proof: while their pause runs, none is forgotten.
        keys.stamp_ask("recent");
        assert_eq!(keys.remembered(), MAX_REMEMBERED_LIBRARIES + 2);
        for n in 0..MAX_REMEMBERED_LIBRARIES {
            keys.backdate_ask(&format!("unknown-{n}"), Duration::from_secs(61));
        }

        keys.stamp_ask("one-more");

        // Only the library that holds a key, the one whose pause still
        // runs and the one just asked remain.
        assert_eq!(keys.remembered(), 3);
        assert!(!keys.may_ask("recent"));
        assert!(keys.holds_key("followed"));
        assert!(!keys.may_ask("one-more"));
    }
}
