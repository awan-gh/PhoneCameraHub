//! Updates from GitHub Releases via Velopack (per-user install, no admin).
//! A new version downloads in the background and installs when the hub
//! exits (or at its next start); "Check now" in Settings does it at once.

use crate::ui::{UiMsg, post};
use velopack::{UpdateCheck, UpdateManager, sources::GithubSource};

pub const REPO: &str = "https://github.com/awan-gh/PhoneCameraHub";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

fn manager() -> Result<UpdateManager, String> {
    UpdateManager::new(GithubSource::new(REPO, None, false), None, None)
        .map_err(|_| "Updates work in the installed app (not a copied or dev build).".to_string())
}

/// Checks (and downloads) in the background; the result comes back as UiMsg::Update.
pub fn check(manual: bool) {
    std::thread::spawn(move || {
        let say = |s: String| post(UiMsg::Update(s));
        let um = match manager() {
            Ok(m) => m,
            Err(e) => {
                if manual {
                    say(e);
                }
                return;
            }
        };
        if manual {
            say("Checking…".into());
        }
        match um.check_for_updates() {
            Ok(UpdateCheck::UpdateAvailable(info)) => {
                let v = info.TargetFullRelease.Version.clone();
                say(format!("Downloading version {v}…"));
                match um.download_updates(&info, None) {
                    Ok(()) => {
                        if manual {
                            // Asked for it: restart into the new version now.
                            let _ = um.apply_updates_and_restart(&info.TargetFullRelease);
                        }
                        say(format!("Version {v} downloaded: it installs when the hub exits."));
                    }
                    Err(e) => say(format!("Download failed: {e}")),
                }
            }
            Ok(_) => say(format!("Up to date ({VERSION}).")),
            Err(e) => {
                if manual {
                    say(format!("Couldn't check: {e}"));
                }
            }
        }
    });
}

/// At startup: an update downloaded earlier (PC shut down before it
/// installed) is applied now; relaunches into it.
pub fn install_pending_at_startup() {
    let Ok(um) = manager() else { return };
    if let Some(asset) = um.get_update_pending_restart() {
        let _ = um.apply_updates_and_restart(&asset);
    }
}

/// On exit: hand a downloaded update to the installer (it waits for us to close).
pub fn install_on_exit() {
    let Ok(um) = manager() else { return };
    if let Some(asset) = um.get_update_pending_restart() {
        let _ = um.wait_exit_then_apply_updates(&asset, true, false, Vec::<String>::new());
    }
}
