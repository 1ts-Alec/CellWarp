//! Out-of-process PipeWire `DMA-BUF` video capture consumer backed by a strict
//! single-slot mailbox that drops stale unencoded frames immediately.

use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use pipewire as pw;
use pipewire::properties::properties;
use pipewire::spa;
use pipewire::spa::buffer::DataType;
use pipewire::spa::param::format::{MediaSubtype, MediaType};
use pipewire::spa::param::video::{VideoFormat, VideoInfoRaw};
use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
use pipewire::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, Rectangle, SpaTypes};
use tracing::{debug, error, info, warn};

use crate::capture::mailbox::SingleSlotMailbox;
use crate::capture::{DmaBufFrame, DmaBufPlane};

// Linux DRM fourcc constants (matching `<drm_fourcc.h>`).
const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");
const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
const DRM_FORMAT_NV12: u32 = u32::from_le_bytes(*b"NV12");
const DRM_FORMAT_P010: u32 = u32::from_le_bytes(*b"P010");
const DRM_FORMAT_MOD_INVALID: i64 = 0x00ff_ffff_ffff_ffffu64 as i64;
const DRM_FORMAT_MOD_LINEAR: i64 = 0;

enum PwControlMsg {
    ReturnBuffer(usize),
    Quit,
}

struct StreamUserData {
    format: VideoInfoRaw,
    has_format: bool,
    mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>,
    return_tx: pw::channel::Sender<PwControlMsg>,
}

fn spa_format_to_drm_fourcc(fmt: VideoFormat) -> Option<u32> {
    if fmt == VideoFormat::BGRx {
        Some(DRM_FORMAT_XRGB8888)
    } else if fmt == VideoFormat::BGRA {
        Some(DRM_FORMAT_ARGB8888)
    } else if fmt == VideoFormat::RGBx {
        Some(DRM_FORMAT_XBGR8888)
    } else if fmt == VideoFormat::RGBA {
        Some(DRM_FORMAT_ABGR8888)
    } else if fmt == VideoFormat::NV12 {
        Some(DRM_FORMAT_NV12)
    } else if fmt == VideoFormat::P010_10LE {
        Some(DRM_FORMAT_P010)
    } else {
        None
    }
}

fn dup_fd_cloexec(raw_fd: RawFd) -> Option<OwnedFd> {
    if raw_fd < 0 {
        return None;
    }
    let dup = unsafe { libc::fcntl(raw_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        None
    } else {
        Some(unsafe { OwnedFd::from_raw_fd(dup) })
    }
}

fn serialize_pod(obj: Object) -> Vec<u8> {
    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
        .expect("SPA pod serialization cannot fail")
        .0
        .into_inner()
}

fn build_format_pod(with_modifier: bool, target_fps: u16) -> Vec<u8> {
    let mut properties = vec![
        Property {
            key: spa::param::format::FormatProperties::MediaType.as_raw(),
            flags: PropertyFlags::empty(),
            value: Value::Id(Id(MediaType::Video.as_raw())),
        },
        Property {
            key: spa::param::format::FormatProperties::MediaSubtype.as_raw(),
            flags: PropertyFlags::empty(),
            value: Value::Id(Id(MediaSubtype::Raw.as_raw())),
        },
        Property {
            key: spa::param::format::FormatProperties::VideoFormat.as_raw(),
            flags: PropertyFlags::empty(),
            value: Value::Choice(ChoiceValue::Id(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: Id(VideoFormat::BGRx.as_raw()),
                    alternatives: vec![
                        Id(VideoFormat::BGRx.as_raw()),
                        Id(VideoFormat::BGRA.as_raw()),
                        Id(VideoFormat::RGBx.as_raw()),
                        Id(VideoFormat::RGBA.as_raw()),
                        Id(VideoFormat::NV12.as_raw()),
                        Id(VideoFormat::P010_10LE.as_raw()),
                    ],
                },
            ))),
        },
        Property {
            key: spa::param::format::FormatProperties::VideoSize.as_raw(),
            flags: PropertyFlags::empty(),
            value: Value::Choice(ChoiceValue::Rectangle(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Rectangle {
                        width: 1920,
                        height: 1080,
                    },
                    min: Rectangle {
                        width: 128,
                        height: 128,
                    },
                    max: Rectangle {
                        width: 7680,
                        height: 4320,
                    },
                },
            ))),
        },
        Property {
            key: spa::param::format::FormatProperties::VideoFramerate.as_raw(),
            flags: PropertyFlags::empty(),
            value: Value::Choice(ChoiceValue::Fraction(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Fraction {
                        num: u32::from(target_fps),
                        denom: 1,
                    },
                    min: Fraction { num: 0, denom: 1 },
                    max: Fraction { num: 240, denom: 1 },
                },
            ))),
        },
    ];

    if with_modifier {
        properties.push(Property {
            key: spa::param::format::FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
            value: Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: DRM_FORMAT_MOD_LINEAR,
                    alternatives: vec![DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_MOD_INVALID],
                },
            ))),
        });
    }

    serialize_pod(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties,
    })
}

