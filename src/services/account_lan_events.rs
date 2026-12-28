//! Process-wide event bus for pulls that another device of the account asked this one to
//! make over the local network (ADR-075, D5).
//!
//! The person did not tap on this device, so nothing in the app knows the database just
//! changed: the app subscribes through the FRB stream `subscribe_account_lan_pulls()`, shows
//! the exchange and reloads what it displays. Same design as `catalog_events.rs`: a
//! singleton broadcast bus, slow subscribers lag without blocking the emitter, and the
//! event carries counts and a device id, never book data.

use std::sync::OnceLock;
use tokio::sync::broadcast::{self, Receiver, Sender};

/// Maximum buffered events per subscriber.
const CHANNEL_CAPACITY: usize = 16;

/// A pull this device made because an account device asked for it, once it is over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountLanPulled {
    /// The account device this one pulled from, as the registry names it.
    pub peer_device_id: String,
    /// Changes written to the database.
    pub applied: u64,
    /// Covers put in place.
    pub covers: u64,
    /// Lanes the engine could not merge, queued for retry.
    pub failed: u64,
    /// The exchange that asked for this pull is an automatic one: nothing to announce.
    pub automatic: bool,
}

impl AccountLanPulled {
    /// Read the counts of an exchange report (the JSON of `lan_sync`). A count that is
    /// missing reads as zero.
    pub fn from_report(peer_device_id: &str, report: &serde_json::Value, automatic: bool) -> Self {
        let count = |key: &str| report[key].as_u64().unwrap_or(0);
        Self {
            peer_device_id: peer_device_id.to_string(),
            applied: count("applied"),
            covers: count("covers"),
            failed: count("failed"),
            automatic,
        }
    }
}

/// Process-wide bus of [`AccountLanPulled`].
pub struct AccountLanEventBus {
    tx: Sender<AccountLanPulled>,
}

impl AccountLanEventBus {
    pub(crate) fn new() -> Self {
        let (tx, _) = broadcast::channel(CHANNEL_CAPACITY);
        Self { tx }
    }

    /// Emit an event. Non-blocking; dropped when nobody listens.
    pub fn emit(&self, event: AccountLanPulled) {
        let _ = self.tx.send(event);
    }

    /// Subscribe a fresh receiver. Drop it to unsubscribe.
    pub fn subscribe(&self) -> Receiver<AccountLanPulled> {
        self.tx.subscribe()
    }
}

/// The process-wide bus, created on first use.
pub fn bus() -> &'static AccountLanEventBus {
    static INSTANCE: OnceLock<AccountLanEventBus> = OnceLock::new();
    INSTANCE.get_or_init(AccountLanEventBus::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counts_come_from_the_exchange_report() {
        let report = serde_json::json!({
            "synced": true, "applied": 12, "covers": 3, "failed": 1,
        });

        let event = AccountLanPulled::from_report("dev-1", &report, true);

        assert_eq!(
            event,
            AccountLanPulled {
                peer_device_id: "dev-1".to_string(),
                applied: 12,
                covers: 3,
                failed: 1,
                automatic: true,
            }
        );
    }

    #[test]
    fn a_missing_count_reads_as_zero() {
        let event =
            AccountLanPulled::from_report("dev-1", &serde_json::json!({"synced": true}), false);

        assert_eq!((event.applied, event.covers, event.failed), (0, 0, 0));
    }

    #[tokio::test]
    async fn a_subscriber_receives_what_is_emitted_and_nobody_blocks_the_emitter() {
        let bus = AccountLanEventBus::new();
        bus.emit(AccountLanPulled::from_report(
            "orphan",
            &serde_json::json!({}),
            false,
        ));
        let mut rx = bus.subscribe();

        bus.emit(AccountLanPulled::from_report(
            "dev-2",
            &serde_json::json!({"applied": 4}),
            false,
        ));

        let received = rx.recv().await.unwrap();
        assert_eq!(received.peer_device_id, "dev-2");
        assert_eq!(received.applied, 4);
    }
}
