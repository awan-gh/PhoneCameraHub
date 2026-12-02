# Build a release: the hub's per-user installer (Velopack: no admin, auto-updates
# from GitHub Releases) and the Android app's APK.
# Usage: ./build.ps1 -Version 0.2.0 [-Publish]   (Publish uploads to GitHub Releases with your gh login)
param([Parameter(Mandatory)][string]$Version, [switch]$Publish)
# Native tools write progress to stderr; check exit codes instead.
function Check { if ($LASTEXITCODE -ne 0) { throw "step failed ($LASTEXITCODE)" } }
if (-not (Get-Command vpk -ErrorAction SilentlyContinue)) { dotnet tool install -g vpk }

# Version: the hub's package (first `version =` line only) and the Android app.
$toml = Get-Content app/Cargo.toml -Raw
[IO.File]::WriteAllText("$PWD/app/Cargo.toml", ([regex]'(?m)^version = ".*"').Replace($toml, "version = `"$Version`"", 1))
$gradle = Get-Content android/app/build.gradle.kts -Raw
$parts = $Version.Split('.') | ForEach-Object { [int]$_ }
$code = $parts[0] * 10000 + $parts[1] * 100 + $parts[2]
$gradle = ([regex]'versionCode = \d+').Replace($gradle, "versionCode = $code", 1)
$gradle = ([regex]'versionName = ".*"').Replace($gradle, "versionName = `"$Version`"", 1)
[IO.File]::WriteAllText("$PWD/android/app/build.gradle.kts", $gradle)

# Hub (one exe; the webcam driver is embedded in it).
cargo build --release -p lenslink-webcam 2>&1 | Out-Host; Check
Remove-Item dist -Recurse -ErrorAction SilentlyContinue; New-Item -ItemType Directory dist | Out-Null
Copy-Item target/release/PhoneCameraHub.exe dist/
vpk pack --packId PhoneCameraHub --packVersion $Version --packDir dist --mainExe PhoneCameraHub.exe --packTitle "Phone Camera Hub" --runtime win-x64 --icon app/ui/icon.ico --outputDir releases 2>&1 | Out-Host; Check

# Android app (needs JDK 17 and the Android SDK; see android/README.md).
Push-Location android
if (-not $env:JAVA_HOME) { $env:JAVA_HOME = (Get-ChildItem "C:\Program Files\Microsoft\jdk-17*" | Select-Object -First 1).FullName }
./gradlew.bat assembleRelease --console=plain -q 2>&1 | Out-Host; Check
Pop-Location
$apk = "releases/PhoneCamera-Android-$Version.apk"
Copy-Item android/app/build/outputs/apk/release/app-release.apk $apk

if ($Publish) {
  vpk upload github --repoUrl https://github.com/awan-gh/PhoneCameraHub --token (gh auth token) --publish --releaseName "Phone Camera Hub $Version" --tag "v$Version" --outputDir releases 2>&1 | Out-Host; Check
  gh release upload "v$Version" $apk --repo awan-gh/PhoneCameraHub --clobber 2>&1 | Out-Host; Check
}
