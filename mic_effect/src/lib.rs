//! Super Booster mic effect: a Windows audio processing object (APO) that the
//! Windows audio engine runs on the microphone's recording stream. It adds the
//! sounds the Super Booster soundboard plays to the voice, so every app that
//! records the microphone (Discord, games, recorders) hears both.
//!
//! When Super Booster is not running, the effect passes the microphone through
//! unchanged. It never blocks or allocates while processing audio.

#![allow(non_snake_case)]

#[path = "../../audio_core/src/mic_link.rs"]
#[allow(dead_code)]
mod mic_link;
mod com;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

use mic_link::{Link, Reader, Shared};
use windows::core::{implement, Interface, GUID, HRESULT};
use windows::Win32::Foundation::{
    BOOL, CLASS_E_CLASSNOTAVAILABLE, E_INVALIDARG, E_POINTER, HANDLE, S_FALSE,
};
use windows::Win32::Media::Audio::Apo::*;
use windows::Win32::System::Com::{CoTaskMemAlloc, IClassFactory, IClassFactory_Impl};

/// Class id of the effect, as registered with the audio engine.
pub const CLSID_MIC_EFFECT: GUID = GUID::from_u128(0xF7B3F5D8_15A0_4FE6_A464_0BEB06561A28);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

// ----- Logging (setup only, never while processing audio) --------------------

fn log(text: &str) {
    use std::io::Write;
    let dir = std::path::Path::new(r"C:\ProgramData\Super Booster");
    if !dir.is_dir() {
        return;
    }
    let path = dir.join("mic-effect.log");
    if std::fs::metadata(&path).map(|m| m.len() > 256 * 1024).unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{}] pid {} {}", mic_link::tick(), std::process::id(), text);
    }
}

// ----- The effect --------------------------------------------------------------

/// What a stream did since the last report (written by the audio thread,
/// read and reset by the report thread, so the audio thread never touches files).
#[derive(Default)]
struct Stats {
    frames: AtomicU64,
    /// Frames with soundboard audio added.
    added: AtomicU64,
    /// Peaks as f32 bits (positive floats order like their bits).
    input_peak: AtomicU32,
    output_peak: AtomicU32,
    /// Loudest soundboard sample added.
    sound_peak: AtomicU32,
    /// Calls while Super Booster was not running.
    no_app: AtomicU64,
}

static STREAM_NUMBER: AtomicU32 = AtomicU32::new(0);

/// The effect's state and behaviour; `com.rs` wraps it in a COM object.
pub(crate) struct MicEffect {
    stats: std::sync::Arc<Stats>,
    /// Which stream this is in the log (changes on every lock).
    stream: AtomicU32,
    channels: AtomicU32,
    rate: AtomicU32,
    locked: AtomicBool,
    /// Keeps the shared memory mapped; `view` points into it.
    link: Mutex<Option<Link>>,
    view: AtomicPtr<Shared>,
    reader: Mutex<Reader>,
    /// The microphone's name, for the log.
    name: Mutex<String>,
}

impl MicEffect {
    pub(crate) fn new() -> Self {
        MicEffect {
            stats: std::sync::Arc::default(),
            stream: AtomicU32::new(0),
            channels: AtomicU32::new(0),
            rate: AtomicU32::new(48_000),
            locked: AtomicBool::new(false),
            link: Mutex::new(None),
            view: AtomicPtr::new(std::ptr::null_mut()),
            reader: Mutex::new(Reader::new()),
            name: Mutex::new(String::new()),
        }
    }
}

