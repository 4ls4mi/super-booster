//! Soundboard: mixes the microphone with sound clips and sends the result to a
//! playback device (the render side of a virtual microphone), so call apps that
//! record from that virtual microphone hear both. Clips can also be monitored
//! on another playback device so the user hears what they trigger.
//!
//! The soundboard runs on its own thread, independent of the boost engine.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::Audio::{
    eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

use crate::wasapi::{device_friendly_name, stereo_float_format, ComGuard, MmcssGuard};

/// Every soundboard stream and decoded clip uses this rate; Windows converts
/// to and from each device's own format.
pub const RATE: u32 = 48_000;
/// Longest clip kept in memory (two minutes of 48 kHz stereo is about 46 MB).
const MAX_CLIP_SECONDS: usize = 120;
/// How far ahead of playback the mix is written: low enough to feel instant.
const TARGET_FRAMES: u32 = RATE / 50; // 20 ms
/// Microphone audio kept waiting before the oldest is dropped to limit delay.
const MAX_MIC_BACKLOG: usize = (RATE / 10) as usize; // 100 ms
/// Output id that adds the sounds to the real microphone through the Super
/// Booster mic effect, instead of playing them on a playback device.
pub const MIC_EFFECT_OUTPUT: &str = "mic-effect";

// ----- Clips ----------------------------------------------------------------

/// A decoded sound: interleaved stereo f32 at [`RATE`].
pub struct Clip {
    pub samples: Vec<f32>,
    /// True when the file was longer than the clip limit and was cut.
    pub truncated: bool,
}

impl Clip {
    pub fn seconds(&self) -> f32 {
        self.samples.len() as f32 / 2.0 / RATE as f32
    }
}

/// Decodes WAV, MP3, OGG Vorbis, FLAC, AAC and M4A into a stereo 48 kHz clip.
pub fn decode_file(path: &Path) -> Result<Arc<Clip>, String> {
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
    use symphonia::core::errors::Error;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let file = std::fs::File::open(path).map_err(|e| format!("Could not open the file ({e})"))?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(&hint, stream, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|_| "This file type is not supported. Use WAV, MP3, OGG, FLAC or M4A.".to_string())?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or("The file has no audio track.")?;
    let track_id = track.id;
    let mut source_rate = track.codec_params.sample_rate.unwrap_or(RATE);
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|_| "This audio codec is not supported.".to_string())?;

    let mut left: Vec<f32> = Vec::new();
    let mut right: Vec<f32> = Vec::new();
    let mut truncated = false;
    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(Error::ResetRequired) => break,
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(Error::DecodeError(_)) => continue,
            Err(_) => break,
        };
        let spec = *decoded.spec();
        source_rate = spec.rate;
        let channels = spec.channels.count().max(1);
        let mut buffer = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        buffer.copy_interleaved_ref(decoded);
        for frame in buffer.samples().chunks_exact(channels) {
            let (l, r) = if channels == 1 { (frame[0], frame[0]) } else { (frame[0], frame[1]) };
            left.push(l);
            right.push(r);
        }
        if left.len() > MAX_CLIP_SECONDS * source_rate as usize {
            left.truncate(MAX_CLIP_SECONDS * source_rate as usize);
            right.truncate(left.len());
            truncated = true;
            break;
        }
    }
    if left.is_empty() {
        return Err("The file contains no audio.".into());
    }
    let (left, right) = if source_rate == RATE { (left, right) } else { resample(left, right, source_rate)? };
    let mut samples = Vec::with_capacity(left.len() * 2);
    for (l, r) in left.into_iter().zip(right) {
        samples.push(l);
        samples.push(r);
    }
    Ok(Arc::new(Clip { samples, truncated }))
}

