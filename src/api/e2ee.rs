//! E2EE message endpoint — single encrypted entry point for all peer-to-peer messages.
//!
//! `POST /api/e2ee/message` receives an `EncryptedEnvelope`, opens it,
//! and dispatches by `message_type` to existing business logic.

use axum::{
    extract::{ConnectInfo, Json, State},
    http::StatusCode,
    response::IntoResponse,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseConnection, EntityTrait, PaginatorTrait,
    QueryFilter, Set,
};
use serde_json::json;

use crate::crypto::envelope::{ClearMessage, EncryptedEnvelope};
use crate::infrastructure::AppState;
use crate::models::peer;
use crate::services::crypto_service::PeerInfo;

/// Receive and process an encrypted peer message.
///
/// Pipeline: open envelope → identify sender → dispatch by message_type → optional encrypted response.
pub async fn receive_encrypted_message(
    State(state): State<AppState>,
    connection: Option<ConnectInfo<std::net::SocketAddr>>,
    Json(envelope): Json<EncryptedEnvelope>,
) -> impl IntoResponse {
    let db = state.db();
    let source = connection.map(|ConnectInfo(addr)| addr.ip());

    // 1. Get crypto service
    let crypto_service = match state.crypto_service() {
        Some(svc) => svc.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "E2EE not initialized" })),
            )
                .into_response();
        }
    };

    // 2. Load all peers with key_exchange_done
    let peers = match peer::Entity::find()
        .filter(peer::Column::KeyExchangeDone.eq(true))
        .all(db)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("E2EE: Failed to load peers: {e}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to load peers" })),
            )
                .into_response();
        }
    };

    // 3. Build PeerInfo vec from peers with valid keys
    let (known_peers, peer_models) = build_known_peers(&peers);

    // 4. Open the envelope. A sender no paired library matches may still be another
    // device of our account (ADR-075, D3): those are looked up in the signed device
    // registry, which is not the `peers` table.
    let opened = if known_peers.is_empty() {
        Err(crate::crypto::errors::CryptoError::UnknownSender)
    } else {
        crypto_service.open(&envelope, &known_peers)
    };
    let (clear_message, peer_index) = match opened {
        Ok(result) => result,
        Err(crate::crypto::errors::CryptoError::UnknownSender) => {
            let answer = crate::api::frb::account_lan_serve(
                db,
                &crypto_service,
                crate::services::account_lan_service::LanInput::Envelope(&envelope),
                source,
            )
            .await;
            return account_lan_response(answer, known_peers.is_empty());
        }
        Err(e) => {
            tracing::warn!("E2EE: Failed to open envelope: {e}");
            return crypto_error_response(&e);
        }
    };

    let sender_peer = &peer_models[peer_index];
    tracing::info!(
        "E2EE: Received '{}' from peer {} ({})",
        clear_message.message_type,
        sender_peer.name,
        sender_peer.id
    );

    // A paired library may be a device of our account too. For this one message type the
    // registry decides who may ask, not the `peers` row (ADR-075, D3).
    if crate::services::account_lan_service::is_account_lan_message(&clear_message.message_type) {
        let answer = crate::api::frb::account_lan_serve(
            db,
            &crypto_service,
            crate::services::account_lan_service::LanInput::Opened {
                sender: &known_peers[peer_index],
                message: &clear_message,
            },
            source,
        )
        .await;
        return account_lan_response(answer, false);
    }

    // 5. Dispatch by message_type
    let our_uuid = state.identity_service.library_uuid().map(|s| s.to_string());
    dispatch_clear_message(
        &state,
        &crypto_service,
        &clear_message,
        &known_peers,
        peer_index,
        sender_peer,
        our_uuid.as_deref(),
    )
    .await
}

/// The status an envelope that could not be opened earns.
fn crypto_error_response(e: &crate::crypto::errors::CryptoError) -> axum::response::Response {
    let status = match e {
        crate::crypto::errors::CryptoError::ReplayDetected => StatusCode::CONFLICT,
        crate::crypto::errors::CryptoError::UnknownSender => StatusCode::FORBIDDEN,
        crate::crypto::errors::CryptoError::MessageExpired => StatusCode::GONE,
        _ => StatusCode::BAD_REQUEST,
    };
    (status, Json(json!({ "error": e.to_string() }))).into_response()
}

/// The HTTP answer to what the serving side of the account exchange returned.
///
/// `no_peers` keeps the answer an unknown sender got before this road existed when the
/// library has no paired peer at all: a 400, not a 403.
fn account_lan_response(
    answer: crate::api::frb::AccountLan,
    no_peers: bool,
) -> axum::response::Response {
    use crate::api::frb::AccountLan;
    match answer {
        AccountLan::Answer(envelope) => (
            StatusCode::OK,
            [(
                axum::http::header::HeaderName::from_static("x-e2ee"),
                axum::http::header::HeaderValue::from_static("true"),
            )],
            Json(*envelope),
        )
            .into_response(),
        // Plain, not sealed: a device that holds its own session cannot tell who asked
        // without reading the registry, which the session guards. It tells nothing a
        // second request would not.
        AccountLan::Busy => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::RETRY_AFTER, "1")],
            Json(json!({ "error": "busy" })),
        )
            .into_response(),
        AccountLan::Refused(crate::crypto::errors::CryptoError::UnknownSender) if no_peers => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "No known E2EE peers" })),
        )
            .into_response(),
        AccountLan::Refused(e) => {
            tracing::warn!("E2EE: Failed to open envelope: {e}");
            crypto_error_response(&e)
        }
    }
}

/// Build PeerInfo vec from peer models with valid E2EE keys.
/// Returns (known_peers, peer_models) where indices are aligned.
pub fn build_known_peers(peers: &[peer::Model]) -> (Vec<PeerInfo>, Vec<peer::Model>) {
    let mut known_peers: Vec<PeerInfo> = Vec::new();
    let mut peer_models: Vec<peer::Model> = Vec::new();

    for p in peers {
        if let (Some(ed_hex), Some(x_hex)) = (&p.public_key, &p.x25519_public_key)
            && let (Ok(ed_bytes), Ok(x_bytes)) = (hex::decode(ed_hex), hex::decode(x_hex))
            && ed_bytes.len() == 32
            && x_bytes.len() == 32
        {
            let ed_arr: [u8; 32] = ed_bytes.try_into().unwrap();
            let x_arr: [u8; 32] = x_bytes.try_into().unwrap();

            if let Ok(verifying_key) = ed25519_dalek::VerifyingKey::from_bytes(&ed_arr) {
                let x25519_public = x25519_dalek::PublicKey::from(x_arr);
                known_peers.push(PeerInfo {
                    verifying_key,
                    x25519_public,
                });
                peer_models.push(p.clone());
            }
        }
    }

    (known_peers, peer_models)
}

/// The answer to each message that serves the catalogue.
fn catalogue_response_type(request_type: &str) -> Option<&'static str> {
    Some(match request_type {
        "book_sync_request" => "book_sync_response",
        "search_request" => "search_response",
        "library_manifest_request" => "library_manifest_response",
        "library_page_request" => "library_page_response",
        "library_search_request" => "library_search_response",
        "library_browse_request" => "library_browse_response",
        "catalog_delta_request" => "catalog_delta_response",
        _ => return None,
    })
}

/// The error a library waiting for the owner's approval gets in place of the
/// catalogue.
pub const CONNECTION_PENDING: &str = "connection_pending";

/// What to answer a catalogue request from a library the owner has not
/// accepted yet: the usual response type, carrying [`CONNECTION_PENDING`]
/// instead of books. `None` when the request is answered as usual.
///
/// Connection validation lets a library ask to pair, and keys are exchanged
/// at that moment: without this check it could read the catalogue before
/// the owner said yes. The answer is sealed like any other, so that only the
/// owner can tell a library it is waiting (the requester empties its copy of
/// the catalogue on it). Loan requests stay open: the owner sees and decides
/// those already.
pub(crate) async fn connection_pending_answer(
    db: &DatabaseConnection,
    sender_peer: &peer::Model,
    request_type: &str,
) -> Option<(&'static str, serde_json::Value)> {
    let response_type = catalogue_response_type(request_type)?;
    if crate::api::peer::is_peer_approved(db, sender_peer).await {
        return None;
    }
    tracing::info!(
        "E2EE: {request_type} from peer {} refused, connection awaiting approval",
        sender_peer.id
    );
    Some((response_type, connection_pending_payload()))
}

fn connection_pending_payload() -> serde_json::Value {
    json!({ "error": CONNECTION_PENDING })
}

/// What to answer a catalogue request from a library the owner ended the
/// pairing with, once it has asked to pair again and waits: the same sealed
/// [`CONNECTION_PENDING`] as any waiting library, so that it empties its copy
/// of the catalogue. `None` for anything else it sends, and for a row that
/// does not wait: the caller refuses those (ADR-072 D4).
///
/// Whether the owner validates connections does not count here: only the
/// owner lets this library back in.
pub(crate) fn waiting_ex_peer_answer(
    sender_peer: &peer::Model,
    request_type: &str,
) -> Option<(&'static str, serde_json::Value)> {
    if sender_peer.connection_status != "pending" {
        return None;
    }
    let response_type = catalogue_response_type(request_type)?;
    tracing::info!(
        "E2EE: {request_type} from peer {} refused, pairing ended and awaiting approval",
        sender_peer.id
    );
    Some((response_type, connection_pending_payload()))
}

/// Whether `answer` tells us its sender has not accepted our library yet.
pub fn is_connection_pending(answer: &ClearMessage) -> bool {
    answer.payload.get("error").and_then(|v| v.as_str()) == Some(CONNECTION_PENDING)
}

/// What the local backend tells the app when a library has not accepted ours
/// yet, so that its screen explains the empty library.
pub(crate) fn connection_pending_response() -> axum::response::Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": CONNECTION_PENDING })),
    )
        .into_response()
}

/// Requester side of [`connection_pending_answer`]: an owner who answered
/// that our library waits for its approval has its catalogue removed from
/// our cache (copied before it validated connections), delta cursor
/// included. Only an answer opened with the owner's pinned keys may come
/// here, so nobody else can empty that cache. The copy of its hub catalogue
/// goes too, once the hub confirms that the library uuid is the owner's.
pub(crate) async fn forget_catalogue_of_waiting_owner(
    db: &DatabaseConnection,
    owner: &peer::Model,
    answer: &ClearMessage,
) {
    if !is_connection_pending(answer) {
        return;
    }
    match crate::services::peer_delta_sync::forget_peer_catalogue(db, owner.id).await {
        Ok(deleted) => tracing::info!(
            "E2EE: peer {} awaits approval of our library, {deleted} cached books removed",
            owner.id
        ),
        Err(e) => tracing::warn!(
            "E2EE: peer {} awaits approval of our library, cache not removed: {e}",
            owner.id
        ),
    }
    // The uuid is what the owner declared: the hub copy filed under it goes
    // only once the hub publishes the owner's pinned key there. Without it
    // a peer could name another library and have that copy removed.
    if let Some(library_uuid) = owner.library_uuid.as_deref()
        && crate::api::peer::holds_hub_catalog_cache(db, library_uuid).await
    {
        if crate::api::peer::hub_confirms_pinned_key(db, owner).await {
            crate::api::peer::purge_hub_catalog_cache(db, library_uuid).await;
        } else {
            tracing::info!(
                "E2EE: hub catalogue copy kept for peer {}, the hub does not confirm its key",
                owner.id
            );
        }
    }
}

/// A paired library asking for the relay credentials it deposits with: the
/// public `/api/config` route serves them to this device only, a plaintext
/// request cannot tell who asks.
pub const RELAY_CREDENTIALS_REQUEST: &str = "relay_credentials_request";

/// The sealed answer to [`RELAY_CREDENTIALS_REQUEST`], with the payload of a
/// `relay_credential_update`: `relay_url`, `mailbox_id`, `write_token`.
pub const RELAY_CREDENTIALS_RESPONSE: &str = "relay_credentials_response";

/// Answers [`RELAY_CREDENTIALS_REQUEST`]. Only a library the owner accepted
/// gets the credentials: one still waiting, when the owner validates
/// connections, is refused in clear, it learns nothing from it. A library
/// whose pairing ended never comes here (see [`dispatch_clear_message`]).
/// The read token stays on this device.
async fn handle_relay_credentials_request(
    db: &DatabaseConnection,
    crypto_service: &std::sync::Arc<
        crate::services::crypto_service::CryptoService<
            crate::infrastructure::nonce_store::SqliteNonceStore,
        >,
    >,
    sender_peer_info: &PeerInfo,
    sender_peer: &peer::Model,
) -> axum::response::Response {
    if !crate::api::peer::is_peer_approved(db, sender_peer).await {
        tracing::info!(
            "E2EE: relay credentials refused to peer {}, connection awaiting approval",
            sender_peer.id
        );
        return connection_pending_response();
    }
    let Some(config) = crate::api::relay::get_my_relay_config(db).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "No relay configured" })),
        )
            .into_response();
    };
    seal_response(
        crypto_service,
        sender_peer_info,
        RELAY_CREDENTIALS_RESPONSE,
        json!({
            "relay_url": config.relay_url,
            "mailbox_id": config.mailbox_uuid,
            "write_token": config.write_token,
        }),
    )
}