impl MicEffect {
    /// Every 10 seconds while stream `number` runs and sounds play, logs what
    /// it did, so it can be told whether the sounds reached the app that records.
    fn start_reports(&self, number: u32) {
        let stats = self.stats.clone();
        let name = self.name.lock().map(|n| n.clone()).unwrap_or_default();
        let this_stream = self as *const MicEffect as usize;
        let _ = std::thread::Builder::new().name("mic-effect-report".into()).spawn(move || {
            let peak = |slot: &AtomicU32| f32::from_bits(slot.swap(0, Ordering::Relaxed));
            loop {
                std::thread::sleep(std::time::Duration::from_secs(10));
                // The effect object may be gone; only read through the shared stats.
                let frames = stats.frames.swap(0, Ordering::Relaxed);
                if REPORTING.lock().map(|r| r.get(&this_stream) != Some(&number)).unwrap_or(true) {
                    return;
                }
                let added = stats.added.swap(0, Ordering::Relaxed);
                let no_app = stats.no_app.swap(0, Ordering::Relaxed);
                // Only report while sounds play, so the log keeps its history.
                if f32::from_bits(stats.sound_peak.load(Ordering::Relaxed)) <= 0.0 {
                    let _ = (peak(&stats.input_peak), peak(&stats.output_peak));
                    continue;
                }
                log(&format!(
                    "stream #{number} [{name}] last 10 s: {frames} frames, soundboard linked for {added}, mic peak {:.3}, soundboard peak {:.3}, sent peak {:.3}{}",
                    peak(&stats.input_peak),
                    peak(&stats.sound_peak),
                    peak(&stats.output_peak),
                    if no_app > 0 { ", Super Booster not running for part of it" } else { "" }
                ));
            }
        });
        if let Ok(mut r) = REPORTING.lock() {
            r.insert(this_stream, number);
        }
    }
}

/// Streams whose report thread should keep going: effect address → stream number.
static REPORTING: Mutex<std::collections::BTreeMap<usize, u32>> = Mutex::new(std::collections::BTreeMap::new());

/// Reads a format, accepting only 32-bit float (what the audio engine uses).
fn float_format(media: &IAudioMediaType) -> windows::core::Result<UNCOMPRESSEDAUDIOFORMAT> {
    let mut format = UNCOMPRESSEDAUDIOFORMAT::default();
    unsafe { media.GetUncompressedAudioFormat(&mut format)? };
    if format.guidFormatType != KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        || format.dwBytesPerSampleContainer != 4
        || format.dwSamplesPerFrame == 0
    {
        return Err(APOERR_FORMAT_NOT_SUPPORTED.into());
    }
    Ok(format)
}

fn describe(media: Option<&IAudioMediaType>) -> String {
    let Some(media) = media else { return "none".into() };
    let mut f = UNCOMPRESSEDAUDIOFORMAT::default();
    match unsafe { media.GetUncompressedAudioFormat(&mut f) } {
        Ok(()) => format!(
            "{:?} {}ch {}B/{}bit {}Hz mask {:#x}",
            f.guidFormatType, f.dwSamplesPerFrame, f.dwBytesPerSampleContainer, f.dwValidBitsPerSample, f.fFramesPerSecond, f.dwChannelMask
        ),
        Err(e) => format!("unreadable ({e})"),
    }
}

fn check_format_logged(
    which: &str,
    opposite: Option<&IAudioMediaType>,
    requested: Option<&IAudioMediaType>,
) -> windows::core::Result<IAudioMediaType> {
    let result = check_format(opposite, requested);
    log(&format!(
        "{which} format: requested [{}] opposite [{}] -> {}",
        describe(requested),
        describe(opposite),
        if result.is_ok() { "ok".to_string() } else { format!("{:?}", result.as_ref().err()) }
    ));
    result
}

fn check_format(
    opposite: Option<&IAudioMediaType>,
    requested: Option<&IAudioMediaType>,
) -> windows::core::Result<IAudioMediaType> {
    let requested = requested.ok_or(windows::core::Error::from(E_POINTER))?;
    let wanted = float_format(requested)?;
    if let Some(opposite) = opposite {
        // The effect works in place: input and output must match.
        let other = float_format(opposite)?;
        if other.dwSamplesPerFrame != wanted.dwSamplesPerFrame || other.fFramesPerSecond != wanted.fFramesPerSecond {
            return Err(APOERR_FORMAT_NOT_SUPPORTED.into());
        }
    }
    Ok(requested.clone())
}

impl IAudioProcessingObject_Impl for MicEffect {
    fn Reset(&self) -> windows::core::Result<()> {
        log("reset");
        if let Ok(mut reader) = self.reader.lock() {
            reader.reset();
        }
        Ok(())
    }

    fn GetLatency(&self) -> windows::core::Result<i64> {
        log("latency asked");
        Ok(0)
    }