fn resample(left: Vec<f32>, right: Vec<f32>, from: u32) -> Result<(Vec<f32>, Vec<f32>), String> {
    use rubato::{FftFixedIn, Resampler};
    let fail = |_| "Could not convert the sample rate.".to_string();
    let mut resampler = FftFixedIn::<f32>::new(from as usize, RATE as usize, 1024, 2, 2).map_err(fail)?;
    let expected = (left.len() as u64 * RATE as u64 / from as u64) as usize;
    let delay = resampler.output_delay();
    let mut out_l = Vec::with_capacity(expected + delay + 2048);
    let mut out_r = Vec::with_capacity(expected + delay + 2048);
    let mut pos = 0;
    while pos < left.len() {
        let need = resampler.input_frames_next();
        let end = (pos + need).min(left.len());
        let chunk = [&left[pos..end], &right[pos..end]];
        let out = if end - pos == need {
            resampler.process(&chunk, None)
        } else {
            resampler.process_partial(Some(&chunk), None)
        }
        .map_err(|_| "Could not convert the sample rate.".to_string())?;
        out_l.extend_from_slice(&out[0]);
        out_r.extend_from_slice(&out[1]);
        pos = end;
    }
    // Flush what the resampler still holds, then drop its start-up delay.
    while out_l.len() < expected + delay {
        let out = resampler
            .process_partial(None::<&[&[f32]]>, None)
            .map_err(|_| "Could not convert the sample rate.".to_string())?;
        if out[0].is_empty() {
            break;
        }
        out_l.extend_from_slice(&out[0]);
        out_r.extend_from_slice(&out[1]);
    }
    let end = (delay + expected).min(out_l.len());
    let start = delay.min(end);
    Ok((out_l[start..end].to_vec(), out_r[start..end].to_vec()))
}

// ----- Shared state ---------------------------------------------------------

/// Longest crossfade where a looping sound joins its own start.
const LOOP_FADE_MAX: usize = (RATE as usize / 4) * 2; // 250 ms, in samples
/// Fade-out when a sound is stopped, so it never ends with a click.
const STOP_FADE: usize = (RATE as usize / 25) * 2; // 40 ms, in samples
/// Below this level the start and end of a looping sound count as silence.
const SILENCE: f32 = 0.0015;

struct Voice {
    key: u64,
    clip: Arc<Clip>,
    /// Position in samples (not frames) within the clip.
    pos: usize,
    gain: f32,
    looping: bool,
    /// Part of the clip that repeats (silence at either end left out), in samples.
    loop_start: usize,
    loop_end: usize,
    /// Samples over which the end of the loop fades out while its start fades in.
    fade: usize,
    /// Samples left of the stop fade (0: not stopping).
    stopping: usize,
    done: bool,
}

impl Voice {
    fn new(key: u64, clip: Arc<Clip>, gain: f32, looping: bool) -> Self {
        let mut voice = Self {
            key, clip, pos: 0, gain, looping: false, loop_start: 0, loop_end: 0, fade: 0, stopping: 0, done: false,
        };
        voice.set_looping(looping);
        if looping {
            voice.pos = voice.loop_start;
        }
        voice
    }

    fn set_looping(&mut self, on: bool) {
        self.looping = on;
        if !on {
            return;
        }
        let samples = &self.clip.samples;
        let frames = samples.len() / 2;
        let loud = |f: &usize| samples[f * 2].abs().max(samples[f * 2 + 1].abs()) > SILENCE;
        let first = (0..frames).find(loud).unwrap_or(0);
        let last = (0..frames).rev().find(loud).map_or(frames, |f| f + 1);
        let (start, end) = if last > first + 8 { (first * 2, last * 2) } else { (0, frames * 2) };
        // A quarter of the loop at most, and whole frames so left and right stay apart.
        let fade = (LOOP_FADE_MAX.min((end - start) / 4) / 2) * 2;
        (self.loop_start, self.loop_end, self.fade) = (start, end, fade);
        if self.pos >= end {
            self.pos = start;
        }
    }

    fn next_sample(&mut self) -> Option<f32> {
        let samples = &self.clip.samples;
        if !self.looping {
            let s = *samples.get(self.pos)?;
            self.pos += 1;
            return Some(s);
        }
        if self.loop_end <= self.loop_start {
            return None;
        }
        let fade_from = self.loop_end - self.fade;
        let s = if self.fade > 0 && self.pos >= fade_from {
            // Equal-power crossfade: the end fades out while the start fades in.
            let i = self.pos - fade_from;
            let t = (i / 2) as f32 / (self.fade / 2) as f32 * std::f32::consts::FRAC_PI_2;
            samples[self.pos] * t.cos() + samples[self.loop_start + i] * t.sin()
        } else {
            samples[self.pos]
        };
        self.pos += 1;
        if self.pos >= self.loop_end {
            // The start was already heard during the crossfade.
            self.pos = self.loop_start + self.fade;
        }
        Some(s)
    }
}

