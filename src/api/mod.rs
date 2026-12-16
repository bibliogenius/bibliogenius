pub mod admin;
pub mod auth;
pub mod author;
pub mod backup;
pub mod batch;
pub mod books;
mod catalogue_gate;
pub mod chat;
pub mod collections;
pub mod contact;
pub mod copy;
pub mod data;
pub mod discovery;
pub mod e2ee;
pub mod export;
pub mod favorites;
pub mod frb; // FFI API for flutter_rust_bridge
pub mod gamification;
pub mod health;
pub mod integrations;
pub mod invite_page;
pub mod library;
pub mod loan;
pub mod lookup;
pub mod metadata_fill;
pub mod peer;
pub mod profile;
pub mod public_stats;
pub mod recommendations;
pub mod relay;
pub mod sales; // Sales endpoints for bookseller profile
pub mod scan;
pub mod search;
pub mod setup;
pub mod tag;
pub mod user;
pub mod view_counter;

// The `mcp` module is always compiled: the loopback `/api/mcp/rpc` endpoint must
// be served by every build (notably the FFI framework, which is built without the
// `mcp` feature) so the standalone `--mcp` helper can proxy to the running app.
// Only the stdio server entry point inside the module is gated by `feature = "mcp"`.
pub mod mcp;

use axum::{
    Router,
    routing::{get, post, put},
};
use sea_orm::DatabaseConnection;

use crate::infrastructure::AppState;

/// Create API router with a pre-built AppState (returns Router with state applied).
/// Layers the view counter middleware to track peer library consultations.
pub fn api_router_with_state(state: AppState) -> Router {
    let tracker = view_counter::ViewCooldownTracker::new();
    let db_for_views = state.db().clone();

    build_routes(&state)
        .with_state(state)
        // Layer order matters: outermost layer runs first.
        // 1. Extension layers add data to request extensions
        // 2. Middleware reads from extensions and counts views
        .layer(axum::middleware::from_fn(
            view_counter::view_counter_middleware,
        ))
        .layer(axum::Extension(tracker))
        .layer(axum::Extension(db_for_views))
}

/// Create API router from DatabaseConnection (convenience wrapper)
pub fn api_router(db: DatabaseConnection) -> Router {
    let state = AppState::new(db);
    api_router_with_state(state)
}

/// Build the route definitions (internal).
///
/// The server listens on 0.0.0.0 because LAN peers must reach the catalogue and
/// the P2P receivers, but that same listener must not serve the owner's private
/// data or accept writes from a stranger on the network. The router is therefore
/// split by route AND method (e.g. `GET /books` is peer-facing, `POST /books` is
/// not) into three parts merged on the one listener:
///
///   - [`public_routes`]: an explicit allow-list of peer-facing endpoints, kept
///     reachable from any host.
///   - [`catalogue_routes`]: the plaintext catalogue, closed to the network
///     unless the owner opted in ([`catalogue_gate`]).
///   - [`owner_routes`]: everything else, gated by [`auth::owner_only_layer`]
///     (loopback source, no browser `Origin`).
///
/// Merging is by path+method: the split paths below appear in several parts with
/// disjoint methods, and each guard `route_layer` applies only to its own part.
fn build_routes(state: &AppState) -> Router<AppState> {
    public_routes()
        .merge(
            catalogue_routes().route_layer(axum::middleware::from_fn_with_state(
                state.clone(),
                catalogue_gate::catalogue_gate_layer,
            )),
        )
        .merge(owner_routes().route_layer(axum::middleware::from_fn(
            crate::infrastructure::auth::owner_only_layer,
        )))
}

/// The plaintext catalogue, for a library browsed before pairing. Private books
/// are left out and personal fields redacted for anyone but the owner.
fn catalogue_routes() -> Router<AppState> {
    Router::new()
        .route("/books", get(books::list_books))
        .route("/books/:id", get(books::get_book))
        .route("/peers/search", post(peer::search_local))
}