    fn GetRegistrationProperties(&self) -> windows::core::Result<*mut APO_REG_PROPERTIES> {
        log("registration properties asked");
        unsafe {
            let props = CoTaskMemAlloc(std::mem::size_of::<APO_REG_PROPERTIES>()) as *mut APO_REG_PROPERTIES;
            if props.is_null() {
                return Err(windows::Win32::Foundation::E_OUTOFMEMORY.into());
            }
            let mut value: APO_REG_PROPERTIES = std::mem::zeroed();
            value.clsid = CLSID_MIC_EFFECT;
            value.Flags = APO_FLAG_DEFAULT;
            copy_wide(&mut value.szFriendlyName, "Super Booster Mic Effect");
            copy_wide(&mut value.szCopyrightInfo, "Copyright (c) Super Booster");
            value.u32MajorVersion = 1;
            value.u32MinorVersion = 0;
            value.u32MinInputConnections = 1;
            value.u32MaxInputConnections = 1;
            value.u32MinOutputConnections = 1;
            value.u32MaxOutputConnections = 1;
            value.u32MaxInstances = u32::MAX;
            value.u32NumAPOInterfaces = 1;
            value.iidAPOInterfaceList = [IAudioProcessingObject::IID];
            props.write(value);
            Ok(props)
        }
    }

    fn Initialize(&self, cbdatasize: u32, pbydata: *const u8) -> windows::core::Result<()> {
        let mut detail = String::new();
        if !pbydata.is_null() && cbdatasize as usize >= std::mem::size_of::<APOInitSystemEffects2>() {
            let init = unsafe { &*(pbydata as *const APOInitSystemEffects2) };
            let name = init
                .pAPOEndpointProperties
                .as_ref()
                .and_then(|store| {
                    let key = windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY {
                        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
                        pid: 14,
                    };
                    unsafe { store.GetValue(&key) }.ok()
                })
                .map(|v| v.to_string())
                .unwrap_or_default();
            if let Ok(mut slot) = self.name.lock() {
                *slot = name.clone();
            }
            detail = format!(" [{name}] mode {:?} discovery-only {}", init.AudioProcessingMode, init.InitializeForDiscoveryOnly.as_bool());
        }
        log(&format!("initialize ({cbdatasize} bytes of setup data){detail}"));
        Ok(())
    }

    fn IsInputFormatSupported(
        &self,
        poppositeformat: Option<&IAudioMediaType>,
        prequestedinputformat: Option<&IAudioMediaType>,
    ) -> windows::core::Result<IAudioMediaType> {
        check_format_logged("input", poppositeformat, prequestedinputformat)
    }

    fn IsOutputFormatSupported(
        &self,
        poppositeformat: Option<&IAudioMediaType>,
        prequestedoutputformat: Option<&IAudioMediaType>,
    ) -> windows::core::Result<IAudioMediaType> {
        check_format_logged("output", poppositeformat, prequestedoutputformat)
    }

    fn GetInputChannelCount(&self) -> windows::core::Result<u32> {
        log(&format!("input channel count asked: {}", self.channels.load(Ordering::Relaxed)));
        Ok(self.channels.load(Ordering::Relaxed))
    }
}

fn copy_wide(target: &mut [u16], text: &str) {
    let room = target.len() - 1;
    for (slot, unit) in target.iter_mut().zip(text.encode_utf16().take(room)) {
        *slot = unit;
    }
}

impl IAudioProcessingObjectConfiguration_Impl for MicEffect {
    fn LockForProcess(
        &self,
        u32numinputconnections: u32,
        ppinputconnections: *const *const APO_CONNECTION_DESCRIPTOR,
        u32numoutputconnections: u32,
        _ppoutputconnections: *const *const APO_CONNECTION_DESCRIPTOR,
    ) -> windows::core::Result<()> {
        log(&format!("lock for process asked: {u32numinputconnections} in, {u32numoutputconnections} out"));
        if u32numinputconnections != 1 || u32numoutputconnections != 1 || ppinputconnections.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let descriptor = unsafe { &**ppinputconnections };
        let format = descriptor
            .pFormat
            .as_ref()
            .ok_or(windows::core::Error::from(E_POINTER))
            .and_then(float_format)?;
        self.channels.store(format.dwSamplesPerFrame, Ordering::Relaxed);
        self.rate.store(format.fFramesPerSecond.round() as u32, Ordering::Relaxed);

        let link = Link::create();
        let view = link.as_ref().filter(|l| l.compatible()).map_or(std::ptr::null_mut(), |l| {
            l.shared() as *const Shared as *mut Shared
        });
        self.view.store(view, Ordering::Release);
        if let Ok(mut slot) = self.link.lock() {
            *slot = link;
        }
        if let Ok(mut reader) = self.reader.lock() {
            reader.reset();
        }
        self.locked.store(true, Ordering::Release);
        let number = STREAM_NUMBER.fetch_add(1, Ordering::Relaxed) + 1;
        self.stream.store(number, Ordering::Release);
        self.start_reports(number);
        log(&format!(
            "stream #{number} lock for process [{}]: {} channels at {} Hz, shared memory {}",
            self.name.lock().map(|n| n.clone()).unwrap_or_default(),
            format.dwSamplesPerFrame,
            format.fFramesPerSecond,
            if view.is_null() { "NOT available" } else { "ready" }
        ));
        Ok(())
    }

