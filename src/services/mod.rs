//! Services Layer
//!
//! This module contains pure business logic extracted from HTTP handlers.
//! Services can be called directly via FFI or through Axum handlers.

pub mod account_enrollment;
pub mod account_lan_events;
pub mod account_lan_exchange;
pub mod account_lan_http;
pub mod account_lan_service;
pub mod account_pairing;
pub mod account_passphrase_rotation;
pub mod account_session_service;
pub mod account_signup_service;
pub mod account_sync_client;
pub mod account_sync_engine;
pub mod author_names;
pub mod book_merge_service;
pub mod book_service;
pub mod catalog_events;
pub mod catalog_notification;
pub mod collection_service;
pub mod contact_service;
#[cfg(feature = "account_sync")]
pub mod cover_sync;
#[cfg(any(feature = "crsqlite", feature = "crsqlite-static"))]
pub mod crsqlite_engine;
pub mod crypto_service;
pub mod delta_service;
pub mod discovery_lookup_service;
pub mod e2ee_transport;
pub mod favorites_service;
pub mod game_finish;
pub mod gamification_service;
pub mod household_import;
pub mod household_service;
pub mod hub_borrow_loans;
pub mod hub_borrow_seal;
pub mod hub_catalog_e2ee;
pub mod hub_catalog_key_store;
pub mod hub_catalog_readers;
pub mod hub_catalog_sync;
pub mod hub_cover_read;
pub mod hub_cover_send;
pub mod hub_directory_service;
pub mod hub_gate;
pub mod hub_withdrawal;
pub mod identity_service;
pub mod import_completion_service;
pub mod leaderboard_events;
pub mod loan_service;
pub mod lookup_service;
pub mod mcp_tool_service;
pub mod mdns;
pub mod metadata_fill_service;
pub mod notification_service;
pub mod nudge_events;
pub mod oplog_pruner;
pub mod peer_delta_sync;
pub mod peer_identity_sync;
pub mod profile_events;
pub mod profile_notification;
pub mod recommendation_service;
#[cfg(test)]
mod relay_burst_tests;
#[cfg(test)]
mod relay_cancel_tests;
#[cfg(test)]
mod relay_catalog_size_tests;
#[cfg(test)]
mod relay_credentials_handshake_tests;
#[cfg(test)]
mod relay_credentials_request_tests;
#[cfg(test)]
mod relay_empty_poll_tests;
#[cfg(test)]
mod relay_late_delivery_tests;
#[cfg(test)]
mod relay_pending_library_tests;
pub mod relay_poller;
pub mod relay_session;
#[cfg(test)]
mod relay_test_support;
pub mod relay_transport;
pub mod sale_service; // Service de vente pour profil Libraire
pub mod shelf_spelling;
pub mod shelf_tree_service;
pub mod shelving_service;
#[cfg(test)]
mod status_query_relay_tests;
pub mod web_cover_service;
pub mod wishlist_service;
pub mod ws_nudge;

// Re-export for convenience
pub use book_service::*;
pub use identity_service::IdentityService;
pub use mdns::{
    DiscoveredPeer, MAX_DISCOVERED_PEERS, get_local_peer_count, get_local_peers, init_mdns,
    is_mdns_active, restart_mdns, stop_mdns,
};
