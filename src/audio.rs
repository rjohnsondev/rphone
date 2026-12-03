//! PulseAudio I/O: device enumeration, the call audio bridge, and the
//! ringer / ringback tone generator.
//!
//! Each PulseAudio stream lives on its own OS thread using the blocking
//! "simple" API; the blocking reads/writes give us real-time pacing.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;

use anyhow::{Result, anyhow, bail};
use libpulse_binding as pulse;
use libpulse_simple_binding::Simple;
use pulse::callbacks::ListResult;
use pulse::context::{Context, FlagSet, State as CtxState};
use pulse::def::BufferAttr;
use pulse::mainloop::standard::{IterateResult, Mainloop};
use pulse::operation::State as OpState;
use pulse::sample::{Format, Spec};
use pulse::stream::Direction;
use rvoip_sip::{EndpointAudioFrame, EndpointCall};
use tokio::sync::mpsc;

use crate::config::DeviceSel;

const APP_NAME: &str = "rphone";
/// Microphone, ringer and default playback rate: wideband 16 kHz.
const CALL_RATE: u32 = 16_000;
const FRAME_SAMPLES: usize = (CALL_RATE / 50) as usize; // 20 ms

pub type Reporter = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct Device {
    pub index: u32,
    pub name: String,
    pub description: String,
}

/// Enumerate PulseAudio sinks (playback) and sources (capture).
pub fn list_devices() -> Result<(Vec<Device>, Vec<Device>)> {
    let mut mainloop = Mainloop::new().ok_or_else(|| anyhow!("cannot create PulseAudio mainloop"))?;
    let mut context = Context::new(&mainloop, APP_NAME)
        .ok_or_else(|| anyhow!("cannot create PulseAudio context"))?;
    context
        .connect(None, FlagSet::NOFLAGS, None)
        .map_err(|e| anyhow!("cannot connect to PulseAudio: {e}"))?;
    loop {
        iterate(&mut mainloop)?;
        match context.get_state() {
            CtxState::Ready => break,
            CtxState::Failed | CtxState::Terminated => bail!("PulseAudio connection failed"),
            _ => {}
        }
    }

    let sinks = Rc::new(RefCell::new(Vec::new()));
    let sources = Rc::new(RefCell::new(Vec::new()));
    let introspect = context.introspect();
    let s = sinks.clone();
    let op_sinks = introspect.get_sink_info_list(move |item| {
        if let ListResult::Item(info) = item {
            s.borrow_mut().push(Device {
                index: info.index,
                name: info.name.as_deref().unwrap_or_default().to_string(),
                description: info.description.as_deref().unwrap_or_default().to_string(),
            });
        }
    });
    let s = sources.clone();
    let op_sources = introspect.get_source_info_list(move |item| {
        if let ListResult::Item(info) = item {
            s.borrow_mut().push(Device {
                index: info.index,
                name: info.name.as_deref().unwrap_or_default().to_string(),
                description: info.description.as_deref().unwrap_or_default().to_string(),
            });
        }
    });
    while op_sinks.get_state() == OpState::Running || op_sources.get_state() == OpState::Running {
        iterate(&mut mainloop)?;
    }
    context.disconnect();
    let sinks = sinks.borrow().clone();
    let sources = sources.borrow().clone();
    Ok((sinks, sources))
}

fn iterate(mainloop: &mut Mainloop) -> Result<()> {
    match mainloop.iterate(true) {
        IterateResult::Success(_) => Ok(()),
        IterateResult::Quit(_) => bail!("PulseAudio mainloop quit"),
        IterateResult::Err(e) => bail!("PulseAudio mainloop error: {e}"),
    }
}

pub fn print_devices() -> Result<()> {
    let (sinks, sources) = list_devices()?;
    println!("Playback devices (playback-dev):");
    for d in &sinks {
        println!("  {:>3}  {}  ({})", d.index, d.name, d.description);
    }
    println!("\nCapture devices (capture-dev):");
    for d in sources.iter().filter(|d| !d.name.ends_with(".monitor")) {
        println!("  {:>3}  {}  ({})", d.index, d.name, d.description);
    }
    println!("\nUse the index or the name in config.toml; omit or use -1 for the default device.");
    Ok(())
}

/// Resolve a configured selector to a PulseAudio device name (`None` = default).
pub fn resolve_device(sel: Option<&DeviceSel>, playback: bool) -> Result<Option<String>> {
    match sel {
        None => Ok(None),
        Some(DeviceSel::Index(i)) if *i < 0 => Ok(None),
        Some(DeviceSel::Name(name)) if name.is_empty() || name == "default" => Ok(None),
        Some(DeviceSel::Name(name)) => Ok(Some(name.clone())),
        Some(DeviceSel::Index(i)) => {
            let (sinks, sources) = list_devices()?;
            let list = if playback { sinks } else { sources };
            list.into_iter()
                .find(|d| i64::from(d.index) == *i)
                .map(|d| Some(d.name))
                .ok_or_else(|| {
                    anyhow!(
                        "no PulseAudio {} with index {i} (see `rphone --list-devices`)",
                        if playback { "sink" } else { "source" }
                    )
                })
        }
    }
}