struct Shared {
    stop: AtomicBool,
    running: AtomicBool,
    starting: AtomicBool,
    voices: Mutex<Vec<Voice>>,
    mic_gain: AtomicU32,
    clip_gain: AtomicU32,
    mic_enabled: AtomicBool,
    monitor: AtomicBool,
    mic_peak: AtomicU32,
    out_peak: AtomicU32,
    status: Mutex<String>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

fn shared() -> &'static Shared {
    static SHARED: OnceLock<Shared> = OnceLock::new();
    SHARED.get_or_init(|| Shared {
        stop: AtomicBool::new(false),
        running: AtomicBool::new(false),
        starting: AtomicBool::new(false),
        voices: Mutex::new(Vec::new()),
        mic_gain: AtomicU32::new(1.0f32.to_bits()),
        clip_gain: AtomicU32::new(1.0f32.to_bits()),
        mic_enabled: AtomicBool::new(true),
        monitor: AtomicBool::new(true),
        mic_peak: AtomicU32::new(0),
        out_peak: AtomicU32::new(0),
        status: Mutex::new("Soundboard off".into()),
        worker: Mutex::new(None),
    })
}

fn load(value: &AtomicU32) -> f32 {
    f32::from_bits(value.load(Ordering::Relaxed))
}

fn set_status(text: &str) {
    if let Ok(mut status) = shared().status.lock() {
        *status = text.to_owned();
    }
}

// ----- Public controls ------------------------------------------------------

/// Starts the soundboard. `output` is the playback device that feeds the
/// virtual microphone. `mic` (optional) is mixed in; `monitor` (optional)
/// plays the clips for the user. All are exact device ids.
pub fn start(mic: Option<String>, output: String, monitor: Option<String>) -> bool {
    stop();
    let s = shared();
    s.stop.store(false, Ordering::Release);
    s.starting.store(true, Ordering::Release);
    set_status("Starting the soundboard…");
    let handle = std::thread::Builder::new()
        .name("sb-soundboard".into())
        .spawn(move || run(mic, output, monitor));
    match handle {
        Ok(handle) => {
            if let Ok(mut worker) = s.worker.lock() {
                *worker = Some(handle);
            }
            true
        }
        Err(_) => {
            s.starting.store(false, Ordering::Release);
            set_status("Could not start the soundboard.");
            false
        }
    }
}

pub fn stop() {
    let s = shared();
    s.stop.store(true, Ordering::Release);
    let handle = s.worker.lock().ok().and_then(|mut w| w.take());
    if let Some(handle) = handle {
        let _ = handle.join();
    }
    stop_all();
    s.running.store(false, Ordering::Release);
    s.starting.store(false, Ordering::Release);
}

pub fn is_running() -> bool {
    shared().running.load(Ordering::Acquire)
}

pub fn is_starting() -> bool {
    shared().starting.load(Ordering::Acquire)
}

pub fn status() -> String {
    shared().status.lock().map(|s| s.clone()).unwrap_or_default()
}

/// Plays a clip. Triggering a sound that is already playing restarts it.
/// A looping clip repeats until stopped, crossfading its end into its start
/// so the repeat cannot be heard.
pub fn play(key: u64, clip: Arc<Clip>, gain: f32, looping: bool) {
    if let Ok(mut voices) = shared().voices.lock() {
        voices.retain(|v| v.key != key);
        voices.push(Voice::new(key, clip, gain, looping));
    }
}

/// Turns looping on or off for a clip that is playing (off: it plays to its end).
pub fn set_looping(key: u64, looping: bool) {
    if let Ok(mut voices) = shared().voices.lock() {
        for voice in voices.iter_mut().filter(|v| v.key == key) {
            voice.set_looping(looping);
        }
    }
}

