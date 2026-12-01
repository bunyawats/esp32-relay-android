//! The MQTT task: owns the rumqttc event loop on a tokio runtime in its own thread.
//!
//! No Slint imports: it reports through a callback (`sink`), which the UI layer forwards to the
//! Slint event loop.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};

use crate::protocol::{Availability, Liveness, Status};
use crate::settings::Settings;

const KEEP_ALIVE: Duration = Duration::from_secs(15);
const RECONNECT_DELAY: Duration = Duration::from_secs(2);
const WATCHDOG_PERIOD: Duration = Duration::from_secs(5);
const REQUEST_CAPACITY: usize = 16;

/// What the MQTT task reports to the UI.
#[derive(Debug, Clone)]
pub enum MqttEvent {
    /// Connected to the broker and subscribed (or subscribing) to the status topic.
    BrokerConnected,
    /// The connection failed or dropped; rumqttc retries after a short delay.
    BrokerError(String),
    /// A valid status message from the board.
    Status(Status),
    /// A message on the status topic that didn't parse.
    BadStatus(String),
    /// The board's liveness changed (see `protocol::Liveness`).
    Liveness(Liveness),
}

/// Handle to the running MQTT task. Dropping it (or calling `stop`) shuts the task down.
pub struct MqttHandle {
    pub client: AsyncClient,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl MqttHandle {
    /// Stops the task: the event loop exits, the socket closes and the thread ends. Doesn't
    /// block; events already posted to the UI may still arrive.
    pub fn stop(mut self) {
        self.signal_shutdown();
    }

    fn signal_shutdown(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            // Err means the task has already ended, which is what we want anyway.
            let _ = tx.send(());
        }
    }
}

impl Drop for MqttHandle {
    fn drop(&mut self) {
        self.signal_shutdown();
    }
}

/// Tracks the board's announced availability, when the last status arrived, and which liveness
/// was last reported.
#[derive(Default)]
struct LivenessTracker {
    availability: Option<Availability>,
    last_status: Option<Instant>,
    reported: Option<Liveness>,
}

impl LivenessTracker {
    /// Returns the new liveness if it differs from the last one reported.
    fn update(&mut self, now: Instant) -> Option<Liveness> {
        let current = Liveness::evaluate(self.availability, self.last_status.map(|t| now - t));
        (self.reported != Some(current)).then(|| {
            self.reported = Some(current);
            current
        })
    }
}