fn open(
    direction: Direction,
    device: Option<&str>,
    stream_name: &str,
    rate: u32,
    channels: u8,
    latency_ms: u32,
) -> Result<Simple> {
    let spec = Spec { format: Format::S16NE, channels, rate };
    if !spec.is_valid() {
        bail!("invalid sample spec {rate} Hz x{channels}");
    }
    let bytes = (rate * u32::from(channels) * 2 * latency_ms / 1000).max(320);
    let attr = match direction {
        Direction::Record => BufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: bytes,
        },
        _ => BufferAttr {
            maxlength: u32::MAX,
            tlength: bytes,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: u32::MAX,
        },
    };
    Simple::new(None, APP_NAME, direction, device, stream_name, &spec, None, Some(&attr))
        .map_err(|e| anyhow!("PulseAudio {stream_name} ({}): {e}", device.unwrap_or("default")))
}

async fn negotiated_format(call: &EndpointCall) -> Option<(u32, u8)> {
    let media = call.as_session_handle().negotiated_media().await.ok().flatten()?;
    (media.clock_rate > 0).then_some((media.clock_rate, media.channels.max(1)))
}

/// Streaming mono resampler for 20 ms frames: linear interpolation with a
/// half-band smoothing filter when downsampling. Keeps one sample of history
/// so frame boundaries stay continuous; output is always `to / 50` samples
/// per 20 ms input frame.
pub struct Resampler {
    from: u32,
    to: u32,
    /// Last two (filtered) input samples of the previous frame.
    history: [f32; 2],
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self { from, to, history: [0.0; 2] }
    }

    pub fn process(&mut self, input: &[i16]) -> Vec<i16> {
        if self.from == self.to || input.is_empty() {
            return input.to_vec();
        }
        // Prepend history: x[0], x[1] are the previous frame's last samples.
        let mut x: Vec<f32> = Vec::with_capacity(input.len() + 2);
        x.extend_from_slice(&self.history);
        x.extend(input.iter().map(|&s| f32::from(s)));
        if self.to < self.from {
            // [1 2 1]/4 low-pass to tame aliasing before decimation.
            let raw = x.clone();
            for i in 1..raw.len() - 1 {
                x[i] = 0.25 * raw[i - 1] + 0.5 * raw[i] + 0.25 * raw[i + 1];
            }
        }
        let n = input.len();
        let out_len = (n as u64 * u64::from(self.to) / u64::from(self.from)) as usize;
        let step = self.from as f64 / self.to as f64;
        let out = (0..out_len)
            .map(|i| {
                // One-sample delay keeps the filter and interpolation causal.
                let pos = 1.0 + i as f64 * step;
                let idx = pos.floor() as usize;
                let frac = (pos - idx as f64) as f32;
                let a = x[idx];
                let b = x[(idx + 1).min(x.len() - 1)];
                (a + (b - a) * frac).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16
            })
            .collect();
        // Raw (unfiltered) tail becomes the next frame's history.
        self.history = [f32::from(input[n.saturating_sub(2)]), f32::from(input[n - 1])];
        out
    }
}

fn to_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_ne_bytes()).collect()
}

/// Live media counters for the UI's call-link animation: frames actually
/// handed to / received from rvoip, and the loudest frame (RMS) since the UI
/// last looked.
#[derive(Debug, Default)]
pub struct WireStats {
    pub tx_frames: AtomicU64,
    pub rx_frames: AtomicU64,
    tx_peak: AtomicU32,
    rx_peak: AtomicU32,
}

impl WireStats {
    /// A frame of microphone audio was handed to rvoip.
    pub fn record_tx(&self, samples: &[i16]) {
        self.tx_frames.fetch_add(1, Ordering::Relaxed);
        self.tx_peak.fetch_max(rms(samples), Ordering::Relaxed);
    }

    /// A frame of far-end audio arrived from rvoip.
    pub fn record_rx(&self, samples: &[i16]) {
        self.rx_frames.fetch_add(1, Ordering::Relaxed);
        self.rx_peak.fetch_max(rms(samples), Ordering::Relaxed);
    }

    /// Loudest outbound frame RMS since the previous call (then resets).
    pub fn take_tx_peak(&self) -> u32 {
        self.tx_peak.swap(0, Ordering::Relaxed)
    }

    pub fn take_rx_peak(&self) -> u32 {
        self.rx_peak.swap(0, Ordering::Relaxed)
    }
}