/// Dispatch a decrypted ClearMessage to the appropriate handler.
/// Shared by both the HTTP endpoint and the relay poller.
pub async fn dispatch_clear_message(
    state: &crate::infrastructure::AppState,
    crypto_service: &std::sync::Arc<
        crate::services::crypto_service::CryptoService<
            crate::infrastructure::nonce_store::SqliteNonceStore,
        >,
    >,
    clear_message: &ClearMessage,
    known_peers: &[PeerInfo],
    peer_index: usize,
    sender_peer: &peer::Model,
    our_library_uuid: Option<&str>,
) -> axum::response::Response {
    let db = state.db();
    // An ex-peer still holds our write token: until the owner restores the
    // pairing it gets nothing but the right to leave (ADR-072 D4), and, once
    // it asked to pair again, the news that it waits. A failed lookup lets
    // the message through, as before the mark existed.
    if !matches!(
        clear_message.message_type.as_str(),
        "peer_disconnect" | "relay_credential_update"
    ) && crate::services::hub_catalog_readers::held_back(db, sender_peer)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!("E2EE: ended pairing lookup failed: {e}");
            false
        })
    {
        if let Some((response_type, payload)) =
            waiting_ex_peer_answer(sender_peer, &clear_message.message_type)
        {
            return seal_response(
                crypto_service,
                &known_peers[peer_index],
                response_type,
                payload,
            );
        }
        tracing::warn!(
            "E2EE: refused {} from peer {} whose pairing was ended",
            clear_message.message_type,
            sender_peer.id
        );
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Pairing ended" })),
        )
            .into_response();
    }
    if let Some((response_type, payload)) =
        connection_pending_answer(db, sender_peer, &clear_message.message_type).await
    {
        return seal_response(
            crypto_service,
            &known_peers[peer_index],
            response_type,
            payload,
        );
    }
    match clear_message.message_type.as_str() {
        "loan_request" => {
            let response_payload =
                handle_loan_request_payload(db, sender_peer, clear_message, true).await;
            seal_response(
                crypto_service,
                &known_peers[peer_index],
                "loan_request_response",
                response_payload,
            )
        }

        "loan_confirmation" => handle_loan_confirmation(db, clear_message, sender_peer).await,

        "loan_offer" => handle_loan_offer(db, clear_message, sender_peer).await,

        "book_sync_request" => {
            let client_hash = clear_message
                .payload
                .get("catalog_hash")
                .and_then(|v| v.as_str());
            let response_payload = handle_book_sync_request(db, client_hash).await;
            seal_response(
                crypto_service,
                &known_peers[peer_index],
                "book_sync_response",
                response_payload,
            )
        }

        "search_request" => {
            let response_payload = handle_search_request(db, clear_message).await;
            seal_response(
                crypto_service,
                &known_peers[peer_index],
                "search_response",
                response_payload,
            )
        }

        "status_update" => handle_status_update(db, clear_message, sender_peer).await,

        "peer_disconnect" => handle_peer_disconnect(state, sender_peer, our_library_uuid).await,

        // ── Library sync via relay (ADR-012) ─────────────────────────
        "library_manifest_request" => {
            let response_payload = handle_library_manifest_request(db, our_library_uuid).await;
            seal_response(
                crypto_service,
                &known_peers[peer_index],
                "library_manifest_response",
                response_payload,
            )
        }

        "library_page_request" => {
            let response_payload = handle_library_page_request(db, clear_message).await;
            seal_response(
                crypto_service,
                &known_peers[peer_index],
                "library_page_response",
                response_payload,
            )
        }

        "library_search_request" => {
            let response_payload = handle_library_search_via_relay(db, clear_message).await;
            seal_response(
                crypto_service,
                &known_peers[peer_index],
                "library_search_response",
                response_payload,
            )
        }

        "library_browse_request" => {
            let response_payload = handle_library_browse_request(db, clear_message).await;
            seal_response(
                crypto_service,
                &known_peers[peer_index],
                "library_browse_response",
                response_payload,
            )
        }

        "request_status_query" => {
            let response_payload = handle_request_status_query(db, clear_message).await;
            seal_response(
                crypto_service,
                &known_peers[peer_index],
                "request_status_response",
                response_payload,
            )
        }

        // ── Delta sync via relay (ADR-029) ───────────────────────────
        "catalog_delta_request" => {
            let response_payload = handle_catalog_delta_request(state, clear_message).await;
            seal_response(
                crypto_service,
                &known_peers[peer_index],
                "catalog_delta_response",
                response_payload,
            )
        }

        // ── Avatar sync via relay (ADR-025) ──────────────────────────
        "avatar_sync_request" => {
            let response_payload = handle_avatar_sync_request(state, clear_message).await;
            seal_response(
                crypto_service,
                &known_peers[peer_index],
                "avatar_sync_response",
                response_payload,
            )
        }

        RELAY_CREDENTIALS_REQUEST => {
            handle_relay_credentials_request(
                db,
                crypto_service,
                &known_peers[peer_index],
                sender_peer,
            )
            .await
        }

        // Response message types - these are handled by correlation matching
        // in the relay poller, not dispatched to handlers.
        "library_manifest_response"
        | "library_page_response"
        | "library_search_response"
        | "library_browse_response"
        | "catalog_delta_response"
        | "avatar_sync_response" => {
            tracing::debug!(
                "E2EE: Received '{}' (handled by correlation)",
                clear_message.message_type
            );
            (
                StatusCode::OK,
                Json(json!({ "message": "Response processed by correlation" })),
            )
                .into_response()
        }

        _ => {
            tracing::warn!(
                "E2EE: Unknown message type '{}'",
                clear_message.message_type
            );
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Unknown message type: {}", clear_message.message_type) })),
            )
                .into_response()
        }
    }
}

// ── Dispatch handlers ──────────────────────────────────────────────────

/// Core loan request logic: validates, saves, returns request_id or error.
async fn save_loan_request(
    db: &DatabaseConnection,
    sender_peer: &peer::Model,
    msg: &ClearMessage,
) -> Result<(String, String), String> {
    use crate::models::p2p_request;

    let book_isbn = msg
        .payload
        .get("book_isbn")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let book_title = msg
        .payload
        .get("book_title")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if book_isbn.is_empty() && book_title.is_empty() {
        return Err("Missing book_isbn or book_title".to_string());
    }

    let requester_request_id = msg
        .payload
        .get("requester_request_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    // The lender's book id, sent by requesters since books without an ISBN
    // became lendable. Absent from older requesters.
    let requested_book_id =
        crate::api::peer::requested_book_id(msg.payload.get("book_id").and_then(|v| v.as_str()));

    let book_found = crate::api::peer::resolve_requested_book(db, requested_book_id, book_isbn)
        .await
        .unwrap_or(None);

    // Check copy availability before creating the request
    let has_available_copy = match &book_found {
        Some(b) => crate::api::peer::has_available_copy(db, b).await,
        None => false,
    };

    // Guard: reject if this peer already has a pending or accepted request for this book
    //        (defense-in-depth — borrower side should catch this first).
    let already_has_active_request = match &book_found {
        Some(b) => {
            crate::api::peer::has_active_request_for_book(db, sender_peer.id, b, book_isbn).await
        }
        None => false,
    };

    let initial_status = if has_available_copy && !already_has_active_request {
        "pending"
    } else {
        "rejected"
    };

    let request_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();

    let new_request = p2p_request::ActiveModel {
        id: Set(request_id.clone()),
        from_peer_id: Set(sender_peer.id),
        book_isbn: Set(book_isbn.to_string()),
        book_title: Set(book_title.to_string()),
        status: Set(initial_status.to_owned()),
        created_at: Set(now.clone()),
        updated_at: Set(now),
        requester_request_id: Set(requester_request_id),
        // The resolved id, never the raw payload value: only a book that exists
        // here is recorded.
        book_id: Set(book_found.map(|b| b.id)),
    };

    new_request
        .insert(db)
        .await
        .map_err(|e| format!("Failed to save request: {e}"))?;

    if initial_status == "rejected" {
        let reason = if already_has_active_request {
            "already_borrowed"
        } else {
            "no_available_copy"
        };
        tracing::info!(
            "E2EE: Loan request auto-rejected: {} for '{}' - {}",
            request_id,
            book_title,
            reason
        );
    } else {
        tracing::info!(
            "E2EE: Loan request created: {} for '{}'",
            request_id,
            book_title
        );
    }
    Ok((request_id, initial_status.to_string()))
}

/// Returns JSON payload for the loan request result (used by both E2EE and relay).
///
/// If auto-approve is enabled and the peer is accepted, immediately accepts the loan
/// and returns the acceptance details in the response so the borrower can process it
/// synchronously — no separate callback needed.
async fn handle_loan_request_payload(
    db: &DatabaseConnection,
    sender_peer: &peer::Model,
    msg: &ClearMessage,
    may_auto_approve: bool,
) -> serde_json::Value {
    match save_loan_request(db, sender_peer, msg).await {
        Ok((request_id, status)) => {
            // Check auto-approve: if enabled and peer is accepted, accept inline
            if status == "pending"
                && may_auto_approve
                && crate::api::peer::is_auto_approve_loans_enabled(db).await
                && sender_peer.connection_status == "accepted"
            {
                tracing::info!(
                    "E2EE: Auto-approving loan request {} for peer {}",
                    request_id,
                    sender_peer.name
                );

                let book_title = msg
                    .payload
                    .get("book_title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                match crate::api::peer::perform_loan_acceptance(
                    db,
                    &request_id,
                    msg.payload
                        .get("book_isbn")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                    book_title,
                    sender_peer,
                )
                .await
                {
                    Ok(result) => {
                        // Emit borrow_request notification (auto-approved)
                        crate::services::notification_service::emit(
                            db,
                            crate::domain::CreateNotification {
                                event_type: crate::domain::NotificationEventType::BorrowRequest,
                                title: book_title.to_string(),
                                body: Some(sender_peer.name.clone()),
                                ref_type: Some("peer".to_string()),
                                ref_id: Some(request_id.clone()),
                            },
                        )
                        .await;

                        return json!({
                            "status": "accepted",
                            "request_id": request_id,
                            "due_date": result.due_date,
                            "lender_name": result.lender_name,
                            "isbn": result.book_isbn,
                            "title": result.book_title,
                            "cover_url": result.book_cover_url,
                            "message": "Loan request auto-approved",
                        });
                    }
                    Err(e) => {
                        tracing::warn!(
                            "E2EE: Auto-approve failed for request {}: {} - staying pending",
                            request_id,
                            e
                        );
                        // Fall through to return "pending"
                    }
                }
            }

            // Emit borrow_request notification (only when NOT auto-approved)
            if status == "pending" {
                let book_title = msg
                    .payload
                    .get("book_title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                crate::services::notification_service::emit(
                    db,
                    crate::domain::CreateNotification {
                        event_type: crate::domain::NotificationEventType::BorrowRequest,
                        title: book_title.to_string(),
                        body: Some(sender_peer.name.clone()),
                        ref_type: Some("peer".to_string()),
                        ref_id: Some(request_id.clone()),
                    },
                )
                .await;
            }

            json!({ "request_id": request_id, "status": status, "message": "Loan request received" })
        }
        Err(e) => json!({ "error": e }),
    }
}

/// Relay variant: saves loan request and returns JSON payload for deposit.
pub async fn handle_loan_request_for_relay(
    db: &DatabaseConnection,
    sender_peer: &peer::Model,
    msg: &ClearMessage,
) -> serde_json::Value {
    handle_loan_request_payload(db, sender_peer, msg, true).await
}

/// Relay variant for a request the borrower no longer waits on: it is recorded
/// and refused if need be, but never approved automatically.
pub async fn handle_late_loan_request_for_relay(
    db: &DatabaseConnection,
    sender_peer: &peer::Model,
    msg: &ClearMessage,
) -> serde_json::Value {
    handle_loan_request_payload(db, sender_peer, msg, false).await
}

/// Handle an encrypted loan confirmation (delegates to `create_borrowed_copy` helper).
async fn handle_loan_confirmation(
    db: &DatabaseConnection,
    msg: &ClearMessage,
    sender_peer: &peer::Model,
) -> axum::response::Response {
    use crate::models::p2p_outgoing_request;

    let title = msg
        .payload
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let isbn = msg.payload.get("isbn").and_then(|v| v.as_str());
    let author = msg.payload.get("author").and_then(|v| v.as_str());
    let cover_url = msg.payload.get("cover_url").and_then(|v| v.as_str());
    let lender_name = msg
        .payload
        .get("lender_name")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown");
    let due_date = msg
        .payload
        .get("due_date")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown");

    let lender_request_id = msg.payload.get("request_id").and_then(|v| v.as_str());

    let requester_request_id = msg
        .payload
        .get("requester_request_id")
        .and_then(|v| v.as_str());

    if title.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing title" })),
        )
            .into_response();
    }

    tracing::info!(
        "E2EE: Loan confirmation for '{}' from {} (requester_request_id={:?})",
        title,
        lender_name,
        requester_request_id
    );

    // Guard: verify a matching pending outgoing request exists.
    // This prevents stale relay messages from creating orphan borrowed copies.
    let has_matching_request = if let Some(rr_id) = requester_request_id {
        p2p_outgoing_request::Entity::find_by_id(rr_id)
            .filter(p2p_outgoing_request::Column::Status.eq("pending"))
            .one(db)
            .await
            .ok()
            .flatten()
            .is_some()
    } else {
        // Backward compat: old confirmations without requester_request_id - match by ISBN
        let isbn_filter = isbn.unwrap_or_default();
        if !isbn_filter.is_empty() {
            p2p_outgoing_request::Entity::find()
                .filter(p2p_outgoing_request::Column::BookIsbn.eq(isbn_filter))
                .filter(p2p_outgoing_request::Column::Status.eq("pending"))
                .one(db)
                .await
                .ok()
                .flatten()
                .is_some()
        } else {
            // No ISBN, no requester_request_id - allow (best effort)
            true
        }
    };

    if !has_matching_request {
        tracing::warn!(
            "E2EE: No pending outgoing request for '{}' (requester_request_id={:?}, isbn={:?}), ignoring stale loan_confirmation",
            title,
            requester_request_id,
            isbn
        );
        return (
            StatusCode::OK,
            Json(json!({ "message": "No pending request for this confirmation, ignored" })),
        )
            .into_response();
    }

    // Create borrowed copy via shared helper
    let params = super::peer::BorrowedCopyParams {
        title,
        isbn,
        author,
        cover_url,
        lender_name,
        due_date,
        // The envelope was decrypted against this peer's key, so the sender is
        // authenticated: record it. The lender-reclaim path relies on this
        // column to identify the borrowed copy without trusting the ISBN.
        lender_peer_id: Some(sender_peer.id),
        // ADR-049: carry the authenticated lender's stable identity and the loan's
        // id at the lender, so a second synced device can notify them on return.
        lender_library_uuid: sender_peer.library_uuid.as_deref(),
        lender_request_id,
    };

    let result = match super::peer::create_borrowed_copy(db, &params).await {
        Ok(r) => r,
        Err((status, err_json)) => {
            return (status, Json(err_json)).into_response();
        }
    };

    // Update outgoing request with lender_request_id
    if let Some(lender_req_id) = lender_request_id {
        let outgoing = if let Some(rr_id) = requester_request_id {
            p2p_outgoing_request::Entity::find_by_id(rr_id)
                .filter(p2p_outgoing_request::Column::Status.is_in(["pending", "accepted"]))
                .one(db)
                .await
                .ok()
                .flatten()
        } else {
            let isbn_filter = isbn.unwrap_or_default();
            p2p_outgoing_request::Entity::find()
                .filter(p2p_outgoing_request::Column::BookIsbn.eq(isbn_filter))
                .filter(p2p_outgoing_request::Column::Status.is_in(["pending", "accepted"]))
                .one(db)
                .await
                .ok()
                .flatten()
        };
        if let Some(outgoing) = outgoing {
            let mut active: p2p_outgoing_request::ActiveModel = outgoing.into();
            active.lender_request_id = Set(Some(lender_req_id.to_string()));
            active.status = Set("accepted".to_string());
            active.book_id = Set(Some(result.book_id.clone()));
            active.updated_at = Set(chrono::Utc::now().to_rfc3339());
            if let Err(e) = active.update(db).await {
                tracing::warn!("E2EE: Failed to update outgoing request: {e}");
            }
        }
    }

    // Emit notification only for newly created copies
    if !result.already_existed {
        crate::services::notification_service::emit(
            db,
            crate::domain::CreateNotification {
                event_type: crate::domain::NotificationEventType::BorrowAccepted,
                title: title.to_string(),
                body: Some(sender_peer.name.clone()),
                ref_type: Some("loan".to_string()),
                ref_id: requester_request_id
                    .map(|s| s.to_string())
                    .or_else(|| lender_request_id.map(|s| s.to_string())),
            },
        )
        .await;
    }

    let msg = if result.already_existed {
        "Loan already confirmed"
    } else {
        "Loan confirmed"
    };
    (
        StatusCode::OK,
        Json(json!({
            "message": msg,
            "book_id": result.book_id,
            "copy_id": result.copy_id
        })),
    )
        .into_response()
}

