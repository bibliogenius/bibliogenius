//! The road of the account exchange over the local network (ADR-075, D1 and D5): which
//! devices of the account are on the network, and the HTTP carrying of a sealed request.
//!
//! The address of a device comes from the mDNS record it announces, which anyone on the
//! network can write. Three things keep that from steering this device anywhere:
//! - only the address of a device whose two public keys are the two keys of one registry
//!   entry is considered (the keys are public, so this picks the entry, it does not
//!   authenticate the sender: the answer must still open under the peer's keys);
//! - only an IP literal of a private or link-local range is used, never a name, never a
//!   public address and never the loopback (a service of this very machine is not on the
//!   network), so a record cannot make the app post to the internet or to itself;
//! - the answer is read up to a cap before anything parses it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use async_trait::async_trait;

use crate::crypto::device_registry::DeviceRegistry;
use crate::crypto::envelope::EncryptedEnvelope;
use crate::services::account_lan_exchange::{Deliver, Delivered};
use crate::services::account_sync_engine::SyncError;
use crate::services::mdns::DiscoveredPeer;

/// Largest answer read from a peer. A page at the serving side's cap weighs under 5 MB
/// once sealed and encoded (the ciphertext travels as a JSON array of numbers); this leaves
/// room for the registry and the list of covers.
pub const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;

/// Total time of one request: connection, the peer reading a page, and the answer coming
/// back. The peer holds its session lock for that time.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a device waits for a peer to pull from it and say so (the second half of a
/// tap). The peer runs a whole exchange before it answers, a first copy of a large library
/// included; past this it is told the peer did not confirm, and the peer's own screen
/// offers the pull.
pub const PULL_TIMEOUT: Duration = Duration::from_secs(180);

/// Total time of one request of an automatic exchange: the session lock is held meanwhile,
/// and nobody asked for the exchange, so it does not make a tap or a sign-out wait long.
pub const AUTOMATIC_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Time an automatic exchange gives a device to accept the connection: a phone whose app
/// went to the background can stay announced.
pub const AUTOMATIC_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// The E2EE endpoint every device of the app serves.
const ENDPOINT: &str = "/api/e2ee/message";

/// A device of the account seen on the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenDevice {
    pub device_id: String,
    pub name: String,
    /// `http://address:port`, an address [`base_url`] accepts.
    pub url: String,
}

/// The base URL of a peer at `address`:`port`, or `None` when the address is not an IP
/// literal of a range that stays on the local network.
pub fn base_url(address: &str, port: u16) -> Option<String> {
    if port == 0 {
        return None;
    }
    match address.parse::<IpAddr>().ok()? {
        IpAddr::V4(ip) if is_local_v4(ip) => Some(format!("http://{ip}:{port}")),
        IpAddr::V6(ip) if is_local_v6(ip) => Some(format!("http://[{ip}]:{port}")),
        _ => None,
    }
}

fn is_local_v4(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local()
}

/// Unique local (fc00::/7). Link-local IPv6 needs a scope id that an address
/// in a URL cannot carry portably, so it is left out: the device announces its IPv4 too.
fn is_local_v6(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xfe00) == 0xfc00
}

/// The other devices of the account that announce themselves on the network, with an
/// address to reach each. This device and its older enrollments are left out.
///
/// A device that joined again has an entry per join, all still authorized, whatever name it
/// carried each time. It serves under its current id only (the last of its entries, the
/// most recent enrollment: [`DeviceRegistry::current_entry_for_keys`], the rule the serving
/// side answers by), so it is offered once, under that one: a pull asked of an older id
/// would drop every lane it receives as foreign. Unlike the list shown to the user, which
/// keeps apart two entries that share a key but not a name (a migrated device) when unsure,
/// the network cannot tell them apart: the serving side answers by keys alone.
pub fn devices_seen(
    registry: &DeviceRegistry,
    own_device_id: &str,
    seen: &[DiscoveredPeer],
) -> Vec<SeenDevice> {
    let own_keys = registry
        .device(own_device_id)
        .map(|d| (d.ed25519_pk, d.x25519_pk));
    registry
        .devices
        .iter()
        .filter(|entry| {
            registry
                .current_entry_for_keys(&entry.ed25519_pk, &entry.x25519_pk)
                .is_some_and(|current| current.device_id == entry.device_id)
        })
        .filter(|entry| own_keys != Some((entry.ed25519_pk, entry.x25519_pk)))
        .filter_map(|entry| {
            let url = seen
                .iter()
                .filter(|peer| announces(peer, &entry.ed25519_pk, &entry.x25519_pk))
                .find_map(|peer| {
                    peer.addresses
                        .iter()
                        .find_map(|address| base_url(address, peer.port))
                })?;
            Some(SeenDevice {
                device_id: entry.device_id.clone(),
                name: entry.name.clone(),
                url,
            })
        })
        .collect()
}