/// Peer-facing endpoints: reachable from any host on the LAN or via the relay.
///
/// This is an allow-list, not a prefix rule: most `/peers/*` routes are local
/// orchestrators that *call* peers and live in [`owner_routes`]. Only the routes
/// a remote device actually constructs and calls belong here. The catalogue reads
/// live in [`catalogue_routes`].
fn public_routes() -> Router<AppState> {
    Router::new()
        // Liveness (no data)
        .route("/health", get(health::health_check))
        // Photographed covers of paired libraries. Stays open: the book id is
        // random and only known to someone who received the catalogue.
        .route("/books/:id/cover", get(books::get_book_cover))
        // Handshake / identity exchange
        .route("/config", get(setup::get_config))
        // Public leaderboard stats
        .route(
            "/gamification/public-stats",
            get(gamification::get_public_stats),
        )
        .route(
            "/public-stats-bundle",
            get(public_stats::get_public_stats_bundle),
        )
        // Peer receivers a remote device posts to
        .route("/peers/incoming", post(peer::receive_connection_request))
        .route(
            "/peers/notify-disconnect",
            post(peer::receive_disconnect_notification),
        )
        .route("/peers/verify-disconnect", post(peer::verify_disconnect))
        .route("/peers/request", post(peer::receive_request))
        .route("/peers/loans/offer", post(peer::receive_loan_offer))
        .route(
            "/peers/loans/confirm",
            post(peer::receive_loan_confirmation),
        )
        // Loan-status notifications from the other party (ownership-checked in the
        // handler per ADR-050); the borrower/lender must be able to reach them.
        .route(
            "/peers/requests/status/:id",
            put(peer::update_outgoing_status),
        )
        .route(
            "/peers/requests/cancel/:id",
            axum::routing::delete(peer::cancel_request),
        )
        .route("/peers/requests/:id", put(peer::update_request_status))
        // E2EE encrypted peer transport (single sealed entry point)
        .route("/e2ee/message", post(e2ee::receive_encrypted_message))
        // Relay mailbox (any instance can serve as a relay for peers)
        .route("/relay/mailbox", post(relay::create_mailbox))
        .route(
            "/relay/mailbox/:uuid/messages",
            post(relay::deposit_message).get(relay::collect_messages),
        )
        .route(
            "/relay/mailbox/:uuid/messages/:id",
            axum::routing::delete(relay::ack_message),
        )
}