/// Handle an encrypted loan offer (lender-initiated, no prior borrow request).
///
/// Same as `handle_loan_confirmation` but without the outgoing-request guard,
/// since the borrower never requested this loan.
async fn handle_loan_offer(
    db: &DatabaseConnection,
    msg: &ClearMessage,
    sender_peer: &peer::Model,
) -> axum::response::Response {
    let title = msg
        .payload
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let isbn = msg.payload.get("isbn").and_then(|v| v.as_str());
    let cover_url = msg.payload.get("cover_url").and_then(|v| v.as_str());
    let lender_name = msg
        .payload
        .get("lender_name")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown");
    let due_date = msg
        .payload
        .get("due_date")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown");

    if title.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing title" })),
        )
            .into_response();
    }

    let lender_request_id = msg.payload.get("request_id").and_then(|v| v.as_str());

    tracing::info!(
        "E2EE: Loan offer for '{}' from {} (request_id={:?})",
        title,
        lender_name,
        lender_request_id
    );

    let params = super::peer::BorrowedCopyParams {
        title,
        isbn,
        author: None,
        cover_url,
        lender_name,
        due_date,
        // Authenticated sender, same as the confirmation path.
        lender_peer_id: Some(sender_peer.id),
        // ADR-049: same stable-identity capture as the confirmation path.
        lender_library_uuid: sender_peer.library_uuid.as_deref(),
        lender_request_id,
    };

    let result = match super::peer::create_borrowed_copy(db, &params).await {
        Ok(r) => r,
        Err((status, err_json)) => {
            return (status, Json(err_json)).into_response();
        }
    };

    // Create p2p_outgoing_request so return_borrowed_book can notify the lender
    if !result.already_existed {
        if let Some(lender_req_id) = lender_request_id {
            use crate::models::p2p_outgoing_request;
            let outgoing_id = uuid::Uuid::new_v4().to_string();
            let outgoing = p2p_outgoing_request::ActiveModel {
                id: Set(outgoing_id),
                to_peer_id: Set(sender_peer.id),
                book_isbn: Set(isbn.unwrap_or_default().to_string()),
                book_title: Set(title.to_string()),
                status: Set("accepted".to_string()),
                lender_request_id: Set(Some(lender_req_id.to_string())),
                book_id: Set(Some(result.book_id.clone())),
                created_at: Set(chrono::Utc::now().to_rfc3339()),
                updated_at: Set(chrono::Utc::now().to_rfc3339()),
            };
            if let Err(e) = p2p_outgoing_request::Entity::insert(outgoing)
                .exec(db)
                .await
            {
                tracing::warn!("E2EE: Failed to create p2p_outgoing_request for loan_offer: {e}");
            }
        }

        // The receiver never asked for this loan, so it is announced as an offer,
        // not as the acceptance of a request they never made.
        crate::services::notification_service::emit(
            db,
            crate::domain::CreateNotification {
                event_type: crate::domain::NotificationEventType::LoanOffered,
                title: title.to_string(),
                body: Some(sender_peer.name.clone()),
                ref_type: Some("loan".to_string()),
                ref_id: Some(result.copy_id.to_string()),
            },
        )
        .await;
    }

    let msg = if result.already_existed {
        "Loan offer already processed"
    } else {
        "Loan offer accepted"
    };
    (
        StatusCode::OK,
        Json(json!({
            "message": msg,
            "book_id": result.book_id,
            "copy_id": result.copy_id
        })),
    )
        .into_response()
}

/// Handle a book sync request - return local books as JSON payload.
///
/// Also includes `avatar_config` and `library_name` so relay-only peers (e.g. on 5G
/// where the LAN /api/config call would fail) can still update the peer's avatar and
/// display name from the relay response.
pub async fn handle_book_sync_request(
    db: &DatabaseConnection,
    client_catalog_hash: Option<&str>,
) -> serde_json::Value {
    use crate::models::book;

    // Canary first: if the requester is already in sync, send a tiny
    // "unchanged" payload (~80 bytes) instead of the full catalog (~95 KB
    // for a 110-book library). Sender side will skip its local cache
    // upsert when it sees this status.
    let current_hash = crate::models::Book::compute_catalog_hash(db).await;
    if let Some(client_hash) = client_catalog_hash
        && client_hash == current_hash
    {
        return json!({
            "status": "unchanged",
            "catalog_hash": current_hash,
        });
    }

    // Same privacy pipeline as every other peer-facing catalog lane
    // (`/api/books`, the delta responder, the page/search handlers below):
    // drop private books, then redact personal annotations. This lane
    // historically sent the raw models; the receiving cache upsert only
    // reads bibliographic fields plus `owned`/`available_copies`/`added_at`,
    // all of which redaction preserves. `redact_for_peer` also derives the
    // additive `wanted` flag from `reading_status` before stripping it, so
    // the peer's wishlist keeps circulating (the inverse wishlist marker
    // depends on it). Filter private BEFORE redact: redaction blanks the
    // `private` field, so a later filter could no longer see it.
    let books = book::Entity::find()
        .filter(book::Column::Private.eq(false))
        .all(db)
        .await
        .unwrap_or_default();
    let mut book_dtos = crate::models::Book::populate_authors(db, books).await;
    for b in &mut book_dtos {
        b.redact_for_peer();
    }
    let hub_prefix = crate::models::Book::hub_cover_prefix(db).await;
    crate::models::Book::rewrite_cover_urls_for_relay(
        &mut book_dtos,
        hub_prefix.as_deref(),
        crate::api::frb::covers_dir().map(|d| d.as_path()),
    );

    let avatar_config: Option<serde_json::Value> =
        crate::models::installation_profile::Entity::find_by_id(1)
            .one(db)
            .await
            .ok()
            .flatten()
            .and_then(|p| p.avatar_config)
            .and_then(|s| serde_json::from_str(&s).ok());

    let library_name: Option<String> = crate::models::library_config::Entity::find_by_id(1)
        .one(db)
        .await
        .ok()
        .flatten()
        .map(|c| c.name);

    let mut payload = json!({
        "status": "updated",
        "books": book_dtos,
        "catalog_hash": current_hash,
    });
    if let Some(avatar) = avatar_config {
        payload["avatar_config"] = avatar;
    }
    if let Some(name) = library_name {
        payload["library_name"] = json!(name);
    }
    payload
}

/// Handle a search request - search local books and return results.
pub async fn handle_search_request(
    db: &DatabaseConnection,
    msg: &ClearMessage,
) -> serde_json::Value {
    use crate::models::book;
    use sea_orm::sea_query::Expr;

    let query = msg
        .payload
        .get("query")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let books = book::Entity::find()
        .filter(book::Column::Private.eq(false))
        .filter(
            Condition::any()
                .add(book::Column::Title.contains(query))
                .add(
                    Expr::col(book::Column::Id)
                        .in_subquery(crate::models::Book::author_search_subquery(query)),
                ),
        )
        .all(db)
        .await
        .unwrap_or_default();

    // Same privacy pipeline as `handle_book_sync_request`: private books are
    // filtered in the query, personal annotations are stripped here. Redact
    // after `populate_authors`, which overlays `reading_status = "borrowed"`.
    let mut book_dtos = crate::models::Book::populate_authors(db, books).await;
    for b in &mut book_dtos {
        b.redact_for_peer();
    }
    let hub_prefix = crate::models::Book::hub_cover_prefix(db).await;
    crate::models::Book::rewrite_cover_urls_for_relay(
        &mut book_dtos,
        hub_prefix.as_deref(),
        crate::api::frb::covers_dir().map(|d| d.as_path()),
    );
    json!({ "results": book_dtos })
}

/// Resolve the book a lender just reclaimed, delete the copies borrowed from
/// them, and return the book. Returns `None` when the book cannot be identified.
///
/// This runs on an inbound message, with nobody in front of the screen, so it
/// never deletes the book and never writes `owned`. A book read but not owned is
/// a first-class state carrying reading dates, a rating and notes; only the user
/// may remove a book from their library. `create_borrowed_copy` also attaches a
/// borrowed copy to an existing book row matched by ISBN, so the reclaimed loan
/// may hang off a book the user genuinely owns.
async fn release_reclaimed_book(
    db: &DatabaseConnection,
    lender_peer_id: i32,
    book_id: Option<&str>,
    book_isbn: &str,
) -> Option<crate::models::book::Model> {
    let bk = match book_id {
        Some(id) => crate::models::book::Entity::find_by_id(id)
            .one(db)
            .await
            .ok()
            .flatten(),
        None => resolve_reclaimed_book_by_lender(db, lender_peer_id, book_isbn).await,
    }?;

    // Scope the purge to the copies this lender actually lent, through the helper the
    // plaintext reclaim path shares. Deleting every "borrowed" copy of the row would
    // take a contact loan, a permanent copy the user owns, or another peer's live loan.
    crate::services::loan_service::purge_copies_lent_by(db, &bk.id, lender_peer_id).await;

    tracing::info!(
        "E2EE: Book {} kept after lender reclaim (owned={}, reading_status='{}')",
        bk.id,
        bk.owned,
        bk.reading_status
    );
    Some(bk)
}

/// Identify a reclaimed book for outgoing requests written before `book_id`.
///
/// Resolves through a copy actually borrowed from this lender instead of a bare
/// ISBN lookup: a book lent without an ISBN is stored as `""`, which matches an
/// arbitrary row, and a shared ISBN matches a book the borrower owns. Refuses to
/// guess when the lender has several borrowed books left and no ISBN separates
/// them: leaving a stale copy is recoverable, touching the wrong book is not.
async fn resolve_reclaimed_book_by_lender(
    db: &DatabaseConnection,
    lender_peer_id: i32,
    book_isbn: &str,
) -> Option<crate::models::book::Model> {
    use crate::models::{book, copy};

    let mut query = copy::Entity::find()
        .filter(copy::Column::Status.eq("borrowed"))
        .filter(copy::Column::IsTemporary.eq(true))
        .filter(copy::Column::LenderPeerId.eq(lender_peer_id))
        .find_also_related(book::Entity);

    if !book_isbn.is_empty() {
        query = query.filter(book::Column::Isbn.eq(book_isbn));
    }

    let mut books: Vec<book::Model> = query
        .all(db)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, bk)| bk)
        .collect();
    books.sort_by(|a, b| a.id.cmp(&b.id));
    books.dedup_by(|a, b| a.id == b.id);

    match books.len() {
        1 => books.pop(),
        n => {
            tracing::warn!(
                "E2EE: lender reclaim matched {n} candidate books (isbn='{book_isbn}'), \
                 leaving copies untouched"
            );
            None
        }
    }
}

