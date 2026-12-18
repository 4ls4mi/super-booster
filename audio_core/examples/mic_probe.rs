//! Records a microphone the way a call app does and prints its level every
//! 100 ms, to check that the Super Booster mic effect reaches recordings.
//!
//! cargo run --example mic_probe -- [seconds] [raw|comms] [device-name-part]

use windows::core::Interface;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;

fn main() -> windows::core::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let seconds: f32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(4.0);
    let mode = args.get(2).cloned().unwrap_or_default();
    let name_part = args.get(3).cloned().unwrap_or_default().to_lowercase();
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = if name_part.is_empty() {
            enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications)?
        } else {
            let list = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
            let mut found = None;
            for i in 0..list.GetCount()? {
                let d = list.Item(i)?;
                if friendly(&d).to_lowercase().contains(&name_part) {
                    found = Some(d);
                }
            }
            found.expect("no microphone with that name")
        };
        println!("device: {}  mode: {}", friendly(&device), if mode.is_empty() { "default" } else { &mode });
        if let Ok(volume) = device.Activate::<windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume>(CLSCTX_ALL, None) {
            println!("windows input volume: {:.0}%  muted: {}", volume.GetMasterVolumeLevelScalar().unwrap_or(-1.0) * 100.0, volume.GetMute().map(|m| m.as_bool()).unwrap_or(false));
        }
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        if !mode.is_empty() {
            let client2: IAudioClient2 = client.cast()?;
            let mut props = AudioClientProperties {
                cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
                bIsOffload: false.into(),
                eCategory: if mode == "comms" { AudioCategory_Communications } else { AudioCategory_Other },
                Options: if mode == "raw" { AUDCLNT_STREAMOPTIONS_RAW } else { AUDCLNT_STREAMOPTIONS_NONE },
            };
            client2.SetClientProperties(&mut props)?;
        }
        let format = client.GetMixFormat()?;
        let fmt = std::ptr::read_unaligned(format);
        let (sample_rate, bits) = (fmt.nSamplesPerSec, fmt.wBitsPerSample);
        let channels = fmt.nChannels as usize;
        println!("format: {sample_rate} Hz, {channels} channels, {bits} bits");
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, format, None)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let rate = sample_rate as f32;
        let mut block_peak = 0.0f32;
        let mut block_frames = 0usize;
        let mut total = 0usize;
        while (total as f32) < seconds * rate {
            std::thread::sleep(std::time::Duration::from_millis(10));
            loop {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                if capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None).is_err() || frames == 0 {
                    break;
                }
                let samples = std::slice::from_raw_parts(data as *const f32, frames as usize * channels);
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 {
                    for s in samples {
                        block_peak = block_peak.max(s.abs());
                    }
                }
                capture.ReleaseBuffer(frames)?;
                block_frames += frames as usize;
                total += frames as usize;
                if block_frames as f32 >= rate / 10.0 {
                    let bar = "#".repeat((block_peak * 50.0).min(50.0) as usize);
                    println!("{:5.1}s peak {:.3} {}", total as f32 / rate, block_peak, bar);
                    block_peak = 0.0;
                    block_frames = 0;
                }
            }
        }
        client.Stop()?;
    }
    Ok(())
}

unsafe fn friendly(device: &IMMDevice) -> String {
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::System::Com::STGM_READ;
    device
        .OpenPropertyStore(STGM_READ)
        .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName))
        .map(|v| v.to_string())
        .unwrap_or_default()
}
