# Phone Camera Hub

Use your phones as **one Windows webcam**, called **Phone Camera**. OBS, Zoom,
Teams, Discord, the browser and the Windows Camera app all see the same
webcam; pick which phone is on air in the hub and switch any time, without
the apps noticing.

- **iPhone / iPad**: [LensLink](https://github.com/MyNamesEMurray/LensLink),
  over Wi-Fi (found by itself) or USB (Apple Devices / iTunes installed).
- **Android**: **Phone Camera**, the companion app in [`android/`](android/)
  (APK on the [releases page](https://github.com/awan-gh/PhoneCameraHub/releases)),
  over Wi-Fi with no PIN or setup. The older
  [CameraPhone](https://github.com/ViniciusCostaGrillo/cameraphone) app works too.

The heavy work happens on the phones: they encode H.264/HEVC in hardware,
and the Android app also does green screen, colour, rotation and
anti-flicker on its own GPU. The PC only decodes on its GPU's video engine:
about **0.4 % CPU and 45 MB of memory** while an app uses the webcam at
1080p60 (12-thread desktop).

## Install

1. Download `PhoneCameraHub-win-Setup.exe` from the
   [latest release](https://github.com/awan-gh/PhoneCameraHub/releases/latest)
   and run it. It installs for your user only, **no admin needed**, and
   updates itself from GitHub Releases (new versions download in the
   background and install when the hub exits; *Settings → Updates → Check
   now* does it straight away).
2. The hub runs and previews phones without admin rights. To make the
   **webcam** available to other apps, open *Settings → Webcam driver →
   Install* once: one Windows admin prompt (Windows only loads camera
   drivers registered for all users). *Remove* undoes it; *Update* appears
   when a new hub version carries a newer driver.
3. On the phone: open LensLink (iPhone) or Phone Camera (Android). The hub
   finds it on the same Wi-Fi and adds it.

Windows 11 is required (it provides the virtual-camera API).

## What you can do

- **Several phones**, one on air; the tray menu switches too. Switching is
  seamless: the old picture stays until the new phone's first frame.
- **Controls per phone app**, everything that app supports:
  - *LensLink*: lens, zoom, flashlight, reframe, green screen, resolution,
    frame rate, codec, colour (SDR/HLG/Log), bitrate, stabilization, frame
    guides, anti-flicker, exposure, ISO, shutter, white balance, tint,
    focus, remote start/pause/stop.
  - *Phone Camera (Android)*: lens (ultra wide, main, 2×, front), zoom,
    flashlight, exposure, manual ISO/shutter that keep 60 fps, focus,
    exposure & colour lock, white balance presets, warmth, tint,
    saturation, contrast, hue, green screen (done on the phone),
    stabilization, resolution, frame rate up to 60, H.264/HEVC, bitrate,
    and **anti-flicker for any light**: it tries shutter speeds against
    your lights (LED panels pulse at their own rate, not 50/60 Hz) and
    keeps the one with the least rolling.
- **Camera profiles** per phone: save the current settings under a name
  ("Night softbox"), apply or delete them later.
- **Rotate, mirror, flip** any phone's picture (done on the PC's GPU, free).
- **Tray**: closing the window keeps the hub in the notification area;
  *Start with Windows* starts it there.

## Phone Camera for Android

Install the APK from the release (allow installs from your browser or file
app when asked). It keeps streaming with the screen off or the phone
locked, dims itself after a while without touches (*Screen* tab), and has
a pure-black screen mode to keep the phone cool. Details and its protocol:
[`android/README.md`](android/README.md).

## Build

```powershell
cargo build --release          # hub: target\release\PhoneCameraHub.exe (the webcam driver is embedded)
cargo test
cd android; .\gradlew assembleRelease   # Android app (JDK 17 + Android SDK)
.\build.ps1 -Version 0.2.0 -Publish     # release: installer, update packages, APK
```

| Path | What |
|------|------|
| `app/` | The hub: Slint UI (Fluent style), phone protocols, GPU decode, preview, tray, updates. |
| `vcam/` | `lenslink_vcam.dll`: the Media Foundation media source the Windows Frame Server loads for the virtual camera. |
| `common/shm.rs` | Shared-memory frame channel between the two. |
| `android/` | Phone Camera, the Android app (Kotlin, Camera2, OpenGL, MediaCodec). |
| `tools/` | Stand-in phones for testing without a device. |

Not included: audio (a webcam carries video only) and the apps' own
"camera settings" dialogs (use the hub's controls).

## License

GPL-3.0-or-later (see `LICENSE`). The LensLink protocol follows LensLink's
`docs/PROTOCOL.md` (GPL-2.0-or-later); the Android protocol is compatible
with CameraPhone's HTTP API.
