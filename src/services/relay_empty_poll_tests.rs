//! A poll that finds the mailbox empty: the hub nudges on directory events
//! (follow and borrow requests, their answers) that deposit nothing, so a
//! poll the sidecar triggered tells the app even then (ADR-017, ADR-078
//! D4). The periodic poll, which finds nothing most of the time, does not.

use tokio::sync::broadcast::error::TryRecvError;

use crate::services::nudge_events::{self, NudgeSource};
use crate::services::relay_poller::poll_once;
use crate::services::relay_test_support::{Device, FakeHub};

/// Poll `device`'s empty mailbox and count the events the bus carried for
/// it. The bus is process-wide: events of other tests are skipped.
async fn events_after_an_empty_poll(device: &Device, source: NudgeSource) -> usize {
    let mut events = nudge_events::bus().subscribe();
    poll_once(&device.state, source).await.expect("poll");
    let mut count = 0;
    loop {
        match events.try_recv() {
            Ok(event) if event.mailbox_id == device.mailbox => {
                assert_eq!(event.source, source);
                count += 1;
            }
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty | TryRecvError::Closed) => return count,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_poll_triggered_by_the_sidecar_reaches_the_app() {
    let hub = FakeHub::start().await;
    let device = Device::new(&hub).await;
    assert_eq!(
        events_after_an_empty_poll(&device, NudgeSource::WebSocket).await,
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_periodic_or_manual_poll_tells_nobody() {
    let hub = FakeHub::start().await;
    let device = Device::new(&hub).await;
    assert_eq!(
        events_after_an_empty_poll(&device, NudgeSource::Polling).await,
        0
    );
    assert_eq!(
        events_after_an_empty_poll(&device, NudgeSource::Manual).await,
        0
    );
}