/// Handle a status update from a peer (loan status change notification).
///
/// This handler serves two directions:
/// - Lender → Borrower (accepted/rejected): updates `p2p_outgoing_request`
/// - Borrower → Lender (returned): updates `p2p_request` + loan + copy
/// - Borrower → Lender (cancelled): removes its `p2p_request` while still pending
pub(crate) async fn handle_status_update(
    db: &DatabaseConnection,
    msg: &ClearMessage,
    sender_peer: &peer::Model,
) -> axum::response::Response {
    use crate::models::{contact, copy, loan, p2p_outgoing_request, p2p_request, peer};

    let loan_id = msg
        .payload
        .get("loan_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let status = msg
        .payload
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if loan_id.is_empty() || status.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing loan_id or status" })),
        )
            .into_response();
    }

    // 1. Try borrower-side: update outgoing request (lender sent us accept/reject/returned)
    let outgoing = match p2p_outgoing_request::Entity::find_by_id(loan_id)
        .one(db)
        .await
    {
        Ok(Some(req)) => {
            // `loan_id` comes from the sender's payload, so a paired peer could name a
            // loan granted by someone else and drive its status (and, on "returned",
            // the copy cleanup below). Only the lender of a loan may move it.
            //
            // Every writer of `p2p_outgoing_requests` now records the lender's real
            // `peers.id`, including the plaintext loan-offer endpoint, so this check
            // runs unconditionally. It used to step aside for a `to_peer_id == 0`
            // sentinel that the foreign key to `peers(id)` never let reach the table.
            if req.to_peer_id != sender_peer.id {
                tracing::warn!(
                    "E2EE: peer {} sent a status update for a loan granted by peer {}, rejecting",
                    sender_peer.id,
                    req.to_peer_id
                );
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "This loan belongs to another peer" })),
                )
                    .into_response();
            }
            Some(req)
        }
        // A loan born from an OFFER has no borrower request id the lender could
        // know: the lender sends its own request id, which `handle_loan_offer`
        // stored in `lender_request_id`, never as our primary key. Ownership is
        // part of the query: only a loan granted by the authenticated sender can
        // match, so a peer naming someone else's lender_request_id resolves to
        // nothing and falls through to the not-found path below.
        Ok(None) => p2p_outgoing_request::Entity::find()
            .filter(p2p_outgoing_request::Column::LenderRequestId.eq(loan_id))
            .filter(p2p_outgoing_request::Column::ToPeerId.eq(sender_peer.id))
            .one(db)
            .await
            .ok()
            .flatten(),
        Err(_) => None,
    };

    if let Some(req) = outgoing {
        let local_request_id = req.id.clone();
        let book_isbn = req.book_isbn.clone();
        let book_title = req.book_title.clone();
        let book_id = req.book_id.clone();
        let mut active: p2p_outgoing_request::ActiveModel = req.into();
        active.status = Set(status.to_string());
        active.updated_at = Set(chrono::Utc::now().to_rfc3339());
        match active.update(db).await {
            Ok(_) => {
                tracing::info!(
                    "E2EE: Updated outgoing request {} to '{}'",
                    local_request_id,
                    status
                );
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("Failed to update: {e}") })),
                )
                    .into_response();
            }
        }

        // If the lender reclaimed the book, drop the copies borrowed from them.
        // The book row stays: see `release_reclaimed_book`.
        if status == "returned"
            && let Some(bk) =
                release_reclaimed_book(db, sender_peer.id, book_id.as_deref(), &book_isbn).await
        {
            // Emit book_reclaimed notification on borrower side (lender took the book back).
            // Reference the local request row: for an offer-born loan the wire
            // `loan_id` is the lender's id, meaningless on this device.
            crate::services::notification_service::emit(
                db,
                crate::domain::CreateNotification {
                    event_type: crate::domain::NotificationEventType::BookReclaimed,
                    title: bk.title.clone(),
                    body: Some(sender_peer.name.clone()),
                    ref_type: Some("loan".to_string()),
                    ref_id: Some(local_request_id.clone()),
                },
            )
            .await;
        }

        // Emit borrow_rejected notification on borrower side
        if status == "rejected" {
            crate::services::notification_service::emit(
                db,
                crate::domain::CreateNotification {
                    event_type: crate::domain::NotificationEventType::BorrowRejected,
                    title: book_title.clone(),
                    body: Some(sender_peer.name.clone()),
                    ref_type: Some("loan".to_string()),
                    ref_id: Some(local_request_id.clone()),
                },
            )
            .await;
        }

        return (StatusCode::OK, Json(json!({ "message": "Status updated" }))).into_response();
    }

    // 2. Lender-side. The borrower cancelling names its own request id. Only a
    // request still pending is removed: once accepted, the loan stands. The sender
    // is part of the query, so a peer cannot cancel someone else's request.
    if status == "cancelled" {
        return match p2p_request::Entity::delete_many()
            .filter(p2p_request::Column::RequesterRequestId.eq(loan_id))
            .filter(p2p_request::Column::FromPeerId.eq(sender_peer.id))
            .filter(p2p_request::Column::Status.eq("pending"))
            .exec(db)
            .await
        {
            Ok(_) => (
                StatusCode::OK,
                Json(json!({ "message": "Request cancelled" })),
            )
                .into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Failed to cancel: {e}") })),
            )
                .into_response(),
        };
    }

    // Then an update of an incoming request (borrower sent us return)
    let incoming = p2p_request::Entity::find_by_id(loan_id).one(db).await;
    match incoming {
        Ok(Some(req)) => {
            // `loan_id` is sender-supplied: only the borrower who made the request
            // may report on it. Without this, any paired peer could close someone
            // else's loan and flip the copy back to available while the borrower
            // still holds the book.
            if req.from_peer_id != sender_peer.id {
                tracing::warn!(
                    "E2EE: peer {} sent a status update for a request made by peer {}, rejecting",
                    sender_peer.id,
                    req.from_peer_id
                );
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "This request belongs to another peer" })),
                )
                    .into_response();
            }

            // Process return logic (same as update_request_status for "returned")
            if status == "returned" && req.status == "accepted" {
                // Find peer → contact → book → loan → mark returned + copy available
                if let Ok(Some(the_peer)) = peer::Entity::find_by_id(req.from_peer_id).one(db).await
                {
                    let the_contact = contact::Entity::find()
                        .filter(contact::Column::Name.eq(&the_peer.name))
                        .filter(contact::Column::Type.eq("Library"))
                        .one(db)
                        .await
                        .unwrap_or(None);

                    if let Some(the_contact) = the_contact {
                        let book = crate::api::peer::resolve_requested_book(
                            db,
                            req.book_id.as_deref(),
                            &req.book_isbn,
                        )
                        .await
                        .unwrap_or(None);

                        if let Some(book) = book {
                            let copies = copy::Entity::find()
                                .filter(copy::Column::BookId.eq(book.id))
                                .all(db)
                                .await
                                .unwrap_or_default();

                            let copy_ids: Vec<String> =
                                copies.iter().map(|c| c.id.clone()).collect();

                            let active_loan = loan::Entity::find()
                                .filter(loan::Column::ContactId.eq(the_contact.id))
                                .filter(loan::Column::Status.eq("active"))
                                .filter(loan::Column::CopyId.is_in(copy_ids))
                                .one(db)
                                .await
                                .unwrap_or(None);

                            if let Some(l) = active_loan {
                                let copy_id = l.copy_id.clone();
                                let mut active_loan: loan::ActiveModel = l.into();
                                active_loan.status = Set("returned".to_string());
                                active_loan.return_date =
                                    Set(Some(chrono::Utc::now().to_rfc3339()));
                                active_loan.updated_at = Set(chrono::Utc::now().to_rfc3339());
                                let _ = active_loan.update(db).await;

                                if let Some(the_copy) = copy::Entity::find_by_id(copy_id)
                                    .one(db)
                                    .await
                                    .ok()
                                    .flatten()
                                {
                                    let mut active_copy: copy::ActiveModel = the_copy.into();
                                    active_copy.status = Set("available".to_string());
                                    let _ = active_copy.update(db).await;
                                }

                                tracing::info!(
                                    "E2EE: Processed return for request {} — loan + copy updated",
                                    loan_id
                                );

                                // Emit book_returned notification
                                crate::services::notification_service::emit(
                                    db,
                                    crate::domain::CreateNotification {
                                        event_type:
                                            crate::domain::NotificationEventType::BookReturned,
                                        title: book.title.clone(),
                                        body: Some(the_peer.name.clone()),
                                        ref_type: Some("loan".to_string()),
                                        ref_id: Some(loan_id.to_string()),
                                    },
                                )
                                .await;
                            }
                        }
                    }
                }
            }

            // Update the incoming request status
            let mut active: p2p_request::ActiveModel = req.into();
            active.status = Set(status.to_string());
            active.updated_at = Set(chrono::Utc::now().to_rfc3339());
            match active.update(db).await {
                Ok(_) => {
                    tracing::info!("E2EE: Updated incoming request {} to '{}'", loan_id, status);
                    (StatusCode::OK, Json(json!({ "message": "Status updated" }))).into_response()
                }
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("Failed to update: {e}") })),
                )
                    .into_response(),
            }
        }
        Ok(None) => {
            tracing::warn!(
                "E2EE: status_update for unknown request {} (not in outgoing or incoming)",
                loan_id
            );
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Request not found" })),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

// ── Peer disconnect handler ────────────────────────────────────────────

/// Handle a disconnect notification from a remote peer (E2EE path).
///
/// The E2EE envelope already authenticates the sender. As an additional defense,
/// we perform a re-handshake to confirm the sender really initiated the disconnect.
/// For relay-only peers the re-handshake will timeout, which is acceptable since
/// E2EE authentication is already sufficient.
async fn handle_peer_disconnect(
    state: &AppState,
    sender_peer: &peer::Model,
    our_library_uuid: Option<&str>,
) -> axum::response::Response {
    let db = state.db();
    let peer_name = sender_peer.name.clone();
    let peer_id = sender_peer.id;

    // Re-handshake: confirm with the sender
    if let Some(uuid) = our_library_uuid {
        match crate::api::peer::verify_disconnect_with_peer(&sender_peer.url, uuid).await {
            Some(false) => {
                tracing::warn!(
                    "E2EE: Re-handshake failed - peer {} denied disconnect",
                    peer_name
                );
                return (
                    StatusCode::CONFLICT,
                    Json(json!({ "error": "Peer denied the disconnect" })),
                )
                    .into_response();
            }
            Some(true) | None => {
                // Confirmed or unreachable (relay-only peer) - proceed
            }
        }
    }

    match crate::services::hub_catalog_readers::delete_peer_that_left(db, sender_peer).await {
        Ok(()) => {
            tracing::info!(
                "E2EE: Peer {} ({}) removed via disconnect notification",
                peer_name,
                peer_id
            );
            crate::api::peer::revoke_hub_follow_for_peer(state, sender_peer);
            (
                StatusCode::OK,
                Json(json!({ "message": "Disconnect acknowledged" })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(
                "E2EE: Failed to delete peer {} after disconnect notification: {}",
                peer_id,
                e
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Failed to remove peer: {}", e) })),
            )
                .into_response()
        }
    }
}

// ── Delta sync handler (ADR-029) ──────────────────────────────────────

/// Number of operation-log rows a `catalog_delta_request` asks for, clamped
/// to what the responder accepts.
pub fn catalog_delta_request_limit(msg: &ClearMessage) -> i64 {
    use crate::api::books::{DELTA_DEFAULT_LIMIT, DELTA_MAX_LIMIT};

    msg.payload
        .get("limit")
        .and_then(|v| v.as_i64())
        .map(|n| n.clamp(1, DELTA_MAX_LIMIT))
        .unwrap_or(DELTA_DEFAULT_LIMIT)
}

/// Handle a `catalog_delta_request` over E2EE (direct LAN or relay).
///
/// Mirrors the HTTP `list_books_delta` path: reuses `build_book_delta_response`
/// so any privacy / redaction change lands on both transports at once.
///
/// The response payload always carries `reset_required` (boolean) so the
/// requester can branch without inspecting envelope-level status codes. When
/// `reset_required=true`, `operations` is empty and `latest_cursor` echoes
/// the caller's cursor unchanged — the requester MUST fall back to the full
/// `library_manifest_request` loop (ADR-012) to rebuild state.
pub async fn handle_catalog_delta_request(
    state: &crate::infrastructure::AppState,
    msg: &ClearMessage,
) -> serde_json::Value {
    use crate::api::books::BookDeltaOutcome;

    let since = msg.payload.get("since").and_then(|v| v.as_i64());
    let limit = catalog_delta_request_limit(msg);

    // Peer callers are never "owner" — the E1 privacy pipeline must run.
    // Relay cover-rewrite: peer may have no LAN route back (5G), so absolute
    // hub URLs (or `None`) must replace local `/api/books/{id}/cover` paths.
    let hub_prefix = crate::models::Book::hub_cover_prefix(state.db()).await;
    let cover_mode = crate::api::books::CoverRewriteMode::Relay { hub_prefix };
    let outcome =
        match crate::api::books::build_book_delta_response(state, since, limit, false, cover_mode)
            .await
        {
            Ok(o) => o,
            Err(e) => {
                tracing::error!("catalog_delta_request: build_book_delta_response failed: {e}");
                return json!({
                    "operations": [],
                    "latest_cursor": since.unwrap_or(0),
                    "has_more": false,
                    "reset_required": false,
                    "error": "internal",
                });
            }
        };

    match outcome {
        BookDeltaOutcome::ResetRequired { current_cursor, .. } => json!({
            "operations": [],
            "latest_cursor": since.unwrap_or(0),
            "has_more": false,
            "reset_required": true,
            // Responder's current `operation_log` max id. The requester MUST
            // NOT adopt this as its new cursor until it has rebuilt state via
            // the legacy full-catalog flow; once that succeeds, persisting
            // this value breaks the reset loop so the next sync is a delta.
            // Additive field: old clients ignore it.
            "current_cursor": current_cursor,
        }),
        BookDeltaOutcome::Delta {
            operations,
            latest_cursor,
            has_more,
        } => json!({
            "operations": operations,
            "latest_cursor": latest_cursor,
            "has_more": has_more,
            "reset_required": false,
        }),
    }
}

// ── Avatar sync handler (ADR-025) ─────────────────────────────────────

/// Handle an `avatar_sync_request` over E2EE (direct LAN or relay).
///
/// Returns the local `installation_profile.avatar_config` (parsed JSON, or
/// null if absent / malformed) and `library_config.name` so the requester
/// can refresh both in a single round-trip. The request payload is empty
/// (`{}`), so no input validation is required — any shape is tolerated.
pub async fn handle_avatar_sync_request(
    state: &crate::infrastructure::AppState,
    _msg: &ClearMessage,
) -> serde_json::Value {
    let db = state.db();

    let avatar_config: Option<serde_json::Value> =
        crate::models::installation_profile::Entity::find_by_id(1)
            .one(db)
            .await
            .ok()
            .flatten()
            .and_then(|p| p.avatar_config)
            .and_then(|s| serde_json::from_str(&s).ok());

    let library_name: Option<String> = crate::models::library_config::Entity::find_by_id(1)
        .one(db)
        .await
        .ok()
        .flatten()
        .map(|c| c.name);

    json!({
        "avatar_config": avatar_config,
        "library_name": library_name,
    })
}

// ── Library sync handlers (ADR-012) ───────────────────────────────────

/// Handle a library manifest request - return catalog hash and book count.
/// Used for quick "has anything changed?" checks (like HTTP ETag).
/// Includes `library_uuid` so the requester can detect stale node IDs.
pub async fn handle_library_manifest_request(
    db: &DatabaseConnection,
    library_uuid: Option<&str>,
) -> serde_json::Value {
    use crate::models::book;

    // Private books never leave the device: the count, last_updated and the
    // preview below only cover public books. compute_catalog_hash keeps the
    // full catalog on purpose (a superset hash can only cost a spurious full
    // sync, never a missed one).
    let books = book::Entity::find()
        .filter(book::Column::Private.eq(false))
        .all(db)
        .await
        .unwrap_or_default();

    let total_books = books.len();

    // Shared with `handle_book_sync_request` so manifest preview and full
    // sync agree on what "current catalog" means.
    let hash = crate::models::Book::compute_catalog_hash(db).await;

    let last_updated = books
        .iter()
        .map(|b| b.updated_at.as_str())
        .max()
        .unwrap_or("")
        .to_string();

    // Preview: up to 8 books with covers (shown before pages arrive)
    let preview_books: Vec<serde_json::Value> = {
        use sea_orm::QueryOrder;
        let with_covers = book::Entity::find()
            .filter(book::Column::Private.eq(false))
            .filter(book::Column::CoverUrl.is_not_null())
            .order_by_desc(book::Column::UpdatedAt)
            .all(db)
            .await
            .unwrap_or_default();
        let preview: Vec<_> = with_covers.into_iter().take(8).collect();
        let mut preview_dtos = crate::models::Book::populate_authors(db, preview).await;
        let hub_prefix = crate::models::Book::hub_cover_prefix(db).await;
        crate::models::Book::rewrite_cover_urls_for_relay(
            &mut preview_dtos,
            hub_prefix.as_deref(),
            crate::api::frb::covers_dir().map(|d| d.as_path()),
        );
        preview_dtos
            .iter()
            .map(|b| {
                json!({
                    "id": b.id,
                    "title": b.title,
                    "author": b.author,
                    "isbn": b.isbn,
                    "cover_url": b.cover_url,
                    "added_at": b.added_at,
                })
            })
            .collect()
    };

    // Include our library name so the requesting peer can update their
    // local record if we renamed (relay peers have no other sync path).
    // `library_config` is the authoritative name: the legacy `libraries` row
    // keeps its hardcoded seed on installs that never edited the name.
    let library_name: Option<String> = crate::models::library_config::Entity::find_by_id(1)
        .one(db)
        .await
        .ok()
        .flatten()
        .map(|c| c.name);

    json!({
        "total_books": total_books,
        "catalog_hash": hash,
        "last_updated": last_updated,
        "preview_books": preview_books,
        "library_name": library_name,
        "library_uuid": library_uuid,
    })
}

/// Handle a library page request - return paginated books (browse profile).
/// Cursor-based pagination: { cursor: null|int, limit: 50 }
pub async fn handle_library_page_request(
    db: &DatabaseConnection,
    msg: &ClearMessage,
) -> serde_json::Value {
    use crate::models::book;
    use sea_orm::QueryOrder;

    let cursor = msg
        .payload
        .get("cursor")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let limit = msg
        .payload
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(50)
        .min(50) as usize;

    let mut query = book::Entity::find()
        .filter(book::Column::Private.eq(false))
        .order_by_asc(book::Column::Id);
    if let Some(c) = cursor {
        query = query.filter(book::Column::Id.gt(c));
    }

    let books = query.all(db).await.unwrap_or_default();

    // Same rule as the manifest: private books stay out of the count.
    let total = book::Entity::find()
        .filter(book::Column::Private.eq(false))
        .count(db)
        .await
        .unwrap_or(0) as i64;

    let page: Vec<_> = books.into_iter().take(limit).collect();
    let next_cursor = page.last().map(|b| b.id.clone());

    // Populate authors for browse profile
    let mut book_dtos = crate::models::Book::populate_authors(db, page).await;
    let hub_prefix = crate::models::Book::hub_cover_prefix(db).await;
    crate::models::Book::rewrite_cover_urls_for_relay(
        &mut book_dtos,
        hub_prefix.as_deref(),
        crate::api::frb::covers_dir().map(|d| d.as_path()),
    );

    // Browse profile: only title, author, isbn, cover_url, added_at
    // (~270 bytes/book). `added_at` is required for the "new" badge.
    let browse_books: Vec<serde_json::Value> = book_dtos
        .iter()
        .map(|b| {
            json!({
                "id": b.id,
                "title": b.title,
                "author": b.author,
                "isbn": b.isbn,
                "cover_url": b.cover_url,
                "added_at": b.added_at,
            })
        })
        .collect();

    json!({
        "books": browse_books,
        "next_cursor": next_cursor,
        "total": total,
    })
}

/// Handle a paginated library browse request via direct E2EE (offset-based).
/// Unlike `handle_library_page_request` (cursor-based, for relay), this uses
/// page/limit pagination matching the `/api/books` endpoint.
pub async fn handle_library_browse_request(
    db: &DatabaseConnection,
    msg: &ClearMessage,
) -> serde_json::Value {
    use crate::models::book;
    use sea_orm::{PaginatorTrait, QueryFilter, QueryOrder};

    let page = msg
        .payload
        .get("page")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let limit = msg
        .payload
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(20)
        .min(50);

    let query = book::Entity::find()
        .filter(book::Column::Owned.eq(true))
        .filter(book::Column::Private.eq(false))
        .order_by_asc(book::Column::ShelfPosition);

    let paginator = query.paginate(db, limit);
    let total = paginator.num_items().await.unwrap_or(0);
    let books = paginator.fetch_page(page).await.unwrap_or_default();

    // Same privacy pipeline as `handle_book_sync_request`: private books are
    // filtered in the query, personal annotations are stripped here.
    let mut book_dtos = crate::models::Book::populate_authors(db, books).await;
    for b in &mut book_dtos {
        b.redact_for_peer();
    }
    let hub_prefix = crate::models::Book::hub_cover_prefix(db).await;
    crate::models::Book::rewrite_cover_urls_for_relay(
        &mut book_dtos,
        hub_prefix.as_deref(),
        crate::api::frb::covers_dir().map(|d| d.as_path()),
    );
    let has_more = ((page + 1) * limit) < total;

    json!({
        "books": book_dtos,
        "total": total,
        "has_more": has_more,
    })
}

/// Handle a library search request via relay - search local books and return results.
/// Separate from handle_search_request to keep the existing one untouched.
pub async fn handle_library_search_via_relay(
    db: &DatabaseConnection,
    msg: &ClearMessage,
) -> serde_json::Value {
    use crate::models::book;
    use sea_orm::sea_query::Expr;

    let query = msg
        .payload
        .get("query")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let limit = msg
        .payload
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(20)
        .min(50) as usize;

    let books = book::Entity::find()
        .filter(book::Column::Private.eq(false))
        .filter(
            Condition::any()
                .add(book::Column::Title.contains(query))
                .add(
                    Expr::col(book::Column::Id)
                        .in_subquery(crate::models::Book::author_search_subquery(query)),
                ),
        )
        .all(db)
        .await
        .unwrap_or_default();

    let total_matches = books.len();
    let page: Vec<_> = books.into_iter().take(limit).collect();
    let mut book_dtos = crate::models::Book::populate_authors(db, page).await;
    let hub_prefix = crate::models::Book::hub_cover_prefix(db).await;
    crate::models::Book::rewrite_cover_urls_for_relay(
        &mut book_dtos,
        hub_prefix.as_deref(),
        crate::api::frb::covers_dir().map(|d| d.as_path()),
    );

    // Browse profile (added_at needed for the "new" badge)
    let browse_books: Vec<serde_json::Value> = book_dtos
        .iter()
        .map(|b| {
            json!({
                "id": b.id,
                "title": b.title,
                "author": b.author,
                "isbn": b.isbn,
                "cover_url": b.cover_url,
                "added_at": b.added_at,
            })
        })
        .collect();

    json!({
        "books": browse_books,
        "total_matches": total_matches,
    })
}

// ── Response sealing helper ────────────────────────────────────────────

/// Seal a response payload back to the sender peer.
fn seal_response(
    crypto_service: &std::sync::Arc<
        crate::services::crypto_service::CryptoService<
            crate::infrastructure::nonce_store::SqliteNonceStore,
        >,
    >,
    sender_peer_info: &PeerInfo,
    message_type: &str,
    payload: serde_json::Value,
) -> axum::response::Response {
    let response_msg = ClearMessage {
        message_type: message_type.to_string(),
        payload,
        timestamp: chrono::Utc::now().timestamp(),
        message_id: uuid::Uuid::new_v4().to_string(),
        correlation_id: None,
        reply_to_mailbox: None,
        reply_to_write_token: None,
    };

    match crypto_service.seal(&sender_peer_info.x25519_public, &response_msg) {
        Ok(envelope) => (
            StatusCode::OK,
            [(
                axum::http::header::HeaderName::from_static("x-e2ee"),
                axum::http::header::HeaderValue::from_static("true"),
            )],
            Json(envelope),
        )
            .into_response(),
        Err(e) => {
            tracing::error!("E2EE: Failed to seal response: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to encrypt response" })),
            )
                .into_response()
        }
    }
}

