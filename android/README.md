# Phone Camera (Android)

Turns an Android phone into a webcam for **Phone Camera Hub** (the Windows
app in `D:\Claude\lenslink-webcam`). Open the app, and the hub on the same
Wi-Fi finds it by itself: no PIN, no setup.

- Camera2 → OpenGL (turns the picture upright for however the phone is
  held, green screen) → hardware H.264/HEVC encoder → the PC.
- Lenses: the Pixel exposes one camera per side to apps, so lenses are zoom
  presets: `.5` (ultra wide), `1`, `2`. Front/back switch without
  restarting the stream.
- Green screen runs on the phone (ML Kit selfie segmentation + a shader), so
  the PC does no extra work.
- Anti-flicker: **Any light** measures how fast the lights pulse (LED panels
  run their own rate, e.g. ~670 Hz, not 50/60 Hz) from the moving bands and
  the sensor's readout time, tries pulse counts and rates around it, and keeps
  the shutter that leaves the least banding; brightness then follows the
  scene through ISO. Also Mains / 50 / 60 Hz / Off.
- Lock exposure & colour (stops brightness pumping), manual ISO and shutter
  that keep the frame rate, focus, exposure, flashlight, stabilization.
- Runs as a camera foreground service: keeps streaming with the screen off
  or the phone locked; holds a low-latency Wi-Fi lock while streaming.
- Dark screen: all black, bars hidden, lowest backlight; double-tap to wake.

## Protocol

HTTP on port 4748, compatible with CameraPhone's `/v1` API (so the hub's
CameraPhone code drives it), plus:

| Request | What |
|---|---|
| `GET /v1/capabilities` | `"app": "PhoneCamera"`, lenses (`back`/`front`) with zoom, ISO, exposure ranges, sizes and frame rates |
| `GET /v1/state` | live settings, `fps`, `mbps`, `streaming`, `onAir` |
| `GET /v1/stream?lens=back&res=1920x1080&fps=60&codec=hevc&bitrate=0` | `CP` packets (16-byte header), keyframes with parameter sets |
| `PATCH /v1/control` | any of `facing zoom torch ev aeAuto iso shutterNs afAuto focus antibanding greenScreen stabilization` |
| `PUT /v1/tally` | `{"state":"live"}` draws the red border |

Discovery: UDP beacon on 4749 (`CAMPHONE_HERE_V1|4748|…`) and mDNS
`_cameraphone._tcp`.

## Build and install

```powershell
$env:JAVA_HOME = "C:\Program Files\Microsoft\jdk-17.0.21.103-hotspot"
.\gradlew assembleRelease
D:\Claude\android-sdk\platform-tools\adb.exe install -r -g app\build\outputs\apk\release\app-release.apk
```

The SDK lives in `D:\Claude\android-sdk` (`local.properties`). Release builds
are signed with the debug key so they install without a keystore.
