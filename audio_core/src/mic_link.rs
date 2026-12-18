//! Shared memory between Super Booster and its microphone effect.
//!
//! The effect is a Windows audio processing object (APO) that runs inside the
//! Windows audio engine (`audiodg.exe`) on the microphone's recording stream.
//! The app mixes the playing sounds at [`RATE`] into the ring below; the
//! effect reads them back at the microphone's own rate and adds them to the
//! voice. The effect creates the memory, because only a service may create a
//! name visible to every session; the app opens it.
//!
//! This file is compiled into both the app (`audio_core`) and the effect DLL.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ, FILE_MAP_WRITE,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};

pub const NAME: PCWSTR = w!("Global\\SuperBoosterMicEffect.v1");
pub const MAGIC: u32 = 0x5842_4D53;
pub const VERSION: u32 = 1;
/// Sample rate of the ring: the soundboard's own rate.
pub const RATE: u32 = 48_000;
/// Ring length in stereo frames (about 0.68 s at 48 kHz). A power of two.
pub const RING_FRAMES: u64 = 1 << 15;
/// How far the app keeps the ring filled ahead of the effect (40 ms).
pub const LEAD_FRAMES: u64 = (RATE / 25) as u64;
/// The app counts as gone when it has not written for this long; the effect
/// then passes the microphone through untouched.
pub const APP_TIMEOUT_MS: u64 = 1000;
/// The effect counts as idle (no app records the mic) after this long.
pub const EFFECT_TIMEOUT_MS: u64 = 300;

#[repr(C)]
pub struct Header {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    /// `GetTickCount64` when the app last wrote.
    pub app_tick: AtomicU64,
    /// `GetTickCount64` when an effect last processed audio.
    pub effect_tick: AtomicU64,
    /// Frames written by the app (never wraps in practice).
    pub write_pos: AtomicU64,
    /// Furthest frame any effect has read.
    pub read_pos: AtomicU64,
    /// Gain for the voice (f32 bits); 0 mutes the voice but keeps the sounds.
    pub mic_gain: AtomicU32,
    /// Loudest voice sample since the app last looked (f32 bits).
    pub mic_peak: AtomicU32,
    /// Sample rate of the last effect that ran.
    pub effect_rate: AtomicU32,
    pub reserved: AtomicU32,
}

#[repr(C)]
pub struct Shared {
    pub header: Header,
    /// Interleaved stereo samples as f32 bits.
    pub ring: [AtomicU32; (RING_FRAMES * 2) as usize],
}

pub const SIZE: usize = std::mem::size_of::<Shared>();

pub fn tick() -> u64 {
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }
}

pub fn load_f32(value: &AtomicU32) -> f32 {
    f32::from_bits(value.load(Ordering::Relaxed))
}

/// An open view of the shared memory. Unmapped when dropped.
pub struct Link {
    handle: HANDLE,
    view: *mut Shared,
}

unsafe impl Send for Link {}
unsafe impl Sync for Link {}

impl Link {
    /// Opens the memory an effect created. Fails while no effect has run since
    /// the audio service started.
    pub fn open() -> Option<Link> {
        unsafe {
            let handle = OpenFileMappingW((FILE_MAP_READ | FILE_MAP_WRITE).0, false, NAME).ok()?;
            Self::map(handle)
        }
    }

    /// Creates the memory (or opens it if another effect already did) so that
    /// signed-in users can read and write it. Used by the effect.
    pub fn create() -> Option<Link> {
        use windows::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
        unsafe {
            // System and Local Service: everything; interactive and signed-in users: read/write.
            let mut sd = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:(A;;GA;;;SY)(A;;GA;;;LS)(A;;GRGW;;;IU)(A;;GRGW;;;AU)"),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .ok()?;
            let attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
            let handle =
                CreateFileMappingW(INVALID_HANDLE_VALUE, Some(&attributes), PAGE_READWRITE, 0, SIZE as u32, NAME);
            let _ = windows::Win32::Foundation::LocalFree(windows::Win32::Foundation::HLOCAL(sd.0));
            let link = Self::map(handle.ok()?)?;
            let header = &link.shared().header;
            if header.magic.load(Ordering::Acquire) != MAGIC {
                header.version.store(VERSION, Ordering::Relaxed);
                header.mic_gain.store(1.0f32.to_bits(), Ordering::Relaxed);
                header.magic.store(MAGIC, Ordering::Release);
            }
            Some(link)
        }
    }

    unsafe fn map(handle: HANDLE) -> Option<Link> {
        let view = MapViewOfFile(handle, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, SIZE);
        if view.Value.is_null() {
            let _ = CloseHandle(handle);
            return None;
        }
        Some(Link { handle, view: view.Value.cast() })
    }

    pub fn shared(&self) -> &Shared {
        unsafe { &*self.view }
    }

    /// True when the layout matches this build.
    pub fn compatible(&self) -> bool {
        let h = &self.shared().header;
        h.magic.load(Ordering::Acquire) == MAGIC && h.version.load(Ordering::Relaxed) == VERSION
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view.cast() });
            let _ = CloseHandle(self.handle);
        }
    }
}

impl Shared {
    pub fn write_frame(&self, frame: u64, left: f32, right: f32) {
        let i = ((frame % RING_FRAMES) * 2) as usize;
        self.ring[i].store(left.to_bits(), Ordering::Relaxed);
        self.ring[i + 1].store(right.to_bits(), Ordering::Relaxed);
    }

    pub fn read_frame(&self, frame: u64) -> (f32, f32) {
        let i = ((frame % RING_FRAMES) * 2) as usize;
        (load_f32(&self.ring[i]), load_f32(&self.ring[i + 1]))
    }
}

/// Reads the ring at another sample rate, keeping its own position. One per
/// effect instance.
pub struct Reader {
    /// Position in ring frames, with a fraction.
    pos: f64,
    started: bool,
}

impl Default for Reader {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader {
    pub const fn new() -> Self {
        Reader { pos: 0.0, started: false }
    }

    pub fn reset(&mut self) {
        self.started = false;
    }

    /// Calls `add(frame, left, right)` for `frames` output frames at `rate`.
    /// Returns false (and adds nothing) when the app has no sound ready.
    pub fn read(&mut self, shared: &Shared, rate: u32, frames: usize, mut add: impl FnMut(usize, f32, f32)) -> bool {
        let h = &shared.header;
        let written = h.write_pos.load(Ordering::Acquire);
        // Start a little behind the writer, and start again after any gap or
        // if the app jumped ahead (it was paused, or another reader ran ahead).
        let behind = written as f64 - self.pos;
        if !self.started || behind < 1.0 || behind > (RING_FRAMES / 2) as f64 {
            if written < LEAD_FRAMES / 2 {
                return false;
            }
            self.pos = (written - LEAD_FRAMES / 2) as f64;
            self.started = true;
        }
        let step = RATE as f64 / rate.max(1) as f64;
        let mut any = false;
        for i in 0..frames {
            let at = self.pos + i as f64 * step;
            let first = at as u64;
            if first + 1 >= written {
                break; // the app fell behind; the rest stays as it is
            }
            let t = (at - first as f64) as f32;
            let (l0, r0) = shared.read_frame(first);
            let (l1, r1) = shared.read_frame(first + 1);
            add(i, l0 + (l1 - l0) * t, r0 + (r1 - r0) * t);
            any = true;
        }
        self.pos += frames as f64 * step;
        h.read_pos.fetch_max(self.pos as u64, Ordering::AcqRel);
        any
    }
}