/// Stops a clip with a short fade-out.
pub fn stop_clip(key: u64) {
    if let Ok(mut voices) = shared().voices.lock() {
        for voice in voices.iter_mut().filter(|v| v.key == key && v.stopping == 0) {
            voice.stopping = STOP_FADE;
        }
    }
}

pub fn stop_all() {
    if let Ok(mut voices) = shared().voices.lock() {
        for voice in voices.iter_mut().filter(|v| v.stopping == 0) {
            voice.stopping = STOP_FADE;
        }
    }
}

/// Keys of the clips playing now (not those fading out after a stop).
pub fn playing() -> Vec<u64> {
    shared()
        .voices
        .lock()
        .map(|v| v.iter().filter(|v| v.stopping == 0).map(|v| v.key).collect())
        .unwrap_or_default()
}

pub fn set_mic_gain(gain: f32) {
    shared().mic_gain.store(gain.clamp(0.0, 4.0).to_bits(), Ordering::Relaxed);
}

pub fn set_clip_gain(gain: f32) {
    shared().clip_gain.store(gain.clamp(0.0, 4.0).to_bits(), Ordering::Relaxed);
}

pub fn set_mic_enabled(on: bool) {
    shared().mic_enabled.store(on, Ordering::Relaxed);
}

pub fn set_monitor(on: bool) {
    shared().monitor.store(on, Ordering::Relaxed);
}

/// (microphone peak, output peak), both 0..1, decaying when quiet.
pub fn peaks() -> (f32, f32) {
    let s = shared();
    (load(&s.mic_peak), load(&s.out_peak))
}

// ----- Audio thread -----------------------------------------------------------

unsafe fn exact_device(enumerator: &IMMDeviceEnumerator, id: &str) -> windows::core::Result<IMMDevice> {
    let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
    let device = enumerator.GetDevice(PCWSTR(wide.as_ptr()))?;
    if device.GetState()? != DEVICE_STATE_ACTIVE {
        return Err(windows::core::Error::new(E_FAIL, "A selected audio device is unavailable"));
    }
    Ok(device)
}

struct Render {
    client: IAudioClient,
    service: IAudioRenderClient,
    frames: u32,
}

unsafe fn open_render(device: &IMMDevice) -> windows::core::Result<Render> {
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
    let format = stereo_float_format(RATE);
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 400_000, 0, &format, None)?;
    let frames = client.GetBufferSize()?;
    let service = client.GetService()?;
    Ok(Render { client, service, frames })
}

impl Render {
    /// Writes up to `samples.len() / 2` frames, as many as fit. Returns frames written.
    unsafe fn write(&self, samples: &[f32]) -> windows::core::Result<usize> {
        let padding = self.client.GetCurrentPadding()?;
        let frames = (samples.len() / 2).min(self.frames.saturating_sub(padding) as usize);
        if frames > 0 {
            let buffer = self.service.GetBuffer(frames as u32)?;
            std::ptr::copy_nonoverlapping(samples.as_ptr(), buffer.cast::<f32>(), frames * 2);
            self.service.ReleaseBuffer(frames as u32, 0)?;
        }
        Ok(frames)
    }
}