/// Whether the record announces exactly these two public keys.
fn announces(peer: &DiscoveredPeer, ed25519: &[u8; 32], x25519: &[u8; 32]) -> bool {
    let same = |announced: &Option<String>, key: &[u8; 32]| {
        announced
            .as_deref()
            .and_then(|hex| hex::decode(hex).ok())
            .is_some_and(|bytes| bytes == key)
    };
    same(&peer.ed25519_public_key, ed25519) && same(&peer.x25519_public_key, x25519)
}

/// [`Deliver`] over HTTP to one peer.
pub struct HttpDeliver {
    client: reqwest::Client,
    url: String,
    max_answer: usize,
}

impl HttpDeliver {
    /// For the peer at `base_url` (see [`base_url`]).
    pub fn new(base_url: &str) -> Result<Self, SyncError> {
        Self::with_limits(base_url, REQUEST_TIMEOUT, MAX_ANSWER_BYTES)
    }

    /// For the request that asks the peer to pull from this device: it answers when its
    /// own exchange is over.
    pub fn for_pull(base_url: &str) -> Result<Self, SyncError> {
        Self::with_limits(base_url, PULL_TIMEOUT, MAX_ANSWER_BYTES)
    }

    /// [`Self::new`] for an exchange nobody asked for: short waits.
    pub fn automatic(base_url: &str) -> Result<Self, SyncError> {
        Self::build(
            base_url,
            AUTOMATIC_REQUEST_TIMEOUT,
            Some(AUTOMATIC_CONNECT_TIMEOUT),
            MAX_ANSWER_BYTES,
        )
    }

    /// [`Self::for_pull`] for an automatic exchange: the answer still comes after the peer's
    /// own exchange, but a device that is gone is given up on at once. Nothing is held while
    /// it is awaited.
    pub fn for_automatic_pull(base_url: &str) -> Result<Self, SyncError> {
        Self::build(
            base_url,
            PULL_TIMEOUT,
            Some(AUTOMATIC_CONNECT_TIMEOUT),
            MAX_ANSWER_BYTES,
        )
    }

    fn with_limits(
        base_url: &str,
        timeout: Duration,
        max_answer: usize,
    ) -> Result<Self, SyncError> {
        Self::build(base_url, timeout, None, max_answer)
    }

    fn build(
        base_url: &str,
        timeout: Duration,
        connect_timeout: Option<Duration>,
        max_answer: usize,
    ) -> Result<Self, SyncError> {
        let mut client = reqwest::Client::builder()
            .timeout(timeout)
            // An address read from a record is not followed anywhere else.
            .redirect(reqwest::redirect::Policy::none());
        if let Some(connect) = connect_timeout {
            client = client.connect_timeout(connect);
        }
        let client = client
            .build()
            .map_err(|e| SyncError::Transport(format!("http client: {e}")))?;
        Ok(Self {
            client,
            url: format!("{base_url}{ENDPOINT}"),
            max_answer,
        })
    }
}

