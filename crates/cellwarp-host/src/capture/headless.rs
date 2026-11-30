//! Adapter from the headless compositor's frame sink to the host's single-slot
//! capture mailbox.
//!
//! The compositor renders straight into exportable `DRM_FORMAT_XRGB8888` /
//! `DRM_FORMAT_MOD_LINEAR` GBM buffers and hands over duplicated DMA-BUF
//! descriptors. This adapter only re-wraps them as [`DmaBufFrame`], preserving
//! the release callback so the buffer returns to the compositor swapchain as
//! soon as the encoder is done with it. No pixel ever touches the CPU.

use std::sync::Arc;

use cellwarp_session::{FrameSink, OutputFrame};

use crate::capture::mailbox::SingleSlotMailbox;
use crate::capture::{DmaBufFrame, DmaBufPlane};

/// Publishes compositor frames into the host's single-slot capture mailbox.
pub struct MailboxFrameSink {
    mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>,
}

impl MailboxFrameSink {
    /// Wrap a capture mailbox.
    pub fn new(mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>) -> Self {
        Self { mailbox }
    }
}

impl FrameSink for MailboxFrameSink {
    fn submit(&self, frame: OutputFrame) -> bool {
        let (width, height, fourcc, modifier, planes, capture_time, capture_mono_us, render_duration, release) =
            frame.into_host_frame_with_timing();
        let planes = planes
            .into_iter()
            .map(|plane| DmaBufPlane {
                fd: plane.fd,
                offset: plane.offset,
                stride: plane.stride,
                size: plane.size,
            })
            .collect();
        let frame = DmaBufFrame::new(
            width,
            height,
            fourcc,
            modifier,
            planes,
            capture_time,
            release,
        )
        .with_timing(capture_mono_us, render_duration);
        // `publish` replaces (and thus drops) any stale frame, which returns its
        // swapchain slot immediately: bounded queues of size 1, drop-only.
        self.mailbox.publish(frame);
        true
    }
}

/// Where the compositor publishes its rendered frames.
#[derive(Clone)]
pub struct HeadlessCaptureSink {
    inner: Arc<MailboxFrameSink>,
}

impl HeadlessCaptureSink {
    pub fn new(mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>) -> Self {
        Self {
            inner: Arc::new(MailboxFrameSink::new(mailbox)),
        }
    }

    pub fn as_frame_sink(&self) -> Arc<dyn FrameSink> {
        self.inner.clone()
    }
}