/// Feeds the Super Booster mic effect. The effect (inside the Windows audio
/// engine) adds the voice itself, so no microphone is opened here. The mix is
/// paced by how fast the effect reads; with no app recording the microphone it
/// runs on the system clock so sounds still finish (and can be monitored).
unsafe fn run_effect(monitor: Option<String>) -> windows::core::Result<()> {
    use crate::mic_link::{self, Link, EFFECT_TIMEOUT_MS, LEAD_FRAMES, RING_FRAMES};
    use std::time::Instant;

    let s = shared();
    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    let monitor_device = match monitor.as_deref() {
        None => None,
        Some("") => enumerator.GetDefaultAudioEndpoint(eRender, windows::Win32::Media::Audio::eConsole).ok(),
        Some(id) => exact_device(&enumerator, id).ok(),
    };
    let monitor_out = monitor_device.as_ref().and_then(|d| open_render(d).ok());
    if let Some(m) = &monitor_out {
        m.client.Start()?;
    }
    s.running.store(true, Ordering::Release);
    s.starting.store(false, Ordering::Release);

    let mut link: Option<Link> = None;
    let mut last_try: Option<Instant> = None;
    let mut last = Instant::now();
    let mut clock_due = 0.0f64;
    let mut clips: Vec<f32> = Vec::with_capacity(8192);
    let mut shown = "";

    while !s.stop.load(Ordering::Acquire) {
        if link.is_none() && last_try.map_or(true, |t| t.elapsed() > Duration::from_millis(500)) {
            link = Link::open().filter(Link::compatible);
            last_try = Some(Instant::now());
        }
        let now = mic_link::tick();
        let elapsed = last.elapsed().as_secs_f64();
        last = Instant::now();

        let mut paced = None;
        if let Some(l) = &link {
            let h = &l.shared().header;
            h.app_tick.store(now, Ordering::Relaxed);
            let voice = if s.mic_enabled.load(Ordering::Relaxed) { load(&s.mic_gain) } else { 0.0 };
            h.mic_gain.store(voice.to_bits(), Ordering::Relaxed);
            let alive = now.saturating_sub(h.effect_tick.load(Ordering::Relaxed)) < EFFECT_TIMEOUT_MS;
            store_peak(&s.mic_peak, if alive { f32::from_bits(h.mic_peak.swap(0, Ordering::Relaxed)) } else { 0.0 });
            if alive {
                let read = h.read_pos.load(Ordering::Acquire);
                let mut write = h.write_pos.load(Ordering::Acquire);
                if write < read {
                    write = read;
                    h.write_pos.store(write, Ordering::Release);
                }
                let want = (read + LEAD_FRAMES).saturating_sub(write).min(RING_FRAMES / 4);
                paced = Some(want as usize);
            }
        } else {
            s.mic_peak.store(0, Ordering::Relaxed);
        }

        let status = match (&link, paced.is_some()) {
            (None, _) => "Soundboard on — waiting for the mic effect (open Discord or any app that uses your mic)",
            (Some(_), false) => "Soundboard on — no app is recording your microphone right now",
            (Some(_), true) => "Soundboard on — adding sounds to your microphone",
        };
        if status != shown {
            set_status(status);
            shown = status;
        }

        let want = match paced {
            Some(want) => {
                clock_due = 0.0;
                want
            }
            None => {
                clock_due = (clock_due + elapsed * RATE as f64).min(RATE as f64 / 10.0);
                let want = clock_due as usize;
                clock_due -= want as f64;
                want
            }
        };
        if want > 0 {
            clips.resize(want * 2, 0.0);
            mix_clips(&mut clips, load(&s.clip_gain));
            if let Some(l) = &link {
                let shared = l.shared();
                let write = shared.header.write_pos.load(Ordering::Acquire);
                for (i, frame) in clips.chunks_exact(2).enumerate() {
                    shared.write_frame(write + i as u64, frame[0], frame[1]);
                }
                shared.header.write_pos.store(write + want as u64, Ordering::Release);
            }
            for c in clips.iter_mut() {
                *c = soft_clip(*c);
            }
            store_peak(&s.out_peak, peak(&clips));
            if let Some(m) = &monitor_out {
                if !s.monitor.load(Ordering::Relaxed) {
                    clips.fill(0.0);
                }
                let _ = m.write(&clips);
            }
        } else {
            store_peak(&s.out_peak, 0.0);
        }
        std::thread::sleep(Duration::from_millis(4));
    }

    // Hand the microphone back at once instead of waiting for the timeout.
    if let Some(l) = &link {
        l.shared().header.app_tick.store(0, Ordering::Relaxed);
    }
    if let Some(m) = &monitor_out {
        let _ = m.client.Stop();
    }
    Ok(())
}

fn soft_clip(x: f32) -> f32 {
    const KNEE: f32 = 0.9;
    let a = x.abs();
    if a <= KNEE {
        x
    } else {
        x.signum() * (KNEE + (1.0 - KNEE) * ((a - KNEE) / (1.0 - KNEE)).tanh())
    }
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0f32, |p, s| p.max(s.abs()))
}