#[async_trait]
impl Deliver for HttpDeliver {
    async fn deliver(&self, envelope: &EncryptedEnvelope) -> Result<Delivered, SyncError> {
        let mut response = self
            .client
            .post(&self.url)
            .header("X-E2EE", "true")
            .json(envelope)
            .send()
            .await
            .map_err(|e| SyncError::Transport(format!("the peer could not be reached: {e}")))?;

        let status = response.status();
        // The serving side is in an exchange of its own: ask again later.
        if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            return Ok(Delivered::Busy);
        }
        if !status.is_success() {
            return Err(SyncError::Transport(format!(
                "the peer answered with status {}",
                status.as_u16()
            )));
        }
        let sealed = response
            .headers()
            .get("x-e2ee")
            .and_then(|v| v.to_str().ok())
            == Some("true");
        if !sealed {
            return Err(SyncError::Transport(
                "the peer's answer is not sealed".to_string(),
            ));
        }
        if response
            .content_length()
            .is_some_and(|n| n > self.max_answer as u64)
        {
            return Err(too_large());
        }
        // Read by pieces: a peer that does not say its length is cut at the cap too.
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| SyncError::Transport(format!("the peer's answer was cut: {e}")))?
        {
            if body.len() + chunk.len() > self.max_answer {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        let envelope = serde_json::from_slice(&body)
            .map_err(|e| SyncError::Encoding(format!("the peer's envelope: {e}")))?;
        Ok(Delivered::Envelope(envelope))
    }
}