fn rms(samples: &[i16]) -> u32 {
    if samples.is_empty() {
        return 0;
    }
    let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum / samples.len() as f64).sqrt() as u32
}

/// Bidirectional call audio between an rvoip call and PulseAudio.
/// Dropping it stops both directions.
pub struct CallAudio {
    pub stats: Arc<WireStats>,
    stop: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    threads: Vec<JoinHandle<()>>,
}

impl CallAudio {
    pub async fn start(
        call: &EndpointCall,
        capture: Option<String>,
        playback: Option<String>,
        muted: Arc<AtomicBool>,
        recorder: Option<crate::recorder::Recorder>,
        report: Reporter,
    ) -> Result<Self> {
        let audio = call.audio().await?;
        let (sender, mut receiver) = audio.split();
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(WireStats::default());
        let mut threads = Vec::new();
        let mut tasks = Vec::new();

        // Microphone -> call.
        let (mic_tx, mut mic_rx) = mpsc::unbounded_channel::<Vec<i16>>();
        {
            let stop = stop.clone();
            let report = report.clone();
            threads.push(std::thread::Builder::new().name("rphone-capture".into()).spawn(
                move || {
                    let simple = match open(Direction::Record, capture.as_deref(), "call capture", CALL_RATE, 1, 20) {
                        Ok(s) => s,
                        Err(e) => return report(format!("microphone: {e}")),
                    };
                    let mut buf = vec![0u8; FRAME_SAMPLES * 2];
                    while !stop.load(Ordering::Relaxed) {
                        if let Err(e) = simple.read(&mut buf) {
                            report(format!("microphone read: {e}"));
                            break;
                        }
                        let samples = if muted.load(Ordering::Relaxed) {
                            vec![0i16; FRAME_SAMPLES]
                        } else {
                            buf.chunks_exact(2).map(|c| i16::from_ne_bytes([c[0], c[1]])).collect()
                        };
                        if mic_tx.send(samples).is_err() {
                            break;
                        }
                    }
                },
            )?);
        }
        // rvoip rejects frames whose rate/channels differ from the negotiated
        // codec, so convert the 16 kHz capture to whatever was negotiated
        // (8 kHz G.711, 16 kHz AMR-WB, 48 kHz stereo Opus). Re-check about
        // once a second in case a re-INVITE changes the codec.
        let handle = call.clone();
        let tx_stats = stats.clone();
        let tx_recorder = recorder.clone();
        tasks.push(tokio::spawn(async move {
            let mut format: Option<(u32, u8)> = None;
            let mut resampler = Resampler::new(CALL_RATE, CALL_RATE);
            let mut timestamp = 0u32;
            let mut frames = 0u32;
            while let Some(samples) = mic_rx.recv().await {
                if let Some(r) = tx_recorder.as_ref() {
                    r.local(&samples);
                }
                if format.is_none() || frames % 50 == 0 {
                    let negotiated = negotiated_format(&handle).await;
                    if negotiated.is_some() && negotiated != format {
                        let (rate, _) = negotiated.unwrap_or((CALL_RATE, 1));
                        resampler = Resampler::new(CALL_RATE, rate);
                        format = negotiated;
                    }
                }
                frames = frames.wrapping_add(1);
                let Some((rate, channels)) = format else {
                    continue; // no codec yet (e.g. before the answer's SDP)
                };
                let mono = resampler.process(&samples);
                let per_channel = mono.len() as u32;
                let pcm = if channels > 1 {
                    mono.iter().flat_map(|s| std::iter::repeat_n(*s, channels as usize)).collect()
                } else {
                    mono
                };
                let frame = EndpointAudioFrame::new(pcm, rate, channels, timestamp);
                timestamp = timestamp.wrapping_add(per_channel);
                if sender.send(frame).await.is_err() {
                    break;
                }
                tx_stats.record_tx(&samples);
            }
        }));

        // Call -> speaker.
        let (spk_tx, spk_rx) = std_mpsc::channel::<EndpointAudioFrame>();
        let rx_stats = stats.clone();
        tasks.push(tokio::spawn(async move {
            while let Some(frame) = receiver.recv().await {
                rx_stats.record_rx(&frame.samples);
                if let Some(r) = recorder.as_ref() {
                    r.remote(&frame.samples, frame.sample_rate, frame.channels);
                }
                if spk_tx.send(frame).is_err() {
                    break;
                }
            }
        }));
        {
            let stop = stop.clone();
            threads.push(std::thread::Builder::new().name("rphone-playback".into()).spawn(
                move || playback_loop(spk_rx, playback, stop, report),
            )?);
        }

        Ok(Self { stats, stop, tasks, threads })
    }
}