fn build_dmabuf_buffers_pod() -> Vec<u8> {
    serialize_pod(Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![
            Property {
                key: spa::sys::SPA_PARAM_BUFFERS_buffers,
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: 4,
                        min: 2,
                        max: 8,
                    },
                ))),
            },
            Property {
                key: spa::sys::SPA_PARAM_BUFFERS_dataType,
                flags: PropertyFlags::empty(),
                value: Value::Int(1 << spa::sys::SPA_DATA_DmaBuf),
            },
        ],
    })
}

/// Active PipeWire `DMA-BUF` stream capture worker pushing zero-copy frames into
/// a [`SingleSlotMailbox`].
pub struct PipeWireCapture {
    ctrl_tx: pw::channel::Sender<PwControlMsg>,
    thread: Option<JoinHandle<()>>,
}

impl PipeWireCapture {
    /// Start capturing from PipeWire node `node_id`.
    ///
    /// If `pw_fd` is `Some`, connects via the portal's restricted PipeWire remote fd;
    /// otherwise connects directly to the user's default PipeWire daemon (for `--pw-node-id`).
    pub fn start(
        pw_fd: Option<OwnedFd>,
        node_id: u32,
        target_fps: u16,
        mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>,
    ) -> anyhow::Result<Self> {
        pw::init();

        let (ctrl_tx, ctrl_rx) = pw::channel::channel::<PwControlMsg>();
        let thread_tx = ctrl_tx.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let thread = thread::Builder::new()
            .name("cellwarp-pw-capture".to_string())
            .spawn(move || {
                if let Err(e) = run_pw_loop(pw_fd, node_id, target_fps, mailbox, thread_tx, ctrl_rx, &ready_tx) {
                    error!("PipeWire capture loop error: {e:#}");
                    let _ = ready_tx.send(Err(e.to_string()));
                }
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                ctrl_tx,
                thread: Some(thread),
            }),
            Ok(Err(msg)) => {
                let _ = thread.join();
                anyhow::bail!("failed starting PipeWire capture: {msg}");
            }
            Err(_) => {
                let _ = thread.join();
                anyhow::bail!("PipeWire capture thread terminated before signaling readiness");
            }
        }
    }
}

impl Drop for PipeWireCapture {
    fn drop(&mut self) {
        let _ = self.ctrl_tx.send(PwControlMsg::Quit);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_pw_loop(
    pw_fd: Option<OwnedFd>,
    node_id: u32,
    target_fps: u16,
    mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>,
    ctrl_tx: pw::channel::Sender<PwControlMsg>,
    ctrl_rx: pw::channel::Receiver<PwControlMsg>,
    ready_tx: &std::sync::mpsc::SyncSender<Result<(), String>>,
) -> anyhow::Result<()> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = match pw_fd {
        Some(fd) => context.connect_fd_rc(fd, None)?,
        None => context.connect_rc(None)?,
    };

    let stream = RcStreamHolder::new(core, node_id, target_fps, mailbox, ctrl_tx)?;

    let mainloop_weak = mainloop.downgrade();
    let stream_weak = stream.stream.downgrade();
    let _attached = ctrl_rx.attach(mainloop.loop_(), move |msg| match msg {
        PwControlMsg::ReturnBuffer(raw_addr) => {
            if let Some(s) = stream_weak.upgrade() {
                let raw_ptr = raw_addr as *mut pw::sys::pw_buffer;
                unsafe {
                    s.queue_raw_buffer(raw_ptr);
                }
            }
        }
        PwControlMsg::Quit => {
            if let Some(ml) = mainloop_weak.upgrade() {
                ml.quit();
            }
        }
    });

    let _ = ready_tx.send(Ok(()));
    mainloop.run();
    Ok(())
}

struct RcStreamHolder {
    stream: pw::stream::StreamRc,
    _listener: pw::stream::StreamListener<StreamUserData>,
}

impl RcStreamHolder {
    fn new(
        core: pw::core::CoreRc,
        node_id: u32,
        target_fps: u16,
        mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>,
        return_tx: pw::channel::Sender<PwControlMsg>,
    ) -> anyhow::Result<Self> {
        let stream = pw::stream::StreamRc::new(
            core,
            "cellwarp-capture",
            properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
            },
        )?;

        let user_data = StreamUserData {
            format: VideoInfoRaw::default(),
            has_format: false,
            mailbox,
            return_tx,
        };