/// Starts the MQTT task on a new thread with its own tokio runtime.
pub fn spawn<F>(settings: Settings, sink: F) -> std::io::Result<MqttHandle>
where
    F: Fn(MqttEvent) + Send + Sync + 'static,
{
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;

    let mut options = MqttOptions::new(
        settings.client_id.clone(),
        settings.broker_host.clone(),
        settings.broker_port,
    );
    options.set_keep_alive(KEEP_ALIVE).set_clean_session(true);
    let (client, mut eventloop) = AsyncClient::new(options, REQUEST_CAPACITY);

    let sink = Arc::new(sink);
    let tracker = Arc::new(Mutex::new(LivenessTracker::default()));
    let status_topic = settings.topics.status().to_owned();
    let availability_topic = settings.topics.availability().to_owned();
    let loop_client = client.clone();
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let thread = std::thread::Builder::new()
        .name("mqtt".to_owned())
        .spawn(move || {
            runtime.block_on(async move {
                // Offline watchdog: re-evaluates liveness even when no messages arrive.
                {
                    let sink = Arc::clone(&sink);
                    let tracker = Arc::clone(&tracker);
                    tokio::spawn(async move {
                        let mut tick = tokio::time::interval(WATCHDOG_PERIOD);
                        loop {
                            tick.tick().await;
                            let change = lock(&tracker).update(Instant::now());
                            if let Some(liveness) = change {
                                sink(MqttEvent::Liveness(liveness));
                            }
                        }
                    });
                }

                log::info!(
                    "MQTT connecting to {}:{} as {}",
                    settings.broker_host,
                    settings.broker_port,
                    settings.client_id
                );
                loop {
                    let polled = tokio::select! {
                        _ = &mut shutdown_rx => {
                            log::info!("MQTT task stopping");
                            break;
                        }
                        polled = eventloop.poll() => polled,
                    };
                    match polled {
                        Ok(Event::Incoming(Packet::ConnAck(_))) => {
                            log::info!("MQTT connected; subscribing to {status_topic} and {availability_topic}");
                            sink(MqttEvent::BrokerConnected);
                            // Anything seen before this connection is stale: show "unknown" until
                            // the (retained) status and availability arrive again.
                            {
                                let mut t = lock(&tracker);
                                t.availability = None;
                                t.last_status = None;
                                if let Some(l) = t.update(Instant::now()) {
                                    sink(MqttEvent::Liveness(l));
                                }
                            }
                            // Clean session: subscriptions are lost on every reconnect. Both topics are
                            // retained by current firmware, so their last values arrive straight away.
                            for topic in [&status_topic, &availability_topic] {
                                if let Err(e) = loop_client.try_subscribe(topic, QoS::AtLeastOnce) {
                                    log::error!("MQTT subscribe to {topic} failed: {e}");
                                    sink(MqttEvent::BrokerError(format!("subscribe failed: {e}")));
                                }
                            }
                        }
                        Ok(Event::Incoming(Packet::Publish(publish))) => {
                            if publish.topic == availability_topic {
                                match Availability::parse(&publish.payload) {
                                    Ok(availability) => {
                                        log::info!("Board availability: {availability:?}");
                                        let change = {
                                            let mut t = lock(&tracker);
                                            t.availability = Some(availability);
                                            t.update(Instant::now())
                                        };
                                        if let Some(l) = change {
                                            sink(MqttEvent::Liveness(l));
                                        }
                                    }
                                    Err(e) => log::warn!("Bad availability payload: {e}"),
                                }
                                continue;
                            }
                            if publish.topic != status_topic {
                                continue;
                            }
                            match Status::parse(&publish.payload) {
                                Ok(status) => {
                                    let change = {
                                        let mut t = lock(&tracker);
                                        t.last_status = Some(Instant::now());
                                        t.update(Instant::now())
                                    };
                                    sink(MqttEvent::Status(status));
                                    if let Some(l) = change {
                                        sink(MqttEvent::Liveness(l));
                                    }
                                }
                                Err(e) => {
                                    log::warn!("Bad status payload: {e}");
                                    sink(MqttEvent::BadStatus(e.to_string()));
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            log::warn!("MQTT connection error: {e}");
                            sink(MqttEvent::BrokerError(e.to_string()));
                            tokio::time::sleep(RECONNECT_DELAY).await;
                        }
                    }
                }
            });
        })?;

    // The thread ends by itself after shutdown; nothing needs to join it.
    drop(thread);
    Ok(MqttHandle {
        client,
        shutdown: Some(shutdown_tx),
    })
}

/// Locks the tracker, recovering from a poisoned mutex (the data stays valid).
fn lock(tracker: &Mutex<LivenessTracker>) -> std::sync::MutexGuard<'_, LivenessTracker> {
    tracker.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_reports_only_changes() {
        let start = Instant::now();
        let mut t = LivenessTracker::default();
        assert_eq!(t.update(start), Some(Liveness::Unknown));
        assert_eq!(t.update(start), None);
        t.last_status = Some(start);
        assert_eq!(t.update(start), Some(Liveness::Online));
        assert_eq!(t.update(start + Duration::from_secs(60)), None);
        assert_eq!(
            t.update(start + Duration::from_secs(71)),
            Some(Liveness::Offline)
        );
        t.last_status = None;
        assert_eq!(
            t.update(start + Duration::from_secs(72)),
            Some(Liveness::Unknown)
        );
        // The Last Will overrides a fresh status.
        t.last_status = Some(start + Duration::from_secs(72));
        t.availability = Some(Availability::Offline);
        assert_eq!(
            t.update(start + Duration::from_secs(73)),
            Some(Liveness::Offline)
        );
    }
}