fn playback_loop(
    rx: std_mpsc::Receiver<EndpointAudioFrame>,
    device: Option<String>,
    stop: Arc<AtomicBool>,
    report: Reporter,
) {
    let mut stream: Option<(Simple, u32, u8)> = None;
    let mut failed = false;
    while !stop.load(Ordering::Relaxed) {
        let frame = match rx.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(frame) => frame,
            Err(std_mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // Keep latency bounded: if frames piled up, skip to the newest two.
        let mut frames: Vec<EndpointAudioFrame> = std::iter::once(frame).chain(rx.try_iter()).collect();
        if frames.len() > 4 {
            frames.drain(..frames.len() - 2);
        }
        for frame in frames {
            let channels = frame.channels.max(1);
            let rate = if frame.sample_rate == 0 { CALL_RATE } else { frame.sample_rate };
            if stream.as_ref().is_none_or(|(_, r, c)| *r != rate || *c != channels) {
                if failed {
                    continue;
                }
                match open(Direction::Playback, device.as_deref(), "call playback", rate, channels, 60) {
                    Ok(s) => stream = Some((s, rate, channels)),
                    Err(e) => {
                        report(format!("speaker: {e}"));
                        failed = true;
                        continue;
                    }
                }
            }
            if let Some((s, _, _)) = stream.as_ref()
                && let Err(e) = s.write(&to_bytes(&frame.samples))
            {
                report(format!("speaker write: {e}"));
                stream = None;
            }
        }
    }
}

impl Drop for CallAudio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for task in &self.tasks {
            task.abort();
        }
        // Threads exit on their own after their next read/write; don't block.
        self.threads.clear();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToneKind {
    /// Incoming call ringer.
    Ring,
    /// Local ringback while an outgoing call is alerting.
    Ringback,
}

/// Plays a cadenced dual-frequency tone until dropped.
pub struct TonePlayer {
    stop: Arc<AtomicBool>,
}

impl TonePlayer {
    pub fn start(kind: ToneKind, device: Option<String>, report: Reporter) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let _ = std::thread::Builder::new().name("rphone-tone".into()).spawn(move || {
            let rate = CALL_RATE;
            let simple = match open(Direction::Playback, device.as_deref(), "ringer", rate, 1, 60) {
                Ok(s) => s,
                Err(e) => return report(format!("ringer: {e}")),
            };
            // 400 Hz + 450 Hz, 0.4 s on / 0.2 s off / 0.4 s on / 2.0 s off.
            let (amp, cadence): (f32, &[(bool, u32)]) = match kind {
                ToneKind::Ring => (0.45, &[(true, 400), (false, 200), (true, 400), (false, 2000)]),
                ToneKind::Ringback => (0.12, &[(true, 400), (false, 200), (true, 400), (false, 2000)]),
            };
            let chunk = (rate / 50) as usize; // 20 ms
            let mut n: u64 = 0;
            'outer: loop {
                for &(on, ms) in cadence {
                    let chunks = ms / 20;
                    for _ in 0..chunks {
                        if flag.load(Ordering::Relaxed) {
                            break 'outer;
                        }
                        let samples: Vec<i16> = (0..chunk)
                            .map(|_| {
                                let t = n as f32 / rate as f32;
                                n += 1;
                                if !on {
                                    return 0;
                                }
                                let v = (2.0 * std::f32::consts::PI * 400.0 * t).sin()
                                    + (2.0 * std::f32::consts::PI * 450.0 * t).sin();
                                (v * 0.5 * amp * i16::MAX as f32) as i16
                            })
                            .collect();
                        if simple.write(&to_bytes(&samples)).is_err() {
                            break 'outer;
                        }
                    }
                }
            }
            let _ = simple.flush();
        });
        Self { stop }
    }
}

impl Drop for TonePlayer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::Resampler;

    fn tone(rate: u32, hz: f32, n: usize, start: usize) -> Vec<i16> {
        (start..start + n)
            .map(|i| ((2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin() * 10_000.0) as i16)
            .collect()
    }

    #[test]
    fn frame_sizes_match_target_rate() {
        for (to, len) in [(8_000, 160), (16_000, 320), (48_000, 960)] {
            let mut r = Resampler::new(16_000, to);
            assert_eq!(r.process(&tone(16_000, 440.0, 320, 0)).len(), len, "to {to}");
        }
    }

    #[test]
    fn downsampled_tone_keeps_its_level() {
        let mut r = Resampler::new(16_000, 8_000);
        let mut peak = 0i16;
        for f in 0..10 {
            let out = r.process(&tone(16_000, 1_000.0, 320, f * 320));
            if f > 0 {
                peak = peak.max(out.iter().map(|s| s.abs()).max().unwrap());
            }
        }
        // 1 kHz is well inside the 4 kHz passband: expect most of the amplitude.
        assert!(peak > 8_000, "peak {peak}");
    }
}
