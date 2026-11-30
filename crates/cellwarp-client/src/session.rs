//! Client session driver and platform abstraction traits.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cellwarp_protocol::control::{
    AppEntry, AppStatus, AudioStreamConfig, ControlMessage, ImageFormat, SessionInfo,
};
use cellwarp_protocol::input::{InputDeduplicatorStats, InputState};
use cellwarp_protocol::video::{VideoStreamConfig, WarpStreamConfig};
use cellwarp_protocol::wire::{
    DownlinkVideoSliceHeader, MIN_COMPATIBLE_PROTOCOL_VERSION, PROTOCOL_VERSION,
};
use cellwarp_transport::pairing::ClientPairing;
use cellwarp_transport::{CertFingerprint, ControlChannel};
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
                // v2 only adds flags/messages, so any host speaking at least the
                // minimum version interoperates; features are gated on the value.
                if protocol_version < MIN_COMPATIBLE_PROTOCOL_VERSION {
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
            // v2 hosts answer an unpaired certificate with a refusal.
            ControlMessage::PairResult { reason, .. } => Err(ClientError::NotPaired(reason)),
            _ => Err(ClientError::UnexpectedControlMessage("expected ServerHello")),
        }
    }

    /// Query cumulative input deduplication statistics from the host.
    pub async fn request_stats(
        ctrl: &mut ControlChannel,
    ) -> Result<InputDeduplicatorStats, ClientError> {
        ctrl.send(&ControlMessage::InputStatsRequest).await?;
        recv_reply(ctrl, "expected InputStatsResponse", |m| match m {
            ControlMessage::InputStatsResponse(stats) => Some(stats),
            _ => None,
        })
        .await
    }

    /// Negotiate Phase 4 client reprojection, overscan border, and HUD masking parameters.
    pub async fn negotiate_warp(
        ctrl: &mut ControlChannel,
        offer: WarpStreamConfig,
    ) -> Result<WarpStreamConfig, ClientError> {
        ctrl.send(&ControlMessage::WarpOffer(offer)).await?;
        recv_reply(ctrl, "expected WarpAccept", |m| match m {
            ControlMessage::WarpAccept(accepted) => Some(accepted),
            _ => None,
        })
        .await
    }

    /// Negotiate video encoding parameters with the streaming host.
    pub async fn negotiate_video(
        ctrl: &mut ControlChannel,
        offer: VideoStreamConfig,
    ) -> Result<VideoStreamConfig, ClientError> {
        ctrl.send(&ControlMessage::VideoOffer(offer)).await?;
        recv_reply(ctrl, "expected VideoAccept", |m| match m {
            ControlMessage::VideoAccept(accepted) => Some(accepted),
            _ => None,
        })
        .await
    }

    /// Negotiate stereo Opus audio parameters with the streaming host.
    pub async fn negotiate_audio(
        ctrl: &mut ControlChannel,
        offer: AudioStreamConfig,
    ) -> Result<AudioStreamConfig, ClientError> {
        ctrl.send(&ControlMessage::AudioOffer(offer)).await?;
        recv_reply(ctrl, "expected AudioAccept", |m| match m {
            ControlMessage::AudioAccept(accepted) => Some(accepted),
            _ => None,
        })
        .await
    }

    /// Ask the host to size its headless virtual output to the client panel
    /// (nominal size + refresh). Returns the applied `(width, height,
    /// refresh_mhz)` of the (overscanned) output; `(0, 0, 0)` when the host has
    /// no headless display.
    pub async fn negotiate_virtual_output(
        ctrl: &mut ControlChannel,
        mode: cellwarp_protocol::control::VirtualOutputMode,
    ) -> Result<(u16, u16, u32), ClientError> {
        ctrl.send(&ControlMessage::VirtualOutputOffer(mode)).await?;
        recv_reply(ctrl, "expected VirtualOutputAccept", |m| match m {
            ControlMessage::VirtualOutputAccept {
                width,
                height,
                refresh_mhz,
            } => Some((width, height, refresh_mhz)),
            _ => None,
        })
        .await
    }

    /// v2: query whether this connection resumed a running session and which
    /// app is running.
    pub async fn query_session(ctrl: &mut ControlChannel) -> Result<SessionInfo, ClientError> {
        ctrl.send(&ControlMessage::SessionQuery).await?;
        recv_reply(ctrl, "expected SessionInfo", |m| match m {
            ControlMessage::SessionInfo(info) => Some(info),
            _ => None,
        })
        .await
    }

    /// v2: fetch the host's app catalog.
    pub async fn list_apps(ctrl: &mut ControlChannel) -> Result<Vec<AppEntry>, ClientError> {
        ctrl.send(&ControlMessage::ListApps).await?;
        recv_reply(ctrl, "expected AppList", |m| match m {
            ControlMessage::AppList(apps) => Some(apps),
            _ => None,
        })
        .await
    }

    /// v2: fetch an app's cover image. Returns `None` when the app has no
    /// cover, otherwise `(format, cover_etag, bytes)`. Fetch while browsing
    /// (the image shares the link with the stream).
    pub async fn fetch_app_cover(
        ctrl: &mut ControlChannel,
        app_id: &str,
    ) -> Result<Option<(ImageFormat, u64, Vec<u8>)>, ClientError> {
        ctrl.send(&ControlMessage::GetAppCover {
            app_id: app_id.to_string(),
        })
        .await?;
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let msg = ctrl.recv().await?;
            match msg {
                ControlMessage::AppCoverChunk {
                    app_id: id,
                    cover_etag,
                    format,
                    total_len,
                    offset,
                    data,
                } if id == app_id => {
                    if total_len == 0 || format == ImageFormat::None {
                        return Ok(None);
                    }
                    if offset as usize != buf.len() || total_len as usize > 16 * 1024 * 1024 {
                        return Err(ClientError::UnexpectedControlMessage("cover chunk out of order"));
                    }
                    if buf.is_empty() {
                        buf.reserve(total_len as usize);
                    }
                    buf.extend_from_slice(&data);
                    if buf.len() >= total_len as usize {
                        buf.truncate(total_len as usize);
                        return Ok(Some((format, cover_etag, buf)));
                    }
                }
                m if m.is_async_notification() => continue,
                _ => return Err(ClientError::UnexpectedControlMessage("expected AppCoverChunk")),
            }
        }
    }

    /// v2: launch catalog app `app_id`. Check the returned status' `state`.
    pub async fn launch_app(ctrl: &mut ControlChannel, app_id: &str) -> Result<AppStatus, ClientError> {
        ctrl.send(&ControlMessage::LaunchApp {
            app_id: app_id.to_string(),
        })
        .await?;
        recv_app_status_reply(ctrl).await
    }

    /// v2: stop the running app (the session stays up).
    pub async fn stop_app(ctrl: &mut ControlChannel) -> Result<AppStatus, ClientError> {
        ctrl.send(&ControlMessage::StopApp).await?;
        recv_app_status_reply(ctrl).await
    }

    /// v2: end the host session now (stops the app). The host closes the
    /// connection afterwards with `CLOSE_SESSION_ENDED`.
    pub async fn end_session(ctrl: &mut ControlChannel) -> Result<(), ClientError> {
        ctrl.send(&ControlMessage::EndSession).await?;
        loop {
            match ctrl.recv().await? {
                ControlMessage::SessionEnded => return Ok(()),
                m if m.is_async_notification() => continue,
                _ => return Err(ClientError::UnexpectedControlMessage("expected SessionEnded")),
            }
        }
    }

    /// v2: pair with a host using `pin` (generated with
    /// [`cellwarp_transport::pairing::generate_pin`] and shown to the user, who
    /// types it on the host). Must be the first exchange on a fresh connection.
    /// `client_fp` is this device's certificate fingerprint and `host_fp` the
    /// host fingerprint observed on the connection; on success the caller
    /// should persist `host_fp` and connect with it pinned from then on.
    ///
    /// Waits for the host user, so callers should apply their own timeout
    /// (the host drops pending requests after 2 minutes).
    pub async fn pair(
        ctrl: &mut ControlChannel,
        client_name: &str,
        pin: &str,
        client_fp: CertFingerprint,
        host_fp: CertFingerprint,
    ) -> Result<(), ClientError> {
        let (pairing, msg) = ClientPairing::start(pin, client_fp, host_fp)
            .map_err(|e| ClientError::Pairing(e.to_string()))?;
        ctrl.send(&ControlMessage::PairRequest {
            client_name: client_name.to_string(),
            spake_msg: msg,
        })
        .await?;
        match ctrl.recv().await? {
            ControlMessage::PairChallenge { spake_msg, confirm } => {
                match pairing.finish(&spake_msg, &confirm) {
                    Ok(client_confirm) => {
                        ctrl.send(&ControlMessage::PairConfirm {
                            confirm: client_confirm,
                        })
                        .await?;
                    }
                    Err(e) => {
                        // Tell the host so it can surface "wrong PIN" immediately.
                        let _ = ctrl.send(&ControlMessage::PairConfirm { confirm: [0; 32] }).await;
                        return Err(ClientError::Pairing(e.to_string()));
                    }
                }
            }
            ControlMessage::PairResult { reason, .. } => return Err(ClientError::Pairing(reason)),
            _ => return Err(ClientError::UnexpectedControlMessage("expected PairChallenge")),
        }
        match ctrl.recv().await? {
            ControlMessage::PairResult { accepted: true, .. } => Ok(()),
            ControlMessage::PairResult { reason, .. } => Err(ClientError::Pairing(reason)),
            _ => Err(ClientError::UnexpectedControlMessage("expected PairResult")),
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

/// Wait for the reply `pick` accepts, skipping host notifications that can
/// arrive at any time (`StreamAdaptation`, unsolicited `AppStatus`, ...).
async fn recv_reply<T>(
    ctrl: &mut ControlChannel,
    what: &'static str,
    pick: impl Fn(ControlMessage) -> Option<T>,
) -> Result<T, ClientError> {
    loop {
        let msg = ctrl.recv().await?;
        let is_note = msg.is_async_notification();
        match pick(msg) {
            Some(v) => return Ok(v),
            None if is_note => continue,
            None => return Err(ClientError::UnexpectedControlMessage(what)),
        }
    }
}

/// `AppStatus` is both a reply and an async notification; the reply is the
/// first one received after the request (an exit notification racing the
/// request carries the same information).
async fn recv_app_status_reply(ctrl: &mut ControlChannel) -> Result<AppStatus, ClientError> {
    loop {
        match ctrl.recv().await? {
            ControlMessage::AppStatus(st) => return Ok(st),
            m if m.is_async_notification() => continue,
            _ => return Err(ClientError::UnexpectedControlMessage("expected AppStatus")),
        }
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