        let listener = stream
            .add_local_listener_with_user_data(user_data)
            .state_changed(|_, _, old, new| {
                debug!(?old, ?new, "PipeWire stream state changed");
            })
            .param_changed(|stream, data, id, param| {
                let Some(param) = param else { return };
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                let Ok((media_type, media_subtype)) =
                    spa::param::format_utils::parse_format(param)
                else {
                    return;
                };
                if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                    return;
                }
                if let Err(e) = data.format.parse(param) {
                    warn!("failed parsing PipeWire VideoInfoRaw: {e}");
                    return;
                }
                data.has_format = true;
                let sz = data.format.size();
                info!(
                    width = sz.width,
                    height = sz.height,
                    format = ?data.format.format(),
                    modifier = format_args!("0x{:016x}", data.format.modifier()),
                    "PipeWire negotiated capture format"
                );

                // Strictly request DMA-BUF buffers (zero CPU mmap).
                let buf_pod_bytes = build_dmabuf_buffers_pod();
                if let Some(buf_pod) = Pod::from_bytes(&buf_pod_bytes) {
                    let mut params = [buf_pod];
                    if let Err(e) = stream.update_params(&mut params) {
                        warn!("failed updating PipeWire DMA-BUF buffer params: {e}");
                    }
                }
            })
            .process(|stream, data| {
                // Drain all ready buffers, immediately returning older ones so we only
                // process the newest compositor frame.
                let mut latest_raw: *mut pw::sys::pw_buffer = std::ptr::null_mut();
                loop {
                    let next = unsafe { stream.dequeue_raw_buffer() };
                    if next.is_null() {
                        break;
                    }
                    if !latest_raw.is_null() {
                        unsafe { stream.queue_raw_buffer(latest_raw) };
                    }
                    latest_raw = next;
                }

                if latest_raw.is_null() {
                    return;
                }
                if !data.has_format {
                    unsafe { stream.queue_raw_buffer(latest_raw) };
                    return;
                }

                let Some(drm_fourcc) = spa_format_to_drm_fourcc(data.format.format()) else {
                    warn!(fmt = ?data.format.format(), "unsupported PipeWire video format");
                    unsafe { stream.queue_raw_buffer(latest_raw) };
                    return;
                };

                let spa_buf = unsafe { (*latest_raw).buffer };
                if spa_buf.is_null() || unsafe { (*spa_buf).n_datas == 0 || (*spa_buf).datas.is_null() } {
                    unsafe { stream.queue_raw_buffer(latest_raw) };
                    return;
                }

                let spa_datas = unsafe {
                    std::slice::from_raw_parts_mut(
                        (*spa_buf).datas as *mut spa::buffer::Data,
                        usize::try_from((*spa_buf).n_datas).unwrap_or(0),
                    )
                };

                if spa_datas[0].type_() != DataType::DmaBuf {
                    warn!(data_type = ?spa_datas[0].type_(), "refusing non-DMA-BUF PipeWire buffer (zero-copy required)");
                    unsafe { stream.queue_raw_buffer(latest_raw) };
                    return;
                }

                let mut planes = Vec::with_capacity(spa_datas.len());
                for d in spa_datas.iter() {
                    let raw_fd = d.as_raw().fd as RawFd;
                    let Some(fd) = dup_fd_cloexec(raw_fd) else {
                        warn!("failed dup'ing DMA-BUF fd from PipeWire buffer");
                        unsafe { stream.queue_raw_buffer(latest_raw) };
                        return;
                    };
                    let chunk = d.chunk();
                    planes.push(DmaBufPlane {
                        fd,
                        offset: chunk.offset(),
                        stride: chunk.stride().max(0) as u32,
                        size: chunk.size(),
                    });
                }

                let raw_addr = latest_raw as usize;
                let tx = data.return_tx.clone();
                let release_cb = Box::new(move || {
                    let _ = tx.send(PwControlMsg::ReturnBuffer(raw_addr));
                });

                let sz = data.format.size();
                let frame = DmaBufFrame::new(
                    sz.width,
                    sz.height,
                    drm_fourcc,
                    data.format.modifier(),
                    planes,
                    Instant::now(),
                    Some(release_cb),
                );
                data.mailbox.publish(frame);
            })
            .register()?;

        let pod_with_mod = build_format_pod(true, target_fps);
        let pod_no_mod = build_format_pod(false, target_fps);
        let mut params = [
            Pod::from_bytes(&pod_with_mod).expect("valid pod"),
            Pod::from_bytes(&pod_no_mod).expect("valid pod"),
        ];

        // NOTE: Do NOT set StreamFlags::MAP_BUFFERS — keep DMA-BUF strictly in GPU VRAM.
        stream.connect(
            Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT,
            &mut params,
        )?;

        Ok(Self {
            stream,
            _listener: listener,
        })
    }
}
