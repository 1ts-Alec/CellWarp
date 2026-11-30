//! Client session driver and platform abstraction traits.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cellwarp_protocol::control::{AudioStreamConfig, ControlMessage};
use cellwarp_protocol::input::{InputDeduplicatorStats, InputState};
use cellwarp_protocol::video::{VideoStreamConfig, WarpStreamConfig};
use cellwarp_protocol::wire::{DownlinkVideoSliceHeader, PROTOCOL_VERSION};
use cellwarp_transport::ControlChannel;
use tokio::sync::watch;

use crate::ring_buffer::{InputRingBuffer, DEFAULT_RING_CAPACITY};
use crate::transmitter::InputTransmitter;
use crate::ClientError;

/// Platform-specific local controller source polled at 500–1000 Hz.
pub trait InputSource: Send {
    fn poll(&mut self) -> InputState;
}

/// Platform-specific receiver for downlink video slice datagrams (Phase 2+).
pub trait VideoSliceSink: Send {
    fn on_video_slice(&mut self, header: &DownlinkVideoSliceHeader, payload: &[u8]);
}

/// Negotiated session parameters returned by the host during handshake.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ServerHello {
    pub protocol_version: u8,
    pub max_datagram_payload: u16,
    pub negotiated_input_rate_hz: u16,
}

/// Configuration for [`ClientSession`].
#[derive(Clone, Debug)]
pub struct ClientSessionConfig {
    pub poll_rate_hz: u16,
    pub uplink_rate_hz: u16,
    pub client_name: String,
    pub ring_capacity: usize,
}

impl Default for ClientSessionConfig {
    fn default() -> Self {
        Self {
            poll_rate_hz: 1000,
            uplink_rate_hz: 250,
            client_name: "cellwarp-client".to_string(),
            ring_capacity: DEFAULT_RING_CAPACITY,
        }
    }
}

/// Coordinates client-side control handshake, local 500–1000 Hz ring buffer, and
/// decoupled 125/250 Hz uplink datagram transmission.
#[derive(Debug)]
pub struct ClientSession {
    config: ClientSessionConfig,
    ring: Arc<Mutex<InputRingBuffer>>,
    transmitter: InputTransmitter,
}

impl ClientSession {
    pub fn new(config: ClientSessionConfig) -> Self {
        let ring = Arc::new(Mutex::new(InputRingBuffer::new(config.ring_capacity)));
        Self {
            config,
            ring,
            transmitter: InputTransmitter::new(),
        }
    }

    pub fn ring_buffer(&self) -> Arc<Mutex<InputRingBuffer>> {
        self.ring.clone()
    }

    pub fn config(&self) -> &ClientSessionConfig {
        &self.config
    }