    fn UnlockForProcess(&self) -> windows::core::Result<()> {
        // Ends the report thread of this stream.
        let number = self.stream.swap(0, Ordering::AcqRel);
        if let Ok(mut r) = REPORTING.lock() {
            r.remove(&(self as *const MicEffect as usize));
        }
        log(&format!("stream #{number} unlocked (the app recording it stopped)"));
        self.locked.store(false, Ordering::Release);
        self.view.store(std::ptr::null_mut(), Ordering::Release);
        if let Ok(mut slot) = self.link.lock() {
            *slot = None;
        }
        Ok(())
    }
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

impl IAudioProcessingObjectRT_Impl for MicEffect {
    fn APOProcess(
        &self,
        u32numinputconnections: u32,
        ppinputconnections: *const *const APO_CONNECTION_PROPERTY,
        u32numoutputconnections: u32,
        ppoutputconnections: *mut *mut APO_CONNECTION_PROPERTY,
    ) {
        if u32numinputconnections < 1 || u32numoutputconnections < 1 {
            return;
        }
        unsafe {
            let input = &**ppinputconnections;
            let output = &mut **ppoutputconnections;
            let channels = self.channels.load(Ordering::Relaxed).max(1) as usize;
            let frames = input.u32ValidFrameCount as usize;
            let samples = frames * channels;
            let src = input.pBuffer as *const f32;
            let dst = output.pBuffer as *mut f32;
            let silent = input.u32BufferFlags == BUFFER_SILENT;
            if dst.is_null() || (src.is_null() && !silent) {
                return;
            }
            if silent {
                std::ptr::write_bytes(dst, 0, samples);
            } else if src != dst as *const f32 {
                std::ptr::copy_nonoverlapping(src, dst, samples);
            }
            output.u32ValidFrameCount = input.u32ValidFrameCount;
            output.u32BufferFlags = input.u32BufferFlags;

            let view = self.view.load(Ordering::Acquire);
            if view.is_null() || frames == 0 {
                return;
            }
            let shared = &*view;
            let header = &shared.header;
            let now = mic_link::tick();
            let rate = self.rate.load(Ordering::Relaxed);
            header.effect_tick.store(now, Ordering::Relaxed);
            header.effect_rate.store(rate, Ordering::Relaxed);
            let stats = &*self.stats;
            stats.frames.fetch_add(frames as u64, Ordering::Relaxed);
            let Ok(mut reader) = self.reader.try_lock() else { return };
            if now.saturating_sub(header.app_tick.load(Ordering::Relaxed)) > mic_link::APP_TIMEOUT_MS {
                stats.no_app.fetch_add(1, Ordering::Relaxed);
                // Super Booster is not running: leave the microphone untouched.
                reader.reset();
                return;
            }

            let buffer = std::slice::from_raw_parts_mut(dst, samples);
            if !silent {
                let gain = mic_link::load_f32(&header.mic_gain);
                let mut peak = 0.0f32;
                for s in buffer.iter_mut() {
                    peak = peak.max(s.abs());
                    *s *= gain;
                }
                // Positive floats order the same as their bit patterns.
                header.mic_peak.fetch_max(peak.min(4.0).to_bits(), Ordering::Relaxed);
                stats.input_peak.fetch_max(peak.min(4.0).to_bits(), Ordering::Relaxed);
            }
            let mut sound_peak = 0.0f32;
            let added = reader.read(shared, rate, frames, |i, left, right| {
                sound_peak = sound_peak.max(left.abs()).max(right.abs());
                let at = i * channels;
                if channels == 1 {
                    buffer[at] += (left + right) * 0.5;
                } else {
                    buffer[at] += left;
                    buffer[at + 1] += right;
                }
            });
            if added {
                let mut peak = 0.0f32;
                for s in buffer.iter_mut() {
                    *s = soft_clip(*s);
                    peak = peak.max(s.abs());
                }
                output.u32BufferFlags = BUFFER_VALID;
                stats.added.fetch_add(frames as u64, Ordering::Relaxed);
                stats.sound_peak.fetch_max(sound_peak.min(4.0).to_bits(), Ordering::Relaxed);
                stats.output_peak.fetch_max(peak.min(4.0).to_bits(), Ordering::Relaxed);
            }
        }
    }