fn store_peak(slot: &AtomicU32, value: f32) {
    let old = load(slot);
    let next = if value >= old { value } else { old * 0.85 };
    slot.store(next.to_bits(), Ordering::Relaxed);
}

/// Adds the playing clips for `frames` frames into `out`, advancing them.
fn mix_clips(out: &mut [f32], gain: f32) {
    out.fill(0.0);
    let Ok(mut voices) = shared().voices.lock() else { return };
    for voice in voices.iter_mut() {
        let level = voice.gain * gain;
        for o in out.iter_mut() {
            let Some(s) = voice.next_sample() else {
                voice.done = true;
                break;
            };
            let mut s = s * level;
            if voice.stopping > 0 {
                s *= voice.stopping as f32 / STOP_FADE as f32;
                voice.stopping -= 1;
                if voice.stopping == 0 {
                    voice.done = true;
                    break;
                }
            }
            *o += s;
        }
    }
    voices.retain(|v| !v.done);
}

fn run(mic: Option<String>, output: String, monitor: Option<String>) {
    let _com = ComGuard::new();
    let _mmcss = MmcssGuard::new();
    let s = shared();

    let result: windows::core::Result<()> = if output == MIC_EFFECT_OUTPUT {
        unsafe { run_effect(monitor) }
    } else {
        (|| unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        if output.is_empty() {
            return Err(windows::core::Error::new(E_FAIL, "Choose where to send the soundboard"));
        }
        let out_device = exact_device(&enumerator, &output)?;
        let out_name = device_friendly_name(&out_device);
        let out = open_render(&out_device)?;

        // Never monitor into the device that feeds the virtual microphone.
        let monitor_device = match monitor.as_deref() {
            None => None,
            Some("") => enumerator
                .GetDefaultAudioEndpoint(eRender, windows::Win32::Media::Audio::eConsole)
                .ok(),
            Some(id) => exact_device(&enumerator, id).ok(),
        }
        .filter(|d| d.GetId().ok().map(|p| p.to_string().unwrap_or_default()) != Some(output.clone()));
        let monitor_out = match &monitor_device {
            Some(device) => open_render(device).ok(),
            None => None,
        };

        let capture = match mic.as_deref() {
            Some(id) if !id.is_empty() => {
                let device = exact_device(&enumerator, id)?;
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let format = stereo_float_format(RATE);
                let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 400_000, 0, &format, None)?;
                let service: IAudioCaptureClient = client.GetService()?;
                Some((client, service))
            }
            _ => None,
        };

        if let Some((client, _)) = &capture {
            client.Start()?;
        }
        out.client.Start()?;
        if let Some(m) = &monitor_out {
            m.client.Start()?;
        }
        set_status(&format!("Soundboard on — sending to {out_name}"));
        s.running.store(true, Ordering::Release);
        s.starting.store(false, Ordering::Release);

        let mut mic_fifo: VecDeque<f32> = VecDeque::with_capacity(MAX_MIC_BACKLOG * 4);
        let mut mix: Vec<f32> = Vec::with_capacity(8192);
        let mut clips: Vec<f32> = Vec::with_capacity(8192);
        let mut mic_block: Vec<f32> = Vec::with_capacity(8192);

        while !s.stop.load(Ordering::Acquire) {
            // 1. Collect microphone audio.
            if let Some((_, service)) = &capture {
                loop {
                    let packet = service.GetNextPacketSize()?;
                    if packet == 0 {
                        break;
                    }
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    service.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    let samples = frames as usize * 2;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        mic_fifo.extend(std::iter::repeat(0.0).take(samples));
                    } else {
                        mic_fifo.extend(std::slice::from_raw_parts(data.cast::<f32>(), samples));
                    }
                    service.ReleaseBuffer(frames)?;
                }
                let excess = mic_fifo.len().saturating_sub(MAX_MIC_BACKLOG * 2);
                mic_fifo.drain(..excess - excess % 2);
            }

            // 2. Fill the output up to the target latency.
            let padding = out.client.GetCurrentPadding()?;
            let want = TARGET_FRAMES.saturating_sub(padding).min(out.frames.saturating_sub(padding)) as usize;
            if want > 0 {
                let samples = want * 2;
                clips.resize(samples, 0.0);
                mix_clips(&mut clips, load(&s.clip_gain));

                mic_block.clear();
                let available = mic_fifo.len().min(samples);
                mic_block.extend(mic_fifo.drain(..available - available % 2));
                mic_block.resize(samples, 0.0); // brief gap if the mic fell behind
                if !s.mic_enabled.load(Ordering::Relaxed) {
                    mic_block.fill(0.0);
                }
                store_peak(&s.mic_peak, peak(&mic_block));

                let mic_gain = load(&s.mic_gain);
                mix.clear();
                mix.extend(mic_block.iter().zip(&clips).map(|(m, c)| soft_clip(m * mic_gain + c)));
                store_peak(&s.out_peak, peak(&mix));
                out.write(&mix)?;

                if let Some(m) = &monitor_out {
                    if !s.monitor.load(Ordering::Relaxed) {
                        clips.fill(0.0);
                    }
                    for c in clips.iter_mut() {
                        *c = soft_clip(*c);
                    }
                    // The monitor device keeps its own clock; skip what does not fit.
                    let _ = m.write(&clips);
                }
            }
            std::thread::sleep(Duration::from_millis(4));
        }

        if let Some((client, _)) = &capture {
            let _ = client.Stop();
        }
        let _ = out.client.Stop();
        if let Some(m) = &monitor_out {
            let _ = m.client.Stop();
        }
        Ok(())
    })()
    };

    s.mic_peak.store(0, Ordering::Relaxed);
    s.out_peak.store(0, Ordering::Relaxed);
    match result {
        Err(error) => set_status(&format!("Soundboard stopped ({})", error.message())),
        Ok(()) => set_status("Soundboard off"),
    }
    s.running.store(false, Ordering::Release);
    s.starting.store(false, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_clip_limits_without_touching_normal_levels() {
        assert_eq!(soft_clip(0.5), 0.5);
        assert!(soft_clip(3.0) <= 1.0 && soft_clip(3.0) > 0.9);
        assert!(soft_clip(-3.0) >= -1.0);
    }

    #[test]
    fn resampling_keeps_the_duration() {
        let n = 44_100;
        let tone: Vec<f32> = (0..n).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
        let (l, r) = resample(tone.clone(), tone, 44_100).unwrap();
        assert_eq!(l.len(), RATE as usize);
        assert_eq!(l.len(), r.len());
        assert!(peak(&l) > 0.4 && peak(&l) < 0.6);
    }

    #[test]
    fn decodes_a_wav_file() {
        let path = std::env::temp_dir().join("sb-soundboard-test.wav");
        let rate = 22_050u32;
        let frames = rate as usize / 2;
        let mut bytes = Vec::new();
        let data_len = (frames * 2) as u32; // mono 16-bit
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..frames {
            let v = ((i as f32 * 0.1).sin() * 16_000.0) as i16;
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(&path, bytes).unwrap();
        let clip = decode_file(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!((clip.seconds() - 0.5).abs() < 0.01, "{}", clip.seconds());
        assert!(!clip.truncated);
    }

    #[test]
    fn loops_join_without_a_jump() {
        // A rising ramp with silence around it: the loop skips the silence and
        // crossfades the end into the start, so no sample jumps by much.
        let frames = 48_000;
        let mut samples = vec![0.0f32; 1000 * 2];
        for f in 0..frames {
            let v = 0.2 + 0.6 * (f as f32 / frames as f32);
            samples.extend([v, v]);
        }
        samples.extend(vec![0.0f32; 1000 * 2]);
        let clip = Arc::new(Clip { samples, truncated: false });
        let mut voice = Voice::new(1, clip, 1.0, true);
        assert_eq!(voice.loop_start, 2000);
        assert_eq!(voice.fade, LOOP_FADE_MAX);
        let mut last = voice.next_sample().unwrap();
        let mut biggest = 0.0f32;
        for _ in 0..frames * 2 * 3 {
            let s = voice.next_sample().unwrap();
            biggest = biggest.max((s - last).abs());
            last = s;
        }
        assert!(biggest < 0.01, "largest step {biggest}");
    }
}
