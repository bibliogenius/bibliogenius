//! The reading route of covers stored on the hub (ADR-077, "Reader").

use super::*;
use crate::infrastructure::AppState;
use crate::services::hub_cover_read::{
    HubCoverAddress, HubCoverUnread, JPEG_MAGIC, MAX_HUB_COVER_BYTES, accepted_peer_addresses,
};
use crate::services::hub_directory_service::HubDirectoryService;
use axum::{extract::State, http::StatusCode};
use serde::Deserialize;

/// What the route announces, whatever the hub's own header says: the image
/// cache of the app revalidates a cover after 24 hours (ADR-077, rule 3).
const COVER_VALIDITY: &str = "public, max-age=86400";

/// Query params of the hub-cover endpoint.
#[derive(Deserialize)]
pub struct HubCoverQuery {
    /// The cover address as the catalog or a peer gave it, `?v=` included.
    pub url: String,
}

/// GET /api/peers/hub-cover?url={hub cover address}
///
/// Fetches a cover from the configured hub, decrypts it when the hub holds
/// it encrypted, and answers the JPEG. The statuses are what the image cache
/// of the app acts on:
/// - 200 only with a JPEG;
/// - 404 only when the hub answers 404 (the cover was withdrawn: evict);
/// - 400 for an address that is not a cover of the configured hub (nothing
///   is sent anywhere);
/// - 503 for every "cannot be read for now": the cached image stays.
///
/// When the hub gives no readable cover (no key for it, a blob that does
/// not open, a hub that is not asked or does not answer), the library is
/// asked directly if it is a paired peer with a local address (D6). Never
/// after a 404 of the hub: a withdrawn cover stays withdrawn.
pub async fn hub_cover(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<HubCoverQuery>,
) -> Result<axum::response::Response, StatusCode> {
    let cover = HubDirectoryService::hub_cover_address(&params.url).map_err(status_of)?;
    let secret = state
        .identity_service
        .identity()
        .ok()
        .map(|identity| identity.x25519_static_secret());

    let jpeg = match state
        .hub_directory
        .read_hub_cover(state.db(), secret, &cover)
        .await
    {
        Ok(jpeg) => jpeg,
        Err(HubCoverUnread::NotOpenable | HubCoverUnread::Unavailable) => {
            cover_from_paired_peer(&state, &cover)
                .await
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        }
        Err(unread) => return Err(status_of(unread)),
    };

    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "image/jpeg")
        .header(axum::http::header::CACHE_CONTROL, COVER_VALIDITY)
        .body(axum::body::Body::from(jpeg))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

fn status_of(unread: HubCoverUnread) -> StatusCode {
    match unread {
        HubCoverUnread::NotAHubCover => StatusCode::BAD_REQUEST,
        HubCoverUnread::Withdrawn => StatusCode::NOT_FOUND,
        HubCoverUnread::NotOpenable | HubCoverUnread::Unavailable => {
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

/// The local addresses of the accepted paired peers that are the library
/// `node_id`: `(peer id, origin)`. A row reached through the relay only, or
/// whose address [`peer_origin`] refuses, gives nothing.
fn local_origins(addresses: Vec<(i32, String)>) -> Vec<(i32, String)> {
    addresses
        .into_iter()
        .filter_map(|(peer_id, address)| Some((peer_id, peer_origin(&address).ok()?)))
        .collect()
}

/// The cover as the owner's device serves it on the local network, when the
/// library is a paired peer that answers there with a JPEG no larger than
/// a hub cover may be. A peer known as unreachable is not tried, and one
/// that does not answer is left alone for a minute, so that a screen of
/// covers away from the owner's network waits for it once, not per cover.
async fn cover_from_paired_peer(state: &AppState, cover: &HubCoverAddress) -> Option<Vec<u8>> {
    let peers = local_origins(accepted_peer_addresses(state.db(), &cover.node_id).await);
    for (peer_id, origin) in peers {
        if state.is_peer_direct_unreachable(peer_id) || state.is_peer_cover_unreachable(peer_id) {
            continue;
        }
        match fetch_cover_from_peer(&origin, &cover.book_id).await {
            Ok((_, bytes))
                if bytes.starts_with(JPEG_MAGIC) && bytes.len() <= MAX_HUB_COVER_BYTES =>
            {
                return Some(bytes.to_vec());
            }
            Err(PeerCoverRefusal::Unreachable) => state.mark_peer_cover_unreachable(peer_id),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_address_is_reduced_to_its_origin() {
        assert_eq!(
            local_origins(vec![(7, "http://192.168.1.40:8000/".to_string())]),
            [(7, "http://192.168.1.40:8000".to_string())]
        );
    }

    #[test]
    fn a_peer_without_a_local_address_gives_no_fallback() {
        let addresses = [
            "relay://some-library",
            "http://169.254.169.254/latest",
            "ftp://192.168.1.40/file",
        ];
        let rows = addresses
            .iter()
            .map(|address| (1, (*address).to_string()))
            .collect();

        assert!(local_origins(rows).is_empty());
    }
}