    fn CalcInputFrames(&self, u32outputframecount: u32) -> u32 {
        u32outputframecount
    }

    fn CalcOutputFrames(&self, u32inputframecount: u32) -> u32 {
        u32inputframecount
    }
}

impl IAudioSystemEffects_Impl for MicEffect {}

impl IAudioSystemEffects2_Impl for MicEffect {
    fn GetEffectsList(&self, ppeffectsids: *mut *mut GUID, pceffects: *mut u32, _event: HANDLE) -> windows::core::Result<()> {
        if ppeffectsids.is_null() || pceffects.is_null() {
            return Err(E_POINTER.into());
        }
        // Report one effect that is always on, so Windows keeps the effect in the chain.
        log("effects list asked");
        unsafe {
            let list = CoTaskMemAlloc(std::mem::size_of::<GUID>()) as *mut GUID;
            if list.is_null() {
                return Err(windows::Win32::Foundation::E_OUTOFMEMORY.into());
            }
            list.write(CLSID_MIC_EFFECT);
            *ppeffectsids = list;
            *pceffects = 1;
        }
        Ok(())
    }
}

// ----- COM class factory and DLL exports ---------------------------------------

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Option<&windows::core::IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if ppvobject.is_null() || riid.is_null() {
            return Err(E_POINTER.into());
        }
        // The audio engine wraps (aggregates) every effect; com.rs follows those rules.
        let outer = punkouter.map_or(std::ptr::null_mut(), |o| o.as_raw());
        unsafe { com::create(outer, riid, ppvobject).ok() }
    }

    fn LockServer(&self, _flock: BOOL) -> windows::core::Result<()> {
        Ok(())
    }
}

#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(rclsid: *const GUID, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    if ppv.is_null() || rclsid.is_null() || riid.is_null() {
        return E_POINTER;
    }
    *ppv = std::ptr::null_mut();
    if *rclsid != CLSID_MIC_EFFECT {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IClassFactory = Factory.into();
    factory.query(riid, ppv)
}