/// Owner-only endpoints: private data and writes, plus the local orchestrators
/// that drive peer traffic. Served exclusively to the local native client behind
/// [`auth::owner_only_layer`] (loopback + no browser `Origin`).
fn owner_routes() -> Router<AppState> {
    Router::new()
        // Admin
        .route("/admin/shutdown", post(admin::shutdown))
        // Auth
        .route("/auth/login", post(auth::login))
        .route("/auth/login-mfa", post(auth::login_mfa))
        .route("/auth/register", post(auth::create_admin))
        .route("/auth/me", get(auth::get_me))
        .route("/auth/2fa/setup", post(auth::setup_2fa))
        .route("/auth/2fa/verify", post(auth::verify_2fa))
        // Pairing (legacy)
        .route("/auth/pairing/code", post(auth::pairing_generate_code))
        .route("/auth/pairing/verify", post(auth::pairing_verify_code))
        // Library config
        .route("/library/config", get(library::get_config))
        .route("/library/config", post(library::update_config))
        // Books (writes; the read side lives in `catalogue_routes`)
        .route("/books/search", get(search::search_books))
        .route("/books/tags", get(books::list_tags))
        .route("/chat", post(chat::chat_handler))
        .route("/books", post(books::create_book))
        .route(
            "/books/:id",
            put(books::update_book).delete(books::delete_book),
        )
        .route("/books/reorder", axum::routing::patch(books::reorder_books))
        // Reading recommendations (ADR-059): owner-facing, computed locally
        .route(
            "/books/:id/recommendations",
            get(recommendations::book_recommendations),
        )
        .route(
            "/recommendations",
            get(recommendations::personal_recommendations),
        )
        // External discovery lookup inputs (ADR-060): what the client asks
        // the hub resolver, plus the identity filter index.
        .route(
            "/recommendations/discovery-inputs",
            get(recommendations::discovery_lookup_inputs),
        )
        // Favorites (ADR-064): owner-facing, mirrors the FFI surface
        .route("/favorites", get(favorites::list_favorites))
        .route(
            "/favorites/adoption-candidate",
            get(favorites::adoption_candidate),
        )
        .route("/favorites/seed", post(favorites::seed_favorites))
        .route("/favorites/adopt/:collection_id", post(favorites::adopt))
        .route(
            "/favorites/:book_id/toggle",
            post(favorites::toggle_favorite),
        )
        .route(
            "/books/:id/collections",
            get(collections::get_book_collections).put(collections::update_book_collections),
        )
        // Collections
        .route(
            "/collections",
            get(collections::list_collections).post(collections::create_collection),
        )
        .route(
            "/collections/:id",
            get(collections::get_collection)
                .patch(collections::rename_collection)
                .delete(collections::delete_collection),
        )
        .route(
            "/collections/:id/deletion-preview",
            get(collections::deletion_preview),
        )
        .route(
            "/collections/:id/series",
            axum::routing::put(collections::mark_collection_as_series),
        )
        .route(
            "/collections/:id/books",
            get(collections::get_collection_books).post(collections::import_collection),
        )
        .route(
            "/collections/:collection_id/books/:book_id",
            axum::routing::delete(collections::remove_book_from_collection)
                .post(collections::add_book_to_collection),
        )
        .route(
            "/collections/:collection_id/books/:book_id/volume",
            axum::routing::put(collections::set_book_volume_number),
        )
        // Authors
        .route("/authors", get(author::list_authors))
        .route("/authors", post(author::create_author))
        .route("/authors/:id", get(author::get_author))
        .route("/authors/:id", axum::routing::delete(author::delete_author))
        // Tags
        .route("/tags", get(tag::list_tags))
        .route("/tags", post(tag::create_tag))
        .route("/tags/tree", get(tag::list_tags_tree))
        .route("/tags/unshelved-count", get(tag::unshelved_count))
        .route("/tags/:id", get(tag::get_tag))
        .route("/tags/:id", axum::routing::delete(tag::delete_tag))
        // Peer management and orchestration (local UI; several call peers outbound)
        .route("/peers", get(peer::list_peers))
        .route("/peers/:id", axum::routing::delete(peer::delete_peer)) // Delete peer
        .route("/peers/:id/status", put(peer::update_peer_status)) // Accept/reject peer
        .route("/peers/:id/url", put(peer::update_peer_url)) // Update peer URL (mDNS IP changes)
        .route(
            "/peers/:id/display-name",
            axum::routing::patch(peer::update_peer_display_name),
        )
        .route("/peers/connect", post(peer::connect))
        .route(
            "/peers/auto_approve_all",
            post(peer::auto_approve_all_peers),
        )
        .route("/peers/:id/sync", post(peer::sync_peer)) // Sync remote books by ID
        .route("/peers/sync_by_url", post(peer::sync_peer_by_url)) // Sync by URL (solves Hub ID mismatch)
        .route("/peers/:id/cache_books", post(peer::cache_books_by_id)) // Save pre-fetched books to cache
        .route("/peers/:id/books", get(peer::list_peer_books))
        .route("/peers/books_by_url", post(peer::list_peer_books_by_url)) // Get books by URL
        .route(
            "/peers/cached_books_by_url",
            post(peer::get_cached_books_by_url),
        ) // Get cached books with metadata
        .route(
            "/peers/cleanup_stale_cache",
            post(peer::cleanup_stale_peer_books),
        ) // TTL cleanup for privacy
        .route("/peers/cover-proxy", get(peer::cover_proxy))
        .route("/peers/hub-cover", get(peer::hub_cover)) // Hub cover, decrypted for the reader (ADR-077)
        .route("/peers/proxy_search", post(peer::proxy_search)) // Local fan-out; calls peers' /peers/search
        .route("/peers/return_book", post(peer::return_borrowed_book)) // Borrower-initiated return
        .route("/peers/request_by_url", post(peer::request_book_by_url)) // Send request by URL
        .route("/peers/:id/offer-loan", post(peer::offer_loan)) // Lender-initiated loan to peer
        .route("/peers/:id/request", post(peer::request_book)) // Send request
        .route("/peers/requests", get(peer::list_requests)) // List incoming requests
        .route(
            "/peers/requests/outgoing",
            get(peer::list_outgoing_requests).post(peer::create_outgoing_request),
        ) // List/Create outgoing requests
        .route(
            "/peers/requests/outgoing/clear",
            axum::routing::delete(peer::clear_outgoing_requests),
        ) // Clear non-pending outgoing requests
        .route(
            "/peers/requests/outgoing/:id",
            axum::routing::delete(peer::delete_outgoing_request),
        )
        .route(
            "/peers/requests/outgoing/sync",
            post(peer::sync_outgoing_requests),
        ) // Sync pending outgoing requests with lenders
        .route(
            "/peers/requests/clear",
            axum::routing::delete(peer::clear_incoming_requests),
        ) // Clear non-pending incoming requests
        .route(
            "/peers/requests/:id",
            axum::routing::delete(peer::delete_request),
        ) // Delete request (local; the peer-facing PUT lives in public_routes)
        // Dead plaintext receivers from a shelved device-to-device sync feature:
        // no caller constructs these URLs (in either the Rust core or the Flutter
        // client). `pull_operations` would dump the whole operation_log and
        // `push_operations` would ingest oplog rows unauthenticated, so they are
        // guarded rather than left reachable on the LAN.
        .route("/peers/push", post(peer::push_operations))
        .route("/peers/pull", get(peer::pull_operations))
        // Local Discovery (mDNS) - local control only
        .route("/discovery/local", get(discovery::list_local_peers))
        .route("/discovery/status", get(discovery::mdns_status))
        .route("/discovery/toggle", post(discovery::toggle_mdns))
        // Scanning
        .route("/scan/image", post(scan::scan_image))
        // Batch Operations
        .route("/books/batch/edit", post(batch::batch_edit))
        .route("/books/batch/assign", post(batch::batch_assign))
        .route("/books/batch/sort", post(batch::batch_sort))
        .route("/books/duplicates", get(batch::find_duplicates))
        // Copies
        .route("/copies", get(copy::list_copies))
        .route("/copies", post(copy::create_copy))
        .route("/copies/borrowed", get(copy::get_borrowed_copies))
        .route("/books/:id/copies", get(copy::get_book_copies))
        .route(
            "/copies/:id",
            get(copy::get_copy)
                .put(copy::update_copy)
                .delete(copy::delete_copy),
        )
        // Contacts
        .route(
            "/contacts",
            get(contact::list_contacts).post(contact::create_contact),
        )
        .route(
            "/contacts/:id",
            get(contact::get_contact)
                .put(contact::update_contact)
                .delete(contact::delete_contact),
        )
        .route("/profile", put(profile::update_profile))
        // Loans
        .route("/loans", get(loan::list_loans).post(loan::create_loan))
        .route("/loans/:id/return", put(loan::return_loan))
        .route(
            "/loan-settings",
            get(loan::get_loan_settings).put(loan::update_loan_settings),
        )
        .route(
            "/loan-settings/effective/:book_id",
            get(loan::get_effective_loan_duration),
        )
        // Sales (Bookseller profile)
        .route("/sales", get(sales::list_sales).post(sales::create_sale))
        .route("/sales/:id", axum::routing::delete(sales::cancel_sale))
        .route("/statistics/sales", get(sales::get_sales_statistics))
        // Lookup
        .route("/lookup/:isbn", get(lookup::lookup_book))
        // Bulk metadata gap-fill (ADR-041)
        .route("/metadata-fill/stats", get(metadata_fill::get_stats))
        .route(
            "/metadata-fill/processable",
            get(metadata_fill::get_processable),
        )
        .route(
            "/metadata-fill/covers-unavailable",
            get(metadata_fill::get_covers_sources_have_not),
        )
        .route("/metadata-fill/start", post(metadata_fill::start))
        .route(
            "/metadata-fill/book/:book_id",
            post(metadata_fill::fill_book),
        )
        .route("/metadata-fill/progress", get(metadata_fill::get_progress))
        .route("/metadata-fill/cancel", post(metadata_fill::cancel))
        .route("/metadata-fill/recent", get(metadata_fill::get_recent))
        .route("/metadata-fill/no-isbn", get(metadata_fill::get_no_isbn))
        .route(
            "/metadata-fill/incomplete",
            get(metadata_fill::get_incomplete),
        )
        .route(
            "/metadata-fill/undo/field/:journal_id",
            post(metadata_fill::undo_field),
        )
        .route("/metadata-fill/undo/book", post(metadata_fill::undo_book))
        .route(
            "/metadata-fill/undo/run/:batch_id",
            post(metadata_fill::undo_run),
        )
        // Data Import/Export
        .route("/import/file", axum::routing::post(data::import_file))
        // Setup and Config (GET /config is peer-facing and lives in public_routes)
        .route("/setup", axum::routing::post(setup::setup))
        .route("/reset", axum::routing::post(setup::reset_app))
        .route("/identity/init", post(setup::init_identity))
        // Integrations (Professional)
        .route(
            "/integrations/sudoc/search",
            get(integrations::search_sudoc),
        )
        .route(
            "/integrations/openlibrary/search",
            get(integrations::search_openlibrary),
        )
        .route(
            "/integrations/search_unified",
            get(integrations::search_unified),
        )
        .route("/integrations/mcp-config", get(integrations::mcp_config))
        // Internal loopback-only endpoint: lets the standalone `--mcp` helper proxy
        // JSON-RPC to this running app (which already holds an initialized database).
        .route("/mcp/rpc", post(mcp::rpc_endpoint))
        // Gamification (public-stats is peer-facing and lives in public_routes)
        .route("/user/status", get(gamification::get_user_status))
        .route(
            "/gamification/leaderboard",
            get(gamification::get_leaderboard),
        )
        .route(
            "/gamification/refresh-leaderboard",
            post(gamification::refresh_leaderboard),
        )
        // Book Notes (self-contained module)
        .merge(crate::modules::book_notes::routes())
        // Memory Game (self-contained module)
        .merge(crate::modules::memory_game::routes())
        // Sliding Puzzle (self-contained module)
        .merge(crate::modules::sliding_puzzle::routes())
        // Hangman (self-contained module)
        .merge(crate::modules::hangman::routes())
        // Operation Log Viewer (self-contained module)
        .merge(crate::modules::operation_log_viewer::routes())
        // Peer relay setup (local configuration)
        .route("/peers/relay/setup", post(peer::setup_relay))
        .route(
            "/peers/relay/config",
            get(peer::get_relay_config_endpoint).delete(peer::delete_relay_config_endpoint),
        )
        // Peer relay library sync (ADR-012) - local orchestrators
        .route(
            "/peers/relay/library_request",
            post(peer::relay_library_request),
        )
        .route(
            "/peers/relay/await_response",
            post(peer::await_relay_response),
        )
        // Relay control (local trigger/status; the mailbox itself is peer-facing)
        .route("/relay/poll_now", post(relay::poll_now))
        .route("/relay/status", get(relay::relay_status))
        // View stats
        .route("/stats/views", get(view_counter::get_view_stats_handler))
        // Export/Import
        .route("/export", get(export::export_data))
        // Human-readable catalogue listing (spreadsheet), not a backup:
        // it cannot be re-imported and is not the `.bgbackup` archive.
        .route("/export/csv", get(export::export_catalog_csv))
        .route("/import", post(export::import_data))
        .route("/import-upsert", post(export::import_data_upsert))
}