/// Handle a request_status_query: look up the local p2p_request by requester_request_id
/// and return its current status. This allows borrowers to poll for status changes
/// when asynchronous callbacks fail (e.g., cross-network scenarios).
pub async fn handle_request_status_query(
    db: &DatabaseConnection,
    msg: &ClearMessage,
) -> serde_json::Value {
    use crate::models::p2p_request;

    let requester_request_id = msg
        .payload
        .get("requester_request_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if requester_request_id.is_empty() {
        return json!({ "error": "Missing requester_request_id" });
    }

    // Find the request by the borrower's outgoing ID
    let request = p2p_request::Entity::find()
        .filter(p2p_request::Column::RequesterRequestId.eq(requester_request_id))
        .one(db)
        .await
        .ok()
        .flatten();

    match request {
        Some(req) => {
            let mut response = json!({
                "requester_request_id": requester_request_id,
                "status": req.status,
            });

            // If accepted, include loan details so borrower can create the borrowed copy
            if req.status == "accepted" {
                // Get lender name and due date from the loan
                let lender_name =
                    crate::utils::library_helpers::resolve_lender_display_name(db).await;

                let book = crate::api::peer::resolve_requested_book(
                    db,
                    req.book_id.as_deref(),
                    &req.book_isbn,
                )
                .await
                .unwrap_or(None);

                if let Some(book) = &book {
                    // The response may travel via the hub relay: a local cover
                    // path must not leave the device.
                    let hub_prefix = crate::models::Book::hub_cover_prefix(db).await;
                    response["isbn"] = json!(book.isbn);
                    response["title"] = json!(book.title);
                    response["cover_url"] = json!(crate::models::Book::safe_cover_url_for_relay(
                        book.cover_url.as_deref(),
                        &book.id,
                        Some(book.updated_at.as_str()),
                        hub_prefix.as_deref(),
                        crate::api::frb::covers_dir().map(|d| d.as_path()),
                    ));
                }

                response["lender_name"] = json!(lender_name);
                response["request_id"] = json!(req.id);

                // Find loan due_date via copy/loan chain
                if let Some(book) = book {
                    let copies = crate::models::copy::Entity::find()
                        .filter(crate::models::copy::Column::BookId.eq(book.id))
                        .all(db)
                        .await
                        .unwrap_or_default();
                    let copy_ids: Vec<String> = copies.iter().map(|c| c.id.clone()).collect();
                    if !copy_ids.is_empty()
                        && let Ok(Some(loan)) = crate::models::loan::Entity::find()
                            .filter(crate::models::loan::Column::CopyId.is_in(copy_ids))
                            .filter(crate::models::loan::Column::Status.eq("active"))
                            .one(db)
                            .await
                    {
                        response["due_date"] = json!(loan.due_date);
                    }
                }
            }

            response
        }
        None => {
            json!({ "requester_request_id": requester_request_id, "status": "not_found" })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};

    async fn setup_test_db() -> sea_orm::DatabaseConnection {
        crate::db::init_db("sqlite::memory:")
            .await
            .expect("Failed to init in-memory DB")
    }

    /// Update the seeded installation_profile (id=1) to set an avatar_config.
    async fn set_avatar_config(db: &sea_orm::DatabaseConnection, avatar_json: &str) {
        use crate::models::installation_profile::Entity as ProfileEntity;
        let profile = ProfileEntity::find_by_id(1)
            .one(db)
            .await
            .expect("DB error")
            .expect("Default profile missing");
        let mut active = profile.into_active_model();
        active.avatar_config = Set(Some(avatar_json.to_string()));
        active
            .save(db)
            .await
            .expect("Failed to update avatar_config");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn book_sync_response_includes_avatar_and_library_name() {
        let db = setup_test_db().await;
        // init_db seeds installation_profile (id=1, no avatar) and a non
        // placeholder library_config name (see utils/default_library_name.rs).
        let avatar_json = r#"{"style":"lorelei","seed":"alice"}"#;
        set_avatar_config(&db, avatar_json).await;

        let response = handle_book_sync_request(&db, None).await;

        assert!(
            response.get("avatar_config").is_some(),
            "book_sync_request response must include avatar_config for relay sync"
        );
        assert_eq!(
            response["avatar_config"]["style"].as_str(),
            Some("lorelei"),
            "avatar_config style must match what was stored"
        );
        let library_name = response["library_name"]
            .as_str()
            .expect("book_sync_request response must include library_name");
        assert!(
            !library_name.trim().is_empty(),
            "library_name must not be empty"
        );
        assert_ne!(
            library_name, "My Library",
            "library_name must not be the legacy placeholder"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn book_sync_response_without_avatar_omits_avatar_field() {
        let db = setup_test_db().await;
        // init_db seeds installation_profile with no avatar_config (NULL)
        let response = handle_book_sync_request(&db, None).await;
        assert!(
            response.get("avatar_config").is_none(),
            "avatar_config must be absent when installation_profile has no avatar set"
        );
        // library_config is seeded by init_db, so library_name must always be present.
        assert!(
            response.get("library_name").is_some(),
            "library_name must be present (seeded by init_db)"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn book_sync_response_includes_catalog_hash_on_full_sync() {
        let db = setup_test_db().await;
        let response = handle_book_sync_request(&db, None).await;
        let hash = response
            .get("catalog_hash")
            .and_then(|v| v.as_str())
            .expect("catalog_hash must be present on a full response");
        assert_eq!(hash.len(), 64, "expected lowercase hex SHA-256 (64 chars)");
        assert_eq!(
            response.get("status").and_then(|v| v.as_str()),
            Some("updated"),
            "full response must report status=updated",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn book_sync_response_short_circuits_when_client_hash_matches() {
        let db = setup_test_db().await;
        // Capture the current hash exactly as the responder computes it.
        let current_hash = crate::models::Book::compute_catalog_hash(&db).await;

        let response = handle_book_sync_request(&db, Some(&current_hash)).await;

        assert_eq!(
            response.get("status").and_then(|v| v.as_str()),
            Some("unchanged"),
            "matching hash must return status=unchanged",
        );
        assert_eq!(
            response.get("catalog_hash").and_then(|v| v.as_str()),
            Some(current_hash.as_str()),
            "unchanged response must echo the current catalog_hash",
        );
        assert!(
            response.get("books").is_none(),
            "unchanged response must not embed the book list (the whole point)",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn book_sync_response_does_full_sync_when_client_hash_stale() {
        let db = setup_test_db().await;
        let response = handle_book_sync_request(&db, Some("stale-hash-from-yesterday")).await;
        assert_eq!(
            response.get("status").and_then(|v| v.as_str()),
            Some("updated"),
            "non-matching hash must trigger a full sync",
        );
        assert!(
            response.get("books").is_some(),
            "full sync must include the book list",
        );
    }

    async fn insert_book(
        db: &DatabaseConnection,
        title: &str,
        reading_status: &str,
        owned: bool,
        private: bool,
    ) {
        use sea_orm::Set;
        let now = chrono::Utc::now().to_rfc3339();
        crate::models::book::Entity::insert(crate::models::book::ActiveModel {
            id: Set(uuid::Uuid::new_v4().to_string()),
            title: Set(title.to_owned()),
            reading_status: Set(reading_status.to_owned()),
            owned: Set(owned),
            private: Set(private),
            user_rating: Set(Some(9)),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
    }

    /// The relay full-catalog lane must apply the same privacy pipeline as
    /// every other peer-facing lane: private books absent, personal
    /// annotations (reading_status, user_rating, the private flag itself)
    /// stripped from what remains. This lane historically sent raw models.
    #[tokio::test(flavor = "multi_thread")]
    async fn book_sync_filters_private_and_redacts_annotations() {
        let db = setup_test_db().await;
        insert_book(&db, "Public", "reading", true, false).await;
        insert_book(&db, "Hidden", "reading", true, true).await;

        let response = handle_book_sync_request(&db, None).await;
        let books = response["books"].as_array().expect("books array");

        assert_eq!(books.len(), 1, "the private book must be absent");
        let public = &books[0];
        assert_eq!(public["title"].as_str(), Some("Public"));
        // `reading_status` has no skip_serializing_if, so a redacted value
        // serialises as an explicit null; the others disappear entirely.
        for leaked in ["reading_status", "user_rating", "private"] {
            assert!(
                public.get(leaked).is_none_or(|v| v.is_null()),
                "field {leaked} must be redacted from the relay catalog"
            );
        }
    }

    /// Insert a book carrying every kind of personal annotation a peer must
    /// never see, alongside the bibliographic fields it should keep.
    async fn insert_annotated_book(db: &DatabaseConnection, title: &str, private: bool) -> String {
        use sea_orm::Set;
        let now = chrono::Utc::now().to_rfc3339();
        let id = uuid::Uuid::new_v4().to_string();
        crate::models::book::Entity::insert(crate::models::book::ActiveModel {
            id: Set(id.clone()),
            title: Set(title.to_owned()),
            isbn: Set(Some("9782070360024".to_owned())),
            reading_status: Set("read".to_owned()),
            started_reading_at: Set(Some(now.clone())),
            finished_reading_at: Set(Some(now.clone())),
            user_rating: Set(Some(9)),
            price: Set(Some(12.5)),
            cataloguing_notes: Set(Some("signed by the author".to_owned())),
            source_data: Set(Some("{\"origin\":\"test\"}".to_owned())),
            shelf_position: Set(Some(3)),
            owned: Set(true),
            private: Set(private),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        id
    }

    fn request(message_type: &str, payload: serde_json::Value) -> ClearMessage {
        ClearMessage {
            message_type: message_type.to_string(),
            payload,
            timestamp: 0,
            message_id: "test-message".to_string(),
            correlation_id: None,
            reply_to_mailbox: None,
            reply_to_write_token: None,
        }
    }

    const PERSONAL_FIELDS: [&str; 13] = [
        "reading_status",
        "is_borrowed",
        "is_lent",
        "hub_cover_upload_failed_at",
        "user_rating",
        "price",
        "cataloguing_notes",
        "source_data",
        "shelf_position",
        "started_reading_at",
        "finished_reading_at",
        "private",
        "wished_by",
    ];

    fn assert_redacted(books: &[serde_json::Value], lane: &str) {
        assert_eq!(books.len(), 1, "{lane}: the private book must be absent");
        let book = &books[0];
        assert_eq!(book["title"].as_str(), Some("Public annotated"));
        assert_eq!(book["isbn"].as_str(), Some("9782070360024"));
        for leaked in PERSONAL_FIELDS {
            assert!(
                book.get(leaked).is_none_or(|v| v.is_null()),
                "{lane}: field {leaked} must be redacted, got {:?}",
                book.get(leaked)
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_request_filters_private_and_redacts_annotations() {
        let db = setup_test_db().await;
        insert_annotated_book(&db, "Public annotated", false).await;
        insert_annotated_book(&db, "Private annotated", true).await;

        let msg = request("search_request", json!({ "query": "annotated" }));
        let response = handle_search_request(&db, &msg).await;
        let books = response["results"].as_array().expect("results array");

        assert_redacted(books, "search_request");
    }

    /// `populate_authors` overlays `reading_status = "borrowed"` on a book
    /// with a borrowed copy; that overlay must not reach the peer either.
    #[tokio::test(flavor = "multi_thread")]
    async fn search_request_redacts_the_borrowed_overlay() {
        use sea_orm::{ActiveModelTrait, Set};
        let db = setup_test_db().await;
        let book_id = insert_annotated_book(&db, "Public annotated", false).await;
        let lib_id = crate::utils::library_helpers::resolve_library_id(&db)
            .await
            .expect("library");
        let now = chrono::Utc::now().to_rfc3339();
        crate::models::copy::ActiveModel {
            book_id: Set(book_id),
            library_id: Set(lib_id),
            status: Set("borrowed".to_string()),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("insert borrowed copy");

        let msg = request("search_request", json!({ "query": "annotated" }));
        let response = handle_search_request(&db, &msg).await;
        let books = response["results"].as_array().expect("results array");

        assert_redacted(books, "search_request (borrowed)");
        assert_eq!(
            books[0]["available_copies"].as_i64(),
            Some(0),
            "a borrowed copy must not be offered as available"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn library_browse_request_filters_private_and_redacts_annotations() {
        let db = setup_test_db().await;
        insert_annotated_book(&db, "Public annotated", false).await;
        insert_annotated_book(&db, "Private annotated", true).await;

        let msg = request("library_browse_request", json!({ "page": 0, "limit": 20 }));
        let response = handle_library_browse_request(&db, &msg).await;
        let books = response["books"].as_array().expect("books array");

        assert_redacted(books, "library_browse_request");
    }

    async fn insert_book_with_cover(
        db: &DatabaseConnection,
        title: &str,
        private: bool,
        updated_at: &str,
    ) {
        use sea_orm::Set;
        crate::models::book::Entity::insert(crate::models::book::ActiveModel {
            id: Set(uuid::Uuid::new_v4().to_string()),
            title: Set(title.to_owned()),
            reading_status: Set("read".to_owned()),
            owned: Set(true),
            private: Set(private),
            cover_url: Set(Some("https://covers.example/cover.jpg".to_owned())),
            created_at: Set(updated_at.to_owned()),
            updated_at: Set(updated_at.to_owned()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
    }

    /// The requesting peer renames its contact from the manifest's
    /// `library_name`. The legacy `libraries` row keeps its hardcoded seed on
    /// installs that never edited the name, so the manifest must read
    /// `library_config`, like every other outgoing lane.
    #[tokio::test(flavor = "multi_thread")]
    async fn library_manifest_names_the_library_from_library_config() {
        use crate::models::library_config;

        let db = setup_test_db().await;
        // Bootstraps the legacy `libraries` row with its hardcoded seed name.
        crate::utils::library_helpers::resolve_library_id(&db)
            .await
            .expect("legacy library row");
        let mut config = library_config::Entity::find_by_id(1)
            .one(&db)
            .await
            .expect("DB error")
            .expect("library_config seeded by init_db")
            .into_active_model();
        config.name = Set("Alice's Library".to_string());
        config.update(&db).await.expect("set library_config name");

        let response = handle_library_manifest_request(&db, Some("lib-uuid")).await;

        assert_eq!(response["library_name"].as_str(), Some("Alice's Library"));
    }

    /// The manifest lane must apply the same privacy filter as book_sync:
    /// private books absent from both the count and the cover preview.
    /// catalog_hash deliberately keeps the full catalog (superset hash can
    /// only cost a spurious full sync, never leak data).
    #[tokio::test(flavor = "multi_thread")]
    async fn library_manifest_filters_private_from_count_and_preview() {
        let db = setup_test_db().await;
        // The private book is the most recently updated one with a cover:
        // without the filter it would top the preview.
        insert_book_with_cover(&db, "Public", false, "2026-08-18T10:00:00+00:00").await;
        insert_book_with_cover(&db, "Hidden", true, "2026-08-18T12:00:00+00:00").await;

        let response = handle_library_manifest_request(&db, Some("lib-uuid")).await;

        assert_eq!(
            response["total_books"].as_u64(),
            Some(1),
            "total_books must count only public books"
        );
        let preview = response["preview_books"]
            .as_array()
            .expect("preview_books array");
        assert_eq!(
            preview.len(),
            1,
            "the private book must be absent from the preview"
        );
        assert_eq!(
            preview[0]["title"].as_str(),
            Some("Public"),
            "the public book with a cover must appear in the preview"
        );
    }

    /// The browse-profile page shares the manifest's rule: its `total` counts
    /// only the books the page itself may list, never the private ones.
    #[tokio::test(flavor = "multi_thread")]
    async fn library_page_total_ignores_private_books() {
        let db = setup_test_db().await;
        insert_book_with_cover(&db, "Public", false, "2026-08-18T10:00:00+00:00").await;
        insert_book_with_cover(&db, "Hidden", true, "2026-08-18T12:00:00+00:00").await;

        let msg = request("library_page_request", json!({ "limit": 50 }));
        let response = handle_library_page_request(&db, &msg).await;

        assert_eq!(
            response["total"].as_i64(),
            Some(1),
            "total must count only public books"
        );
        let books = response["books"].as_array().expect("books array");
        assert_eq!(books.len(), 1);
        assert_eq!(books[0]["title"].as_str(), Some("Public"));
    }

    /// Wishlist entries keep circulating on this lane, now as the additive
    /// `wanted` flag instead of the raw reading_status; non-wanted books
    /// must not carry the field at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn book_sync_carries_wanted_for_wishlist_entries_only() {
        let db = setup_test_db().await;
        insert_book(&db, "My wish", "wanting", false, false).await;
        insert_book(&db, "My novel", "to_read", true, false).await;

        let response = handle_book_sync_request(&db, None).await;
        let books = response["books"].as_array().expect("books array");
        assert_eq!(books.len(), 2, "wishlist entries must stay in the payload");

        let wish = books
            .iter()
            .find(|b| b["title"].as_str() == Some("My wish"))
            .expect("the wishlist entry");
        assert_eq!(wish["wanted"].as_bool(), Some(true));
        assert!(
            wish.get("reading_status").is_none_or(|v| v.is_null()),
            "the raw status must not survive redaction"
        );
        assert_eq!(wish["owned"].as_bool(), Some(false));

        let novel = books
            .iter()
            .find(|b| b["title"].as_str() == Some("My novel"))
            .expect("the owned book");
        assert!(
            novel.get("wanted").is_none(),
            "non-wanted books must omit the field entirely"
        );
    }
}

/// A lender reclaiming a book must never cost the borrower data.
///
/// The reclaim path runs on an inbound encrypted message, with no user in front
/// of the screen, so it may only remove the borrowed copies. Deleting the book,
/// or flipping `owned`, would destroy state the user entered (reading dates,
/// rating, notes) or lie about a book they own.
#[cfg(test)]
mod reclaim_tests {
    use super::*;
    use crate::crypto::envelope::ClearMessage;
    use crate::models::{book, copy, p2p_outgoing_request, peer};
    use sea_orm::{ActiveModelTrait, EntityTrait, PaginatorTrait, Set};

    async fn setup_test_db() -> DatabaseConnection {
        crate::db::init_db("sqlite::memory:")
            .await
            .expect("init in-memory db")
    }

    async fn insert_lender(db: &DatabaseConnection, name: &str) -> i32 {
        let now = chrono::Utc::now().to_rfc3339();
        peer::ActiveModel {
            name: Set(name.to_string()),
            url: Set(format!("http://{name}.local:8000")),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert peer")
        .id
    }

    /// A book the borrower read but never owned, with the reading data that
    /// makes it worth keeping.
    async fn insert_read_but_not_owned(
        db: &DatabaseConnection,
        title: &str,
        isbn: Option<&str>,
    ) -> String {
        let now = chrono::Utc::now().to_rfc3339();
        book::ActiveModel {
            title: Set(title.to_string()),
            isbn: Set(isbn.map(|s| s.to_string())),
            owned: Set(false),
            reading_status: Set("read".to_string()),
            user_rating: Set(Some(9)),
            finished_reading_at: Set(Some("2026-07-01".to_string())),
            cataloguing_notes: Set(Some("Lu chez Christophe".to_string())),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert book")
        .id
    }

    async fn insert_owned_book(db: &DatabaseConnection, title: &str, isbn: Option<&str>) -> String {
        let now = chrono::Utc::now().to_rfc3339();
        book::ActiveModel {
            title: Set(title.to_string()),
            isbn: Set(isbn.map(|s| s.to_string())),
            owned: Set(true),
            reading_status: Set("read".to_string()),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert book")
        .id
    }

    async fn insert_copy(
        db: &DatabaseConnection,
        book_id: &str,
        status: &str,
        lender_peer_id: Option<i32>,
    ) -> String {
        let lib_id = crate::utils::library_helpers::resolve_library_id(db)
            .await
            .expect("library");
        let now = chrono::Utc::now().to_rfc3339();
        copy::ActiveModel {
            book_id: Set(book_id.to_string()),
            library_id: Set(lib_id),
            status: Set(status.to_string()),
            is_temporary: Set(status == "borrowed"),
            lender_peer_id: Set(lender_peer_id),
            borrow_source: Set(lender_peer_id.map(|_| "peer".to_string())),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert copy")
        .id
    }

    /// A peer-sourced copy that is no longer a live loan: available and permanent.
    async fn insert_settled_peer_copy(
        db: &DatabaseConnection,
        book_id: &str,
        lender_peer_id: i32,
    ) -> String {
        let lib_id = crate::utils::library_helpers::resolve_library_id(db)
            .await
            .expect("library");
        let now = chrono::Utc::now().to_rfc3339();
        copy::ActiveModel {
            book_id: Set(book_id.to_string()),
            library_id: Set(lib_id),
            status: Set("available".to_string()),
            is_temporary: Set(false),
            lender_peer_id: Set(Some(lender_peer_id)),
            borrow_source: Set(Some("peer".to_string())),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert settled copy")
        .id
    }

    async fn insert_outgoing_request(
        db: &DatabaseConnection,
        id: &str,
        to_peer_id: i32,
        isbn: &str,
        book_id: Option<&str>,
    ) {
        let now = chrono::Utc::now().to_rfc3339();
        p2p_outgoing_request::ActiveModel {
            id: Set(id.to_string()),
            to_peer_id: Set(to_peer_id),
            book_isbn: Set(isbn.to_string()),
            book_title: Set("Le Livre".to_string()),
            status: Set("accepted".to_string()),
            lender_request_id: Set(None),
            book_id: Set(book_id.map(|s| s.to_string())),
            created_at: Set(now.clone()),
            updated_at: Set(now),
        }
        .insert(db)
        .await
        .expect("insert outgoing request");
    }

    fn status_update(loan_id: &str, status: &str) -> ClearMessage {
        ClearMessage {
            message_type: "status_update".to_string(),
            payload: serde_json::json!({ "loan_id": loan_id, "status": status }),
            timestamp: 0,
            message_id: "test-message".to_string(),
            correlation_id: None,
            reply_to_mailbox: None,
            reply_to_write_token: None,
        }
    }

    async fn count_copies(db: &DatabaseConnection, book_id: &str) -> u64 {
        copy::Entity::find()
            .filter(copy::Column::BookId.eq(book_id))
            .count(db)
            .await
            .expect("count copies")
    }

    async fn get_book(db: &DatabaseConnection, book_id: &str) -> Option<book::Model> {
        book::Entity::find_by_id(book_id)
            .one(db)
            .await
            .expect("find")
    }

    /// The user's own scenario: borrow a book, mark it read, give it back.
    /// The book survives with its reading data; only the copy goes.
    #[tokio::test(flavor = "multi_thread")]
    async fn reclaim_keeps_the_book_and_its_reading_data() {
        let db = setup_test_db().await;
        let lender = insert_lender(&db, "christophe").await;
        let book_id = insert_read_but_not_owned(&db, "Le Livre", Some("978-1")).await;
        insert_copy(&db, &book_id, "borrowed", Some(lender)).await;

        let released = release_reclaimed_book(&db, lender, Some(&book_id), "978-1").await;

        assert_eq!(released.map(|b| b.id), Some(book_id.clone()));
        let bk = get_book(&db, &book_id).await.expect("book must survive");
        assert!(!bk.owned, "a reclaimed loan stays not-owned");
        assert_eq!(bk.reading_status, "read", "reading status preserved");
        assert_eq!(bk.user_rating, Some(9), "rating preserved");
        assert_eq!(
            bk.finished_reading_at.as_deref(),
            Some("2026-07-01"),
            "reading dates preserved"
        );
        assert_eq!(count_copies(&db, &book_id).await, 0, "borrowed copy purged");
    }

    /// `create_borrowed_copy` attaches a borrowed copy to an existing book row
    /// matched by ISBN, so a reclaim can land on a book the user owns. It must
    /// keep `owned` and keep the user's own copy.
    #[tokio::test(flavor = "multi_thread")]
    async fn reclaim_never_unowns_a_book_the_user_owns() {
        let db = setup_test_db().await;
        let lender = insert_lender(&db, "christophe").await;
        let book_id = insert_owned_book(&db, "Dune", Some("978-dune")).await;
        let own_copy = insert_copy(&db, &book_id, "available", None).await;
        insert_copy(&db, &book_id, "borrowed", Some(lender)).await;

        release_reclaimed_book(&db, lender, Some(&book_id), "978-dune").await;

        let bk = get_book(&db, &book_id).await.expect("book must survive");
        assert!(
            bk.owned,
            "owning a second exemplar must not un-own the book"
        );
        assert_eq!(count_copies(&db, &book_id).await, 1, "own copy survives");
        assert!(
            copy::Entity::find_by_id(own_copy)
                .one(&db)
                .await
                .expect("find")
                .is_some(),
            "the surviving copy is the user's own, not the borrowed one"
        );
    }

    /// Legacy rows carry no `book_id`. Resolution goes through a copy actually
    /// borrowed from this lender, never a bare ISBN lookup: an ISBN-less book is
    /// stored as `""` and would otherwise match an arbitrary row.
    #[tokio::test(flavor = "multi_thread")]
    async fn legacy_reclaim_without_isbn_resolves_through_the_lender_copy() {
        let db = setup_test_db().await;
        let lender = insert_lender(&db, "christophe").await;
        // Both books have no ISBN. Only one was borrowed from the lender.
        let borrowed_id = insert_read_but_not_owned(&db, "Sans ISBN", None).await;
        let mine_id = insert_owned_book(&db, "Le Mien", None).await;
        insert_copy(&db, &borrowed_id, "borrowed", Some(lender)).await;
        insert_copy(&db, &mine_id, "available", None).await;

        let released = release_reclaimed_book(&db, lender, None, "").await;

        assert_eq!(
            released.map(|b| b.id),
            Some(borrowed_id.clone()),
            "must resolve the book borrowed from this lender"
        );
        assert_eq!(count_copies(&db, &borrowed_id).await, 0);
        let mine = get_book(&db, &mine_id).await.expect("my book survives");
        assert!(mine.owned, "an unrelated ISBN-less book is untouched");
        assert_eq!(count_copies(&db, &mine_id).await, 1, "my copy is untouched");
    }

    /// When the lender has several ISBN-less books out and nothing separates
    /// them, refuse to guess. A stale copy is recoverable; touching the wrong
    /// book is not.
    #[tokio::test(flavor = "multi_thread")]
    async fn legacy_reclaim_refuses_to_guess_between_two_lender_books() {
        let db = setup_test_db().await;
        let lender = insert_lender(&db, "christophe").await;
        let first = insert_read_but_not_owned(&db, "Premier", None).await;
        let second = insert_read_but_not_owned(&db, "Second", None).await;
        insert_copy(&db, &first, "borrowed", Some(lender)).await;
        insert_copy(&db, &second, "borrowed", Some(lender)).await;

        let released = release_reclaimed_book(&db, lender, None, "").await;

        assert!(
            released.is_none(),
            "ambiguous reclaim must resolve to nothing"
        );
        assert_eq!(count_copies(&db, &first).await, 1, "no copy purged");
        assert_eq!(count_copies(&db, &second).await, 1, "no copy purged");
    }

    /// Insert a copy with explicit loan provenance.
    async fn insert_provenanced_copy(
        db: &DatabaseConnection,
        book_id: &str,
        is_temporary: bool,
        borrow_source: Option<&str>,
        lender_peer_id: Option<i32>,
    ) -> String {
        let lib_id = crate::utils::library_helpers::resolve_library_id(db)
            .await
            .expect("library");
        let now = chrono::Utc::now().to_rfc3339();
        copy::ActiveModel {
            book_id: Set(book_id.to_string()),
            library_id: Set(lib_id),
            status: Set("borrowed".to_string()),
            is_temporary: Set(is_temporary),
            lender_peer_id: Set(lender_peer_id),
            borrow_source: Set(borrow_source.map(|s| s.to_string())),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert copy")
        .id
    }

    /// `create_borrowed_copy` reuses a book row matched by ISBN, so the row a lender
    /// reclaims can also carry a copy borrowed from a contact. Purging every
    /// "borrowed" copy of the row would delete a loan the lender has nothing to do
    /// with.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reclaim_spares_a_copy_borrowed_from_a_contact() {
        let db = setup_test_db().await;
        let lender = insert_lender(&db, "christophe").await;
        let book_id = insert_read_but_not_owned(&db, "Le Livre", Some("978-1")).await;
        let from_peer =
            insert_provenanced_copy(&db, &book_id, true, Some("peer"), Some(lender)).await;
        let from_contact =
            insert_provenanced_copy(&db, &book_id, false, Some("contact"), None).await;

        release_reclaimed_book(&db, lender, Some(&book_id), "978-1").await;

        assert!(
            copy::Entity::find_by_id(from_peer)
                .one(&db)
                .await
                .expect("find")
                .is_none(),
            "the lender's own copy is purged"
        );
        assert!(
            copy::Entity::find_by_id(from_contact)
                .one(&db)
                .await
                .expect("find")
                .is_some(),
            "a copy borrowed from a contact must survive a peer reclaim"
        );
    }

    /// Same row, two peers. The reclaim must only take the sender's copy.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reclaim_spares_a_copy_borrowed_from_another_peer() {
        let db = setup_test_db().await;
        let alice = insert_lender(&db, "alice").await;
        let bob = insert_lender(&db, "bob").await;
        let book_id = insert_read_but_not_owned(&db, "Le Livre", Some("978-1")).await;
        let from_alice =
            insert_provenanced_copy(&db, &book_id, true, Some("peer"), Some(alice)).await;
        let from_bob = insert_provenanced_copy(&db, &book_id, true, Some("peer"), Some(bob)).await;

        release_reclaimed_book(&db, alice, Some(&book_id), "978-1").await;

        assert!(
            copy::Entity::find_by_id(from_alice)
                .one(&db)
                .await
                .expect("find")
                .is_none(),
            "Alice reclaims her own copy"
        );
        assert!(
            copy::Entity::find_by_id(from_bob)
                .one(&db)
                .await
                .expect("find")
                .is_some(),
            "Bob's loan is still active and must not be purged"
        );
    }

    /// Copies written before `lender_peer_id` was populated carry NULL. The
    /// idempotency guard forbids a second temporary peer copy on the same row, so a
    /// NULL can only be the loan being reclaimed: purge it rather than strand it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reclaim_still_purges_a_legacy_copy_without_a_lender_id() {
        let db = setup_test_db().await;
        let lender = insert_lender(&db, "christophe").await;
        let book_id = insert_read_but_not_owned(&db, "Le Livre", Some("978-1")).await;
        insert_provenanced_copy(&db, &book_id, true, Some("peer"), None).await;

        release_reclaimed_book(&db, lender, Some(&book_id), "978-1").await;

        assert_eq!(count_copies(&db, &book_id).await, 0, "legacy copy purged");
    }

    /// Only a *temporary, borrowed* peer copy is reclaimable. A row that is still tagged
    /// as coming from this peer but is neither borrowed nor temporary is not a live loan,
    /// and the purge must leave it alone. Pins the `status` and `is_temporary` clauses,
    /// which `borrow_source` would otherwise mask in the other reclaim tests.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reclaim_spares_a_settled_copy_from_the_same_peer() {
        let db = setup_test_db().await;
        let lender = insert_lender(&db, "christophe").await;
        let book_id = insert_read_but_not_owned(&db, "Le Livre", Some("978-1")).await;

        let live_loan =
            insert_provenanced_copy(&db, &book_id, true, Some("peer"), Some(lender)).await;
        let settled = insert_settled_peer_copy(&db, &book_id, lender).await;

        release_reclaimed_book(&db, lender, Some(&book_id), "978-1").await;

        assert!(
            copy::Entity::find_by_id(live_loan)
                .one(&db)
                .await
                .expect("find")
                .is_none(),
            "the live loan is reclaimed"
        );
        assert!(
            copy::Entity::find_by_id(settled)
                .one(&db)
                .await
                .expect("find")
                .is_some(),
            "a copy that is neither borrowed nor temporary is not a loan to reclaim"
        );
    }

    /// Two peers can lend the same book row once `create_borrowed_copy` keys its
    /// idempotency guard on the lender. The purge's NULL branch then stops being
    /// unambiguous: an unidentified copy on a row that also carries a resolved peer
    /// copy may belong to a different lender, so a reclaim must not take it.
    ///
    /// Leaving a stale copy is recoverable; deleting someone else's live loan is not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reclaim_spares_an_unidentified_copy_when_another_peer_copy_exists() {
        let db = setup_test_db().await;
        let alice = insert_lender(&db, "alice").await;
        let book_id = insert_read_but_not_owned(&db, "Le Livre", Some("978-1")).await;
        let from_alice =
            insert_provenanced_copy(&db, &book_id, true, Some("peer"), Some(alice)).await;
        let unidentified = insert_provenanced_copy(&db, &book_id, true, Some("peer"), None).await;

        release_reclaimed_book(&db, alice, Some(&book_id), "978-1").await;

        assert!(
            copy::Entity::find_by_id(from_alice)
                .one(&db)
                .await
                .expect("find")
                .is_none(),
            "Alice reclaims the copy that names her"
        );
        assert!(
            copy::Entity::find_by_id(unidentified)
                .one(&db)
                .await
                .expect("find")
                .is_some(),
            "an unidentified copy may be another lender's loan and must survive"
        );
    }

    /// A paired peer must not be able to drive a loan granted by a different peer.
    /// `loan_id` comes straight from the sender's payload, so without the ownership
    /// check any peer could name someone else's loan and have its copies purged.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_cannot_reclaim_a_loan_granted_by_another_peer() {
        let db = setup_test_db().await;
        let lender = insert_lender(&db, "christophe").await;
        let intruder = insert_lender(&db, "mallory").await;
        let book_id = insert_read_but_not_owned(&db, "Le Livre", Some("978-1")).await;
        insert_copy(&db, &book_id, "borrowed", Some(lender)).await;
        insert_outgoing_request(&db, "loan-1", lender, "978-1", Some(&book_id)).await;

        let intruder_peer = peer::Entity::find_by_id(intruder)
            .one(&db)
            .await
            .expect("find")
            .expect("intruder");
        let response =
            handle_status_update(&db, &status_update("loan-1", "returned"), &intruder_peer).await;

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            count_copies(&db, &book_id).await,
            1,
            "the intruder must not purge a copy borrowed from another peer"
        );
        let req = p2p_outgoing_request::Entity::find_by_id("loan-1")
            .one(&db)
            .await
            .expect("find")
            .expect("request");
        assert_eq!(req.status, "accepted", "the loan status must be untouched");
    }

    /// The legitimate lender still drives their own loan.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_lender_of_a_loan_can_reclaim_it() {
        let db = setup_test_db().await;
        let lender = insert_lender(&db, "christophe").await;
        let book_id = insert_read_but_not_owned(&db, "Le Livre", Some("978-1")).await;
        insert_copy(&db, &book_id, "borrowed", Some(lender)).await;
        insert_outgoing_request(&db, "loan-1", lender, "978-1", Some(&book_id)).await;

        let lender_peer = peer::Entity::find_by_id(lender)
            .one(&db)
            .await
            .expect("find")
            .expect("lender");
        let response =
            handle_status_update(&db, &status_update("loan-1", "returned"), &lender_peer).await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(count_copies(&db, &book_id).await, 0, "borrowed copy purged");
        assert!(
            get_book(&db, &book_id).await.is_some(),
            "the book still survives the reclaim"
        );
    }

    /// The mirror of the borrower-side check, on the branch that closes a loan the
    /// user granted. A third peer must not be able to mark someone else's loan
    /// returned and flip the copy back to available while the borrower still holds
    /// the book.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_cannot_close_a_loan_made_by_another_peer() {
        let db = setup_test_db().await;
        let borrower = insert_lender(&db, "christophe").await;
        let intruder = insert_lender(&db, "mallory").await;
        let now = chrono::Utc::now().to_rfc3339();
        crate::models::p2p_request::ActiveModel {
            id: Set("req-1".to_string()),
            from_peer_id: Set(borrower),
            book_isbn: Set("978-1".to_string()),
            book_title: Set("Le Livre".to_string()),
            status: Set("accepted".to_string()),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            requester_request_id: Set(None),
            book_id: Set(None),
        }
        .insert(&db)
        .await
        .expect("insert incoming request");

        let intruder_peer = peer::Entity::find_by_id(intruder)
            .one(&db)
            .await
            .expect("find")
            .expect("intruder");
        let response =
            handle_status_update(&db, &status_update("req-1", "returned"), &intruder_peer).await;

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let req = crate::models::p2p_request::Entity::find_by_id("req-1")
            .one(&db)
            .await
            .expect("find")
            .expect("request");
        assert_eq!(req.status, "accepted", "the loan must stay open");
    }

    /// A shared ISBN must not let a reclaim touch a different book row.
    ///
    /// The owned duplicate is inserted first on purpose: a bare
    /// `find().filter(Isbn.eq(..)).one()` returns that row, so this test fails
    /// if the ISBN lookup ever comes back.
    #[tokio::test(flavor = "multi_thread")]
    async fn reclaim_by_book_id_ignores_a_book_sharing_the_isbn() {
        let db = setup_test_db().await;
        let lender = insert_lender(&db, "christophe").await;
        let duplicate_id = insert_owned_book(&db, "Doublon", Some("978-same")).await;
        let borrowed_id = insert_read_but_not_owned(&db, "Emprunté", Some("978-same")).await;
        insert_copy(&db, &borrowed_id, "borrowed", Some(lender)).await;
        insert_copy(&db, &duplicate_id, "available", None).await;

        release_reclaimed_book(&db, lender, Some(&borrowed_id), "978-same").await;

        let dup = get_book(&db, &duplicate_id)
            .await
            .expect("duplicate survives");
        assert!(dup.owned, "the row sharing the ISBN keeps owned=true");
        assert_eq!(count_copies(&db, &duplicate_id).await, 1);
        assert_eq!(count_copies(&db, &borrowed_id).await, 0);
    }

    /// The outgoing request `handle_loan_offer` writes: a locally minted primary key,
    /// with the lender's own request id in `lender_request_id`. That lender id is the
    /// only reference the lender can put on the wire, since the borrower never sent
    /// them a request id to echo back.
    async fn insert_offer_born_request(
        db: &DatabaseConnection,
        local_id: &str,
        to_peer_id: i32,
        lender_request_id: &str,
        book_id: &str,
    ) {
        let now = chrono::Utc::now().to_rfc3339();
        p2p_outgoing_request::ActiveModel {
            id: Set(local_id.to_string()),
            to_peer_id: Set(to_peer_id),
            book_isbn: Set("978-1".to_string()),
            book_title: Set("Le Livre".to_string()),
            status: Set("accepted".to_string()),
            lender_request_id: Set(Some(lender_request_id.to_string())),
            book_id: Set(Some(book_id.to_string())),
            created_at: Set(now.clone()),
            updated_at: Set(now),
        }
        .insert(db)
        .await
        .expect("insert offer-born outgoing request");
    }

    /// The lender of an OFFER-born loan reclaims it by naming its own request id,
    /// the only one it knows. The borrower's row carries that id in
    /// `lender_request_id`, not as its primary key, so the reclaim must fall back
    /// to that column when `find_by_id` misses.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_lender_of_an_offer_born_loan_can_reclaim_it() {
        let db = setup_test_db().await;
        let lender = insert_lender(&db, "christophe").await;
        let book_id = insert_read_but_not_owned(&db, "Le Livre", Some("978-1")).await;
        insert_copy(&db, &book_id, "borrowed", Some(lender)).await;
        insert_offer_born_request(&db, "local-uuid-1", lender, "lender-req-1", &book_id).await;

        let lender_peer = peer::Entity::find_by_id(lender)
            .one(&db)
            .await
            .expect("find")
            .expect("lender");
        let response = handle_status_update(
            &db,
            &status_update("lender-req-1", "returned"),
            &lender_peer,
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            count_copies(&db, &book_id).await,
            0,
            "the borrowed copy is purged when the lender reclaims an offered loan"
        );
        let req = p2p_outgoing_request::Entity::find_by_id("local-uuid-1")
            .one(&db)
            .await
            .expect("find")
            .expect("request");
        assert_eq!(req.status, "returned");
    }

    /// A third peer replaying the lender's request id must not resolve the loan:
    /// the fallback lookup carries the sender's identity inside the query.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_cannot_reclaim_an_offer_born_loan_of_another_peer() {
        let db = setup_test_db().await;
        let lender = insert_lender(&db, "christophe").await;
        let intruder = insert_lender(&db, "mallory").await;
        let book_id = insert_read_but_not_owned(&db, "Le Livre", Some("978-1")).await;
        insert_copy(&db, &book_id, "borrowed", Some(lender)).await;
        insert_offer_born_request(&db, "local-uuid-1", lender, "lender-req-1", &book_id).await;

        let intruder_peer = peer::Entity::find_by_id(intruder)
            .one(&db)
            .await
            .expect("find")
            .expect("intruder");
        let response = handle_status_update(
            &db,
            &status_update("lender-req-1", "returned"),
            &intruder_peer,
        )
        .await;

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            count_copies(&db, &book_id).await,
            1,
            "another peer's lender_request_id must not purge the copy"
        );
        let req = p2p_outgoing_request::Entity::find_by_id("local-uuid-1")
            .one(&db)
            .await
            .expect("find")
            .expect("request");
        assert_eq!(req.status, "accepted", "the loan status must be untouched");
    }
}

/// An offered loan is announced as an offer, never as the acceptance of a request
/// the receiver never made (`handle_loan_confirmation` keeps `borrow_accepted`).
#[cfg(test)]
mod loan_offer_notification_tests {
    use super::*;
    use crate::crypto::envelope::ClearMessage;
    use crate::models::{notification, p2p_outgoing_request, peer};
    use sea_orm::{ActiveModelTrait, EntityTrait, Set};

    async fn setup_test_db() -> DatabaseConnection {
        crate::db::init_db("sqlite::memory:")
            .await
            .expect("init in-memory db")
    }

    async fn insert_sender(db: &DatabaseConnection, name: &str) -> peer::Model {
        let now = chrono::Utc::now().to_rfc3339();
        peer::ActiveModel {
            name: Set(name.to_string()),
            url: Set(format!("http://{name}.local:8000")),
            created_at: Set(now.clone()),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert peer")
    }

    fn clear_message(message_type: &str, payload: serde_json::Value) -> ClearMessage {
        ClearMessage {
            message_type: message_type.to_string(),
            payload,
            timestamp: 0,
            message_id: "test-message".to_string(),
            correlation_id: None,
            reply_to_mailbox: None,
            reply_to_write_token: None,
        }
    }

    async fn notification_event_types(db: &DatabaseConnection) -> Vec<String> {
        notification::Entity::find()
            .all(db)
            .await
            .expect("query notifications")
            .into_iter()
            .map(|n| n.event_type)
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_e2ee_loan_offer_is_notified_as_loan_offered() {
        let db = setup_test_db().await;
        let sender = insert_sender(&db, "christophe").await;

        let msg = clear_message(
            "loan_offer",
            serde_json::json!({
                "title": "Le Livre",
                "isbn": "978-1",
                "lender_name": "christophe",
                "due_date": "2026-09-01",
                "request_id": "lender-req-1",
            }),
        );
        let response = handle_loan_offer(&db, &msg, &sender).await;
        assert_eq!(response.status(), StatusCode::OK);

        assert_eq!(
            notification_event_types(&db).await,
            vec!["loan_offered".to_string()],
            "an unsolicited offer must not read as an acceptance"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_e2ee_loan_confirmation_is_still_notified_as_borrow_accepted() {
        let db = setup_test_db().await;
        let sender = insert_sender(&db, "christophe").await;

        // The borrower asked for this loan: a pending outgoing request exists.
        let now = chrono::Utc::now().to_rfc3339();
        p2p_outgoing_request::ActiveModel {
            id: Set("borrower-req-1".to_string()),
            to_peer_id: Set(sender.id),
            book_isbn: Set("978-1".to_string()),
            book_title: Set("Le Livre".to_string()),
            status: Set("pending".to_string()),
            lender_request_id: Set(None),
            book_id: Set(None),
            created_at: Set(now.clone()),
            updated_at: Set(now),
        }
        .insert(&db)
        .await
        .expect("insert pending request");

        let msg = clear_message(
            "loan_confirmation",
            serde_json::json!({
                "title": "Le Livre",
                "isbn": "978-1",
                "lender_name": "christophe",
                "due_date": "2026-09-01",
                "request_id": "lender-req-1",
                "requester_request_id": "borrower-req-1",
            }),
        );
        let response = handle_loan_confirmation(&db, &msg, &sender).await;
        assert_eq!(response.status(), StatusCode::OK);

        assert_eq!(
            notification_event_types(&db).await,
            vec!["borrow_accepted".to_string()],
            "a confirmation answers a request the borrower made"
        );
    }
}

/// What the endpoint tells a device that asks for the lanes of an account (ADR-075, D3).
#[cfg(test)]
mod account_lan_response_tests {
    use super::account_lan_response;
    use crate::api::frb::AccountLan;
    use crate::crypto::envelope::EncryptedEnvelope;
    use crate::crypto::errors::CryptoError;
    use axum::http::{StatusCode, header};

    fn sealed() -> Box<EncryptedEnvelope> {
        Box::new(EncryptedEnvelope {
            version: 1,
            ephemeral_public_key: [0; 32],
            nonce: [0; 12],
            sender_hint: [0; 8],
            ciphertext: vec![1, 2, 3],
        })
    }

    #[test]
    fn an_answer_is_sent_sealed_like_every_other_e2ee_response() {
        let response = account_lan_response(AccountLan::Answer(sealed()), false);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers().get("x-e2ee").unwrap(), "true");
    }

    #[test]
    fn a_device_in_the_middle_of_an_exchange_is_busy_and_says_when_to_come_back() {
        let response = account_lan_response(AccountLan::Busy, false);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.headers().contains_key(header::RETRY_AFTER));
    }

    #[test]
    fn an_unknown_sender_gets_what_it_got_before_this_road_existed() {
        let unknown = || AccountLan::Refused(CryptoError::UnknownSender);
        // A library with paired peers: its envelope matched none of them.
        assert_eq!(
            account_lan_response(unknown(), false).status(),
            StatusCode::FORBIDDEN
        );
        // A library with no paired peer at all.
        assert_eq!(
            account_lan_response(unknown(), true).status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn a_replayed_or_expired_envelope_keeps_its_status() {
        let status = |e| account_lan_response(AccountLan::Refused(e), false).status();
        assert_eq!(status(CryptoError::ReplayDetected), StatusCode::CONFLICT);
        assert_eq!(status(CryptoError::MessageExpired), StatusCode::GONE);
        assert_eq!(
            status(CryptoError::InvalidSignature),
            StatusCode::BAD_REQUEST
        );
    }
}