/// The audio engine keeps the effect loaded while it runs; stay loaded.
#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows::core::IUnknown;

    /// A stand-in for the audio engine's wrapper object.
    #[repr(C)]
    struct Outer {
        vtbl: *const OuterVtbl,
        refs: AtomicU32,
        inner: *mut c_void,
        queries: AtomicU32,
    }
    #[repr(C)]
    struct OuterVtbl {
        query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }
    unsafe extern "system" fn outer_query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        let outer = &*(this as *const Outer);
        outer.queries.fetch_add(1, Ordering::SeqCst);
        if *iid == IUnknown::IID {
            outer.refs.fetch_add(1, Ordering::SeqCst);
            *out = this;
            return windows::Win32::Foundation::S_OK;
        }
        let vtbl = *(outer.inner as *const *const OuterVtbl);
        ((*vtbl).query)(outer.inner, iid, out)
    }
    unsafe extern "system" fn outer_add_ref(this: *mut c_void) -> u32 {
        (*(this as *const Outer)).refs.fetch_add(1, Ordering::SeqCst) + 1
    }
    unsafe extern "system" fn outer_release(this: *mut c_void) -> u32 {
        (*(this as *const Outer)).refs.fetch_sub(1, Ordering::SeqCst) - 1
    }
    static OUTER_VTBL: OuterVtbl = OuterVtbl { query: outer_query, add_ref: outer_add_ref, release: outer_release };

    unsafe fn call_release(p: *mut c_void) -> u32 {
        let vtbl = *(p as *const *const OuterVtbl);
        ((*vtbl).release)(p)
    }
    unsafe fn call_query(p: *mut c_void, iid: &GUID) -> *mut c_void {
        let vtbl = *(p as *const *const OuterVtbl);
        let mut out = std::ptr::null_mut();
        assert_eq!(((*vtbl).query)(p, iid, &mut out), windows::Win32::Foundation::S_OK);
        out
    }

    fn factory() -> IClassFactory {
        unsafe {
            let mut f = std::ptr::null_mut();
            assert_eq!(DllGetClassObject(&CLSID_MIC_EFFECT, &IClassFactory::IID, &mut f), windows::Win32::Foundation::S_OK);
            IClassFactory::from_raw(f)
        }
    }

    #[test]
    fn standalone_object_counts_and_answers() {
        unsafe {
            let apo: IAudioProcessingObject = factory().CreateInstance(None).unwrap();
            let rt: IAudioProcessingObjectRT = apo.cast().unwrap();
            let fx: IAudioSystemEffects2 = rt.cast().unwrap();
            let _: IAudioSystemEffects = fx.cast().unwrap();
            let _: IAudioProcessingObjectConfiguration = apo.cast().unwrap();
            assert!(apo.cast::<IClassFactory>().is_err());
            assert_eq!(apo.GetLatency().unwrap(), 0);
            assert_eq!(rt.CalcInputFrames(480), 480);
            let mut ids = std::ptr::null_mut();
            let mut count = 0;
            fx.GetEffectsList(&mut ids, &mut count, HANDLE::default()).unwrap();
            assert_eq!(count, 1);
            windows::Win32::System::Com::CoTaskMemFree(Some(ids as *const c_void));
            assert!(apo.IsInputFormatSupported(None, None).is_err());
            let props = apo.GetRegistrationProperties().unwrap();
            assert_eq!((*props).clsid, CLSID_MIC_EFFECT);
            windows::Win32::System::Com::CoTaskMemFree(Some(props as *const c_void));
            // Same identity from every interface.
            let a: IUnknown = rt.cast().unwrap();
            let b: IUnknown = fx.cast().unwrap();
            assert_eq!(a.as_raw(), b.as_raw());
        }
    }

    #[test]
    fn aggregated_object_follows_the_wrapper_rules() {
        unsafe {
            let outer = Box::into_raw(Box::new(Outer {
                vtbl: &OUTER_VTBL,
                refs: AtomicU32::new(1),
                inner: std::ptr::null_mut(),
                queries: AtomicU32::new(0),
            }));
            let outer_raw = outer as *mut c_void;
            let outer_unknown = IUnknown::from_raw_borrowed(&outer_raw).unwrap();
            // Only IUnknown may be asked for when wrapped.
            let mut out = std::ptr::null_mut();
            let refused = factory().cast::<IClassFactory>().unwrap();
            let hr = (Interface::vtable(&refused).CreateInstance)(
                Interface::as_raw(&refused),
                outer_unknown.as_raw(),
                &IAudioProcessingObject::IID,
                &mut out,
            );
            assert_eq!(hr, windows::Win32::Foundation::CLASS_E_NOAGGREGATION);

            let hr = (Interface::vtable(&refused).CreateInstance)(
                Interface::as_raw(&refused),
                outer_unknown.as_raw(),
                &IUnknown::IID,
                &mut out,
            );
            assert_eq!(hr, windows::Win32::Foundation::S_OK);
            (*outer).inner = out;
            assert_eq!((*outer).refs.load(Ordering::SeqCst), 1, "creating must not count on the wrapper");

            // The wrapper caches an interface: the inner AddRefs the wrapper, which then releases itself.
            let apo = call_query(out, &IAudioProcessingObject::IID);
            assert_eq!((*outer).refs.load(Ordering::SeqCst), 2);
            outer_release(outer.cast());
            // Asking any interface for another goes through the wrapper.
            let before = (*outer).queries.load(Ordering::SeqCst);
            let rt = call_query(apo, &IAudioProcessingObjectRT::IID);
            assert_eq!((*outer).queries.load(Ordering::SeqCst), before + 1);
            assert_eq!((*outer).refs.load(Ordering::SeqCst), 2);
            call_release(rt);
            assert_eq!((*outer).refs.load(Ordering::SeqCst), 1);
            // Use it.
            let apo_ref = IAudioProcessingObject::from_raw_borrowed(&apo).unwrap();
            assert_eq!(apo_ref.GetLatency().unwrap(), 0);
            // Teardown: AddRef the wrapper, release the cached pointer, release the inner.
            outer_add_ref(outer.cast());
            call_release(apo);
            assert_eq!(call_release(out), 0);
            assert_eq!((*outer).refs.load(Ordering::SeqCst), 1);
            drop(Box::from_raw(outer));
        }
    }
}
