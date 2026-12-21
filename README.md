# Super Booster

Super Booster is a Windows desktop audio utility for amplifying and routing audio, with a soundboard that plays into your microphone. It is written in Rust, uses the Windows Audio Session API (WASAPI) for capture and playback, and draws its interface with [Slint](https://slint.dev).

![The Boost page of Super Booster on Windows](docs/screenshot.png)

## Install on Windows

Download the `SuperBooster-*-windows-x64-setup.exe` installer from the [latest release](../../releases/latest) and run it. Setup supports Windows 10 or 11 on x64 and installs for the current account.

Choose from [78 installer language options](packaging/languages/README.md) and select the shortcuts you want in the Start menu or on the desktop. Setup can open **Super Booster** for you to pin. Right-click its taskbar icon and choose **Pin to taskbar**.

### Uninstall

Open **Settings → Apps**, select **Super Booster**, and choose **Uninstall**. The uninstaller keeps saved settings by default. Choose the optional cleanup when prompted if you want to delete the saved settings and remove the remaining installation folder when it is empty. Sounds you added stay in the `Sounds` folder until you delete it yourself. If the mic effect is installed, removing it asks for administrator rights once.

### Appearance

Use the **Look** button in the title bar to switch between window materials. Super Booster remembers your choice across restarts.

### App updates

To download and install updates in the background, open **Settings** and turn on **Automatically install updates**. It’s off by default. Super Booster waits for its window to be hidden and for audio to be idle before installing.

The same section lets you check manually, open GitHub Releases, turn off background checks, or choose how update notifications appear. Every installer is checked against the size and SHA-256 published with the release before it runs.

Super Booster listens for release alerts while it is open, including in the system tray, and checks for missed releases at startup. Updates preserve the installed folder, existing shortcuts, and settings.

## Audio modes

- **System Audio Boost** captures audio sent to one playback device and plays it through a separate set of headphones or speakers. If **Automatic Digital Output** is available, it can use an enabled, unused digital output as the source. For manual setup, select a separate silent playback source and route the apps you want to boost to it in Windows Volume Mixer.
- **Device Routing** processes audio from a selected recording input and plays it on a selected output.

Both modes offer gain up to 500%, a soft limiter, and live signal meters and spectrum. Settings include optional Windows startup and global hotkeys for raising gain, lowering gain, and toggling boost.

In the system tray, click the icon once for the gain slider or twice for the app. Right-click once for the menu or twice for the gain slider.

## Soundboard

Open **Soundboard** to play sounds to the people you are talking to, mixed with your voice.

- Add sound files one at a time, import a folder as its own page, or drag either onto the soundboard. Added files are copied into the app’s `Sounds` folder. Imported folders stay where they are and are followed for changes.
- Give each tile a name, picture, volume and global shortcut, or loop it with a crossfade.
- Turn on **Desktop widget** for a small always-on-top button. Click it to open your tiles.

### Send sounds into your microphone

Under **Audio setup**, choose **Install mic effect**. This needs administrator rights once and restarts Windows audio, so sound cuts out briefly. It needs no virtual cable or driver.

If other people cannot hear the sounds:

- **Windows:** in the microphone’s sound settings, set **Audio enhancements** to **Device Default Effects**.
- **Discord:** in **Voice & Video**, choose the **Custom** input profile, open the advanced voice settings, and turn off **Bypass System Audio Input Processing**. While it is on, Discord skips the mic effect. Discord’s noise suppression and echo cancellation can also remove sounds.

## Build from source

The [Windows installer workflow](../../actions/workflows/windows.yml) compiles the app, runs the tests, and verifies the installer on a GitHub-hosted Windows runner. Download the installer artifact from any successful run.

Use PowerShell on 64-bit Windows with Rust’s `stable-x86_64-pc-windows-gnu` toolchain and MinGW 13.1 on your `PATH`.

```powershell
$target = 'x86_64-pc-windows-gnu'
foreach ($crate in 'audio_core', 'app', 'mic_effect') {
  cargo test --locked --release --target $target --manifest-path "$crate/Cargo.toml"
}
cargo build --locked --release --target $target --manifest-path mic_effect/Cargo.toml
```

### Package the installer

Stage the app into a fresh `dist/app` directory, then compile the installer with Inno Setup 7.1.1.

```powershell
./packaging/Stage-App.ps1 -StageDirectory dist/app
./packaging/Build-Installer.ps1 -StageDirectory dist/app -OutputDirectory dist `
  -Version 3.0.0 -IsccPath 'C:/path/to/ISCC.exe'
```

Notices for the components in the app are in [third-party](third-party/README.md). The Qt sources of version 2 remain in `src`, `qml` and `shaders`.

The [release notification service](release-push/README.md) documents the GitHub webhook, Cloudflare deployment, and WebSocket message format.

For each stable release, use the `v<version>` tag and attach both the Windows setup executable and `super-booster-update.json` from the successful Actions artifact before publishing. The manifest lets the app verify the installer even when GitHub’s public API is rate-limited. A `body` field containing the release notes is optional.