    /// Perform the [`ControlMessage::ClientHello`] / [`ControlMessage::ServerHello`] handshake.
    pub async fn handshake(&self, ctrl: &mut ControlChannel) -> Result<ServerHello, ClientError> {
        ctrl.send(&ControlMessage::ClientHello {
            protocol_version: PROTOCOL_VERSION,
            input_rate_hz: self.config.uplink_rate_hz,
            client_name: self.config.client_name.clone(),
        })
        .await?;

        match ctrl.recv().await? {
            ControlMessage::ServerHello {
                protocol_version,
                max_datagram_payload,
                negotiated_input_rate_hz,
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    return Err(ClientError::ProtocolVersionMismatch {
                        host: protocol_version,
                        client: PROTOCOL_VERSION,
                    });
                }
                Ok(ServerHello {
                    protocol_version,
                    max_datagram_payload,
                    negotiated_input_rate_hz,
                })
            }
            _ => Err(ClientError::UnexpectedControlMessage("expected ServerHello")),
        }
    }

    /// Query cumulative input deduplication statistics from the host.
    pub async fn request_stats(
        ctrl: &mut ControlChannel,
    ) -> Result<InputDeduplicatorStats, ClientError> {
        ctrl.send(&ControlMessage::InputStatsRequest).await?;
        match ctrl.recv().await? {
            ControlMessage::InputStatsResponse(stats) => Ok(stats),
            _ => Err(ClientError::UnexpectedControlMessage(
                "expected InputStatsResponse",
            )),
        }
    }

    /// Negotiate Phase 4 client reprojection, overscan border, and HUD masking parameters.
    pub async fn negotiate_warp(
        ctrl: &mut ControlChannel,
        offer: WarpStreamConfig,
    ) -> Result<WarpStreamConfig, ClientError> {
        ctrl.send(&ControlMessage::WarpOffer(offer)).await?;
        match ctrl.recv().await? {
            ControlMessage::WarpAccept(accepted) => Ok(accepted),
            _ => Err(ClientError::UnexpectedControlMessage("expected WarpAccept")),
        }
    }

    /// Negotiate video encoding parameters with the streaming host.
    pub async fn negotiate_video(
        ctrl: &mut ControlChannel,
        offer: VideoStreamConfig,
    ) -> Result<VideoStreamConfig, ClientError> {
        ctrl.send(&ControlMessage::VideoOffer(offer)).await?;
        match ctrl.recv().await? {
            ControlMessage::VideoAccept(accepted) => Ok(accepted),
            _ => Err(ClientError::UnexpectedControlMessage("expected VideoAccept")),
        }
    }

    /// Negotiate stereo Opus audio parameters with the streaming host.
    pub async fn negotiate_audio(
        ctrl: &mut ControlChannel,
        offer: AudioStreamConfig,
    ) -> Result<AudioStreamConfig, ClientError> {
        ctrl.send(&ControlMessage::AudioOffer(offer)).await?;
        match ctrl.recv().await? {
            ControlMessage::AudioAccept(accepted) => Ok(accepted),
            _ => Err(ClientError::UnexpectedControlMessage("expected AudioAccept")),
        }
    }

    /// Record a high-rate local sample into the shared ring buffer.
    pub fn record_local_sample(&self, timestamp_us: u32, state: InputState) -> u64 {
        let mut ring = self.ring.lock().expect("input ring mutex poisoned");
        ring.push_local(timestamp_us, state)
    }

    /// Stamp the latest local sample with the next `seq_id` and transmit a 58-byte
    /// unreliable datagram carrying it plus the last 3 snapshots.
    pub fn send_uplink_tick(
        &mut self,
        conn: &quinn::Connection,
        client_time_us: u32,
    ) -> Result<Option<u32>, ClientError> {
        let seq_id = self.transmitter.next_seq_id();
        let sample = {
            let mut ring = self.ring.lock().expect("input ring mutex poisoned");
            ring.stamp_uplink_seq(seq_id)
        };
        let Some(sample) = sample else {
            return Ok(None);
        };
        let bytes = self
            .transmitter
            .build_datagram_bytes(client_time_us, sample.state);
        conn.send_datagram(bytes)?;
        Ok(Some(seq_id))
    }
}

/// Continuously poll `source` at `poll_rate_hz` (500–1000 Hz) into `ring` until `shutdown` fires.
pub async fn run_local_poller<S: InputSource>(
    ring: Arc<Mutex<InputRingBuffer>>,
    mut source: S,
    poll_rate_hz: u16,
    start: Instant,
    mut shutdown: watch::Receiver<bool>,
) {
    let period = Duration::from_secs_f64(1.0 / (poll_rate_hz.max(1) as f64));
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let ts_us = start.elapsed().as_micros() as u32;
                let state = source.poll();
                let mut guard = ring.lock().expect("input ring mutex poisoned");
                guard.push_local(ts_us, state);
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

/// Continuously sample the latest state from `ring` at `uplink_rate_hz` (125–250 Hz)
/// and send unreliable QUIC datagrams with 3-snapshot history until `shutdown` fires.
pub async fn run_uplink_loop(
    ring: Arc<Mutex<InputRingBuffer>>,
    conn: quinn::Connection,
    uplink_rate_hz: u16,
    start: Instant,
    mut shutdown: watch::Receiver<bool>,
) -> Result<u64, ClientError> {
    let period = Duration::from_secs_f64(1.0 / (uplink_rate_hz.max(1) as f64));
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut tx = InputTransmitter::new();
    let mut sent = 0u64;

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let seq_id = tx.next_seq_id();
                let sample = {
                    let mut guard = ring.lock().expect("input ring mutex poisoned");
                    guard.stamp_uplink_seq(seq_id)
                };
                if let Some(sample) = sample {
                    let ts_us = start.elapsed().as_micros() as u32;
                    let bytes = tx.build_datagram_bytes(ts_us, sample.state);
                    conn.send_datagram(bytes)?;
                    sent += 1;
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }

    Ok(sent)
}
