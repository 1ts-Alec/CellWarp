//! Isolated PipeWire virtual `Audio/Sink` (`cellwarp-audio-sink`) capturing
//! game audio without hijacking or modifying the host desktop's default sink.

use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};

use pipewire as pw;
use pipewire::properties::properties;
use pipewire::spa;
use pipewire::spa::param::audio::{AudioFormat, AudioInfoRaw, AudioInfoRawFlags};
use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::pod::{Object, Pod, Property, Value};
use pipewire::spa::utils::{Direction, SpaTypes};
use tracing::{debug, error, info, warn};

use crate::audio::opus::{OPUS_CHANNELS, OPUS_FRAME_SAMPLES_20MS, OPUS_SAMPLE_RATE_HZ};

enum PwAudioMsg {
    Quit,
}

struct AudioStreamState {
    info: AudioInfoRaw,
    has_format: bool,
    scratch_f32: Vec<f32>,
    tx: SyncSender<Vec<f32>>,
}

/// PipeWire virtual sink receiving interleaved 48 kHz stereo `F32LE` audio chunks
/// sized cleanly to 20 ms (`960 * 2` samples).
pub struct PipeWireAudioSink {
    ctrl_tx: pw::channel::Sender<PwAudioMsg>,
    thread: Option<JoinHandle<()>>,
}

impl PipeWireAudioSink {
    pub fn start(sink_name: &str) -> anyhow::Result<(Self, Receiver<Vec<f32>>)> {
        pw::init();

        let (pcm_tx, pcm_rx) = mpsc::sync_channel::<Vec<f32>>(6);
        let (ctrl_tx, ctrl_rx) = pw::channel::channel::<PwAudioMsg>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let name = sink_name.to_string();

        let thread = thread::Builder::new()
            .name("cellwarp-pw-audio".to_string())
            .spawn(move || {
                if let Err(e) = run_pw_audio_loop(&name, pcm_tx, ctrl_rx, &ready_tx) {
                    error!("PipeWire virtual audio sink error: {e:#}");
                    let _ = ready_tx.send(Err(e.to_string()));
                }
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok((
                Self {
                    ctrl_tx,
                    thread: Some(thread),
                },
                pcm_rx,
            )),
            Ok(Err(msg)) => {
                let _ = thread.join();
                anyhow::bail!("failed starting PipeWire virtual sink: {msg}");
            }
            Err(_) => {
                let _ = thread.join();
                anyhow::bail!("PipeWire virtual audio thread stopped before ready");
            }
        }
    }
}

impl Drop for PipeWireAudioSink {
    fn drop(&mut self) {
        let _ = self.ctrl_tx.send(PwAudioMsg::Quit);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn serialize_audio_format_pod() -> Vec<u8> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(OPUS_SAMPLE_RATE_HZ as u32);
    info.set_channels(OPUS_CHANNELS as u32);
    info.set_flags(AudioInfoRawFlags::empty());
    let mut pos = [0u32; spa::param::audio::MAX_CHANNELS];
    pos[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    pos[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(pos);

    let props: Vec<Property> = info.into();
    PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(Object {
            type_: SpaTypes::ObjectParamFormat.as_raw(),
            id: spa::param::ParamType::EnumFormat.as_raw(),
            properties: props,
        }),
    )
    .expect("audio SPA pod serialization cannot fail")
    .0
    .into_inner()
}

fn run_pw_audio_loop(
    sink_name: &str,
    pcm_tx: SyncSender<Vec<f32>>,
    ctrl_rx: pw::channel::Receiver<PwAudioMsg>,
    ready_tx: &mpsc::SyncSender<Result<(), String>>,
) -> anyhow::Result<()> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;

    // Register an isolated virtual sink scheduled by PipeWire's dummy driver even when unlinked,
    // with `priority.session = 0` so KDE/WirePlumber never steals desktop default speakers.
    let stream = pw::stream::StreamRc::new(
        core,
        sink_name,
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Duplex",
            *pw::keys::MEDIA_ROLE => "Game",
            *pw::keys::MEDIA_CLASS => "Audio/Sink",
            *pw::keys::NODE_NAME => sink_name,
            *pw::keys::NODE_DESCRIPTION => "CellWarp Isolated Virtual Audio",
            *pw::keys::NODE_VIRTUAL => "true",
            *pw::keys::NODE_ALWAYS_PROCESS => "true",
            *pw::keys::NODE_LOCK_QUANTUM => "true",
            *pw::keys::NODE_FORCE_RATE => "48000",
            *pw::keys::NODE_RATE => "1/48000",
            *pw::keys::NODE_LATENCY => "960/48000",
            *pw::keys::AUDIO_RATE => "48000",
            *pw::keys::AUDIO_CHANNELS => "2",
            *pw::keys::PRIORITY_SESSION => "0",
        },
    )?;

    let frame_floats = OPUS_FRAME_SAMPLES_20MS * (OPUS_CHANNELS as usize);
    let user_data = AudioStreamState {
        info: AudioInfoRaw::new(),
        has_format: false,
        scratch_f32: Vec::with_capacity(frame_floats * 2),
        tx: pcm_tx,
    };

    let _listener = stream
        .add_local_listener_with_user_data(user_data)
        .state_changed(|_, _, old, new| {
            debug!(?old, ?new, "PipeWire virtual sink state changed");
        })
        .param_changed(|_, data, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            if let Err(e) = data.info.parse(param) {
                warn!("failed parsing PipeWire AudioInfoRaw: {e}");
                return;
            }
            data.has_format = true;
            info!(
                rate = data.info.rate(),
                channels = data.info.channels(),
                format = ?data.info.format(),
                "PipeWire virtual audio sink format active (use PIPEWIRE_NODE=cellwarp-audio-sink)"
            );
        })
        .process(move |stream, data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            if !data.has_format {
                return;
            }
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let chunk = datas[0].chunk();
            let offset = chunk.offset() as usize;
            let valid_bytes = chunk.size() as usize;
            let Some(raw) = datas[0].data() else {
                return;
            };
            let start = offset.min(raw.len());
            let byte_len = valid_bytes.min(raw.len() - start);
            let float_cnt = byte_len / std::mem::size_of::<f32>();
            if float_cnt == 0 {
                return;
            }
            for chunk in raw[start..start + float_cnt * 4].chunks_exact(4) {
                data.scratch_f32
                    .push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            }

            while data.scratch_f32.len() >= frame_floats {
                let frame: Vec<f32> = data.scratch_f32.drain(..frame_floats).collect();
                match data.tx.try_send(frame) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        // Prefer freshness on real-time cellular audio.
                    }
                    Err(TrySendError::Disconnected(_)) => break,
                }
            }
        })
        .register()?;

    let format_pod_bytes = serialize_audio_format_pod();
    let mut params = [Pod::from_bytes(&format_pod_bytes).expect("valid audio pod")];
    stream.connect(
        Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    let mainloop_weak = mainloop.downgrade();
    let _attached = ctrl_rx.attach(mainloop.loop_(), move |msg| match msg {
        PwAudioMsg::Quit => {
            if let Some(ml) = mainloop_weak.upgrade() {
                ml.quit();
            }
        }
    });

    let _ = ready_tx.send(Ok(()));
    mainloop.run();
    Ok(())
}
