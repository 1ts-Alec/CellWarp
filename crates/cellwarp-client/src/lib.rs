//! Cross-platform CellWarp streaming client core (FFI/Swift-ready).
//!
//! Decouples high-rate local controller polling (500–1000 Hz) into [`InputRingBuffer`]
//! from the network uplink cadence (125–250 Hz) in [`InputTransmitter`], while keeping
//! platform I/O behind [`InputSource`] and [`VideoSliceSink`] traits.

pub mod audio;
pub mod ring_buffer;
pub mod session;
pub mod transmitter;
pub mod video;
pub mod warp;

use thiserror::Error;

pub use audio::{
    AudioDecodeError, AudioDecoder, AudioJitterBuffer, AudioJitterStats, AudioOutputError,
    AudioPlayoutAction,
};

pub use ring_buffer::{InputRingBuffer, LocalInputSample};
pub use session::{
    run_local_poller, run_uplink_loop, ClientSession, ClientSessionConfig, InputSource,
    ServerHello, VideoSliceSink,
};
pub use transmitter::InputTransmitter;
pub use video::{
    DecodedFrame, DecodedFrameData, DecodedFrameMeta, EncodedVideoFrame, FrameReassembler,
    VideoDecodeError, VideoDecoder, VideoRenderError, VideoRenderer,
};
pub use warp::{
    build_perspective_inv_homography, integrate_stick_since_ack, ClientWarpController,
    WarpRenderParams,
};

/// Errors returned by the CellWarp client core.
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("transport error: {0}")]
    Transport(#[from] cellwarp_transport::TransportError),

    #[error("QUIC datagram error: {0}")]
    Datagram(#[from] quinn::SendDatagramError),

    #[error("protocol error: {0}")]
    Protocol(#[from] cellwarp_protocol::ProtocolError),

    #[error("unexpected control response: {0}")]
    UnexpectedControlMessage(&'static str),

    #[error("protocol version mismatch: host={host}, client={client}")]
    ProtocolVersionMismatch { host: u8, client: u8 },

    #[error("pairing failed: {0}")]
    Pairing(String),

    #[error("this device is not paired with the host: {0}")]
    NotPaired(String),
}