fn too_large() -> SyncError {
    SyncError::Transport("the peer's answer is larger than any it may send".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::device_registry::DeviceEntry;
    use crate::crypto::identity::NodeIdentity;
    use axum::Router;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;

    fn identity() -> NodeIdentity {
        NodeIdentity::generate()
    }

    fn entry(device_id: &str, name: &str, id: &NodeIdentity) -> DeviceEntry {
        DeviceEntry {
            device_id: device_id.to_string(),
            ed25519_pk: id.verifying_key().to_bytes(),
            x25519_pk: id.x25519_public_key().to_bytes(),
            name: name.to_string(),
        }
    }

    fn registry(devices: Vec<DeviceEntry>) -> DeviceRegistry {
        DeviceRegistry {
            account_id: "acct".to_string(),
            registry_seq: 1,
            devices,
        }
    }

    fn record(id: &NodeIdentity, addresses: &[&str], port: u16) -> DiscoveredPeer {
        DiscoveredPeer {
            name: "lib".to_string(),
            host: "host.local.".to_string(),
            port,
            addresses: addresses.iter().map(|a| a.to_string()).collect(),
            library_id: None,
            ed25519_public_key: Some(hex::encode(id.verifying_key().to_bytes())),
            x25519_public_key: Some(hex::encode(id.x25519_public_key().to_bytes())),
            discovered_at: "2026-12-19T00:00:00Z".to_string(),
        }
    }

    /// A device that joined again has one entry per join, the old ids still authorized and the
    /// last one the current. It answers under its current id only, so a pull asked of an
    /// older id would drop every lane as foreign. One device is offered, by its latest id.
    #[test]
    fn a_device_that_joined_again_is_offered_once_by_its_latest_id() {
        let (me, other, twin) = (identity(), identity(), identity());
        let registry = registry(vec![
            // Renamed between two enrollments: still the one holding this key.
            entry("dev-other-0", "Old phone", &other),
            entry("dev-other-1", "Phone", &other),
            entry("dev-me", "Mac", &me),
            // The same key under the same name: the same device, enrolled again.
            entry("dev-other-2", "Phone", &other),
            // The same name under another key is another device.
            entry("dev-twin", "Phone", &twin),
        ]);
        let seen = [
            record(&other, &["192.168.1.20"], 8080),
            record(&twin, &["192.168.1.21"], 8080),
        ];

        let found = devices_seen(&registry, "dev-me", &seen);

        let ids: Vec<_> = found.iter().map(|d| d.device_id.as_str()).collect();
        assert_eq!(ids, ["dev-other-2", "dev-twin"]);
    }

    // -- addresses ----------------------------------------------------------

    #[test]
    fn only_addresses_that_stay_on_the_local_network_are_used() {
        for ok in [
            "192.168.1.20",
            "10.0.0.7",
            "172.16.4.1",
            "169.254.3.3",
            "fd12:3456::1",
        ] {
            assert!(base_url(ok, 8080).is_some(), "{ok} is local");
        }
        for refused in [
            "127.0.0.1",
            "::1",
            "8.8.8.8",
            "93.184.216.34",
            "2606:4700::1111",
            "fe80::1",
            "example.com",
            "192.168.1.20.evil.net",
            "http://192.168.1.20",
            "",
        ] {
            assert!(base_url(refused, 8080).is_none(), "{refused} is not");
        }
        assert!(base_url("192.168.1.20", 0).is_none());
        assert_eq!(
            base_url("192.168.1.20", 8080).unwrap(),
            "http://192.168.1.20:8080"
        );
        assert_eq!(
            base_url("fd12:3456::1", 80).unwrap(),
            "http://[fd12:3456::1]:80"
        );
    }

    // -- which devices ------------------------------------------------------

    #[test]
    fn a_device_is_seen_when_it_announces_the_two_keys_of_one_entry() {
        let (me, other, third, stranger) = (identity(), identity(), identity(), identity());
        let registry = registry(vec![
            entry("dev-me", "Mac", &me),
            entry("dev-other", "iPhone", &other),
            entry("dev-third", "iPad", &third),
        ]);
        let seen = [
            record(&other, &["8.8.8.8", "192.168.1.20"], 9000),
            record(&me, &["192.168.1.5"], 9000),
            record(&stranger, &["192.168.1.99"], 9000),
        ];

        let found = devices_seen(&registry, "dev-me", &seen);

        // Not this device, not the stranger, not the iPad that is silent; and the first
        // address that stays local, not the public one announced before it.
        assert_eq!(
            found,
            [SeenDevice {
                device_id: "dev-other".to_string(),
                name: "iPhone".to_string(),
                url: "http://192.168.1.20:9000".to_string(),
            }]
        );
    }

    #[test]
    fn one_key_of_an_entry_is_not_enough() {
        let (me, other, stranger) = (identity(), identity(), identity());
        let registry = registry(vec![
            entry("dev-me", "Mac", &me),
            entry("dev-other", "x", &other),
        ]);
        let mut half = record(&other, &["192.168.1.20"], 9000);
        half.x25519_public_key = record(&stranger, &[], 1).x25519_public_key;
        let mut none = record(&other, &["192.168.1.20"], 9000);
        none.ed25519_public_key = None;

        assert!(devices_seen(&registry, "dev-me", &[half, none]).is_empty());
    }

    #[test]
    fn an_older_enrollment_of_this_device_is_not_offered() {
        let me = identity();
        let registry = registry(vec![
            entry("dev-old", "Mac", &me),
            entry("dev-me", "Mac", &me),
        ]);
        let seen = [record(&me, &["192.168.1.5"], 9000)];

        assert!(devices_seen(&registry, "dev-me", &seen).is_empty());
    }

    // -- the carrying -------------------------------------------------------

    /// A peer on a free local port that answers every post the way `reply` says.
    async fn peer<F>(reply: F) -> String
    where
        F: Fn() -> (StatusCode, HeaderMap, Vec<u8>) + Clone + Send + Sync + 'static,
    {
        let app = Router::new().route(
            ENDPOINT,
            post(move || {
                let (status, headers, body) = reply();
                async move { (status, headers, body) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://127.0.0.1:{port}")
    }

    fn sealed_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-e2ee", "true".parse().unwrap());
        headers
    }

    fn some_envelope() -> EncryptedEnvelope {
        let (a, b) = (identity(), identity());
        let crypto = crate::services::crypto_service::CryptoService::new(
            a,
            crate::services::crypto_service::InMemoryNonceStore::new(),
        );
        let message = crate::crypto::envelope::ClearMessage {
            message_type: "t".to_string(),
            payload: serde_json::json!({}),
            timestamp: chrono::Utc::now().timestamp(),
            message_id: "m".to_string(),
            correlation_id: None,
            reply_to_mailbox: None,
            reply_to_write_token: None,
        };
        crypto.seal(&b.x25519_public_key(), &message).unwrap()
    }

    #[tokio::test]
    async fn a_sealed_answer_comes_back_as_an_envelope() {
        let envelope = some_envelope();
        let body = serde_json::to_vec(&envelope).unwrap();
        let url = peer(move || (StatusCode::OK, sealed_headers(), body.clone())).await;

        let delivered = HttpDeliver::new(&url).unwrap().deliver(&envelope).await;

        assert!(matches!(delivered, Ok(Delivered::Envelope(_))));
    }

    #[tokio::test]
    async fn a_busy_peer_is_busy_and_any_other_refusal_is_an_error() {
        let envelope = some_envelope();
        let busy = peer(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                HeaderMap::new(),
                b"{}".to_vec(),
            )
        })
        .await;
        assert!(matches!(
            HttpDeliver::new(&busy).unwrap().deliver(&envelope).await,
            Ok(Delivered::Busy)
        ));

        for status in [
            StatusCode::FORBIDDEN,
            StatusCode::BAD_REQUEST,
            StatusCode::CONFLICT,
        ] {
            let url = peer(move || (status, HeaderMap::new(), b"{}".to_vec())).await;
            assert!(matches!(
                HttpDeliver::new(&url).unwrap().deliver(&envelope).await,
                Err(SyncError::Transport(_))
            ));
        }
    }

    #[tokio::test]
    async fn an_answer_that_is_not_sealed_is_refused() {
        let envelope = some_envelope();
        let body = serde_json::to_vec(&envelope).unwrap();
        let url = peer(move || (StatusCode::OK, HeaderMap::new(), body.clone())).await;

        assert!(matches!(
            HttpDeliver::new(&url).unwrap().deliver(&envelope).await,
            Err(SyncError::Transport(m)) if m.contains("not sealed")
        ));
    }

    #[tokio::test]
    async fn an_answer_past_the_cap_is_refused_before_it_is_parsed() {
        let envelope = some_envelope();
        let url = peer(|| (StatusCode::OK, sealed_headers(), vec![b' '; 4096])).await;
        let deliver = HttpDeliver::with_limits(&url, REQUEST_TIMEOUT, 1024).unwrap();

        assert!(matches!(
            deliver.deliver(&envelope).await,
            Err(SyncError::Transport(m)) if m.contains("larger")
        ));
    }

    #[tokio::test]
    async fn an_answer_that_is_not_an_envelope_is_an_encoding_error() {
        let envelope = some_envelope();
        let url = peer(|| (StatusCode::OK, sealed_headers(), b"not json".to_vec())).await;

        assert!(matches!(
            HttpDeliver::new(&url).unwrap().deliver(&envelope).await,
            Err(SyncError::Encoding(_))
        ));
    }

    #[tokio::test]
    async fn a_peer_that_does_not_answer_in_time_is_an_error() {
        let envelope = some_envelope();
        let app = Router::new().route(
            ENDPOINT,
            post(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                StatusCode::OK
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let deliver =
            HttpDeliver::with_limits(&url, Duration::from_millis(200), MAX_ANSWER_BYTES).unwrap();

        assert!(matches!(
            deliver.deliver(&envelope).await,
            Err(SyncError::Transport(_))
        ));
    }

    /// Real time: the wait is the one an automatic exchange imposes on a tap or a sign-out.
    #[tokio::test]
    async fn an_automatic_request_gives_up_on_a_silent_peer_sooner_than_a_tap() {
        let envelope = some_envelope();
        let app = Router::new().route(
            ENDPOINT,
            post(|| async {
                tokio::time::sleep(REQUEST_TIMEOUT).await;
                StatusCode::OK
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let started = std::time::Instant::now();

        let delivered = HttpDeliver::automatic(&url)
            .unwrap()
            .deliver(&envelope)
            .await;

        assert!(matches!(delivered, Err(SyncError::Transport(_))));
        let waited = started.elapsed();
        assert!(
            waited < AUTOMATIC_REQUEST_TIMEOUT + Duration::from_secs(5),
            "{waited:?}"
        );
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let envelope = some_envelope();
        let mut headers = HeaderMap::new();
        headers.insert("location", "http://203.0.113.9/".parse().unwrap());
        let url = peer(move || (StatusCode::FOUND, headers.clone(), Vec::new())).await;

        assert!(matches!(
            HttpDeliver::new(&url).unwrap().deliver(&envelope).await,
            Err(SyncError::Transport(_))
        ));
    }
}
