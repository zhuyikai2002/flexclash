// ============================================================================
// commands/updater.rs — Update check / download / install facade.
//
// Thin typed wrapper around `tauri-plugin-updater`. The frontend calls
// `check_update()` / `download_update()` / `install_update()` instead of
// reaching into the plugin directly, which is what lets the UI own a real
// state machine (CHECKING -> AVAILABLE -> DOWNLOADING -> READY_TO_RESTART)
// rather than the plugin's all-in-one `download_and_install`.
//
// Download progress is broadcast as `updater://progress` with a *cumulative*
// `{ downloaded, total }`. The plugin's `download` callback hands us per-chunk
// lengths (`chunk.len()`), so the accumulation happens here — emitting the raw
// chunk length would show a wildly wrong percentage.
// ============================================================================

use std::sync::Mutex;

use serde::Serialize;
use specta::Type;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::{Update, UpdaterExt};

pub const UPDATER_PROGRESS: &str = "updater://progress";

/// How this build of FlexClash was installed. The in-app updater can only
/// replace the binary when we own the file — i.e. when running from a
/// self-contained AppImage. Installs owned by the system package manager
/// (`/usr/bin` from pacman/dpkg/rpm) are root-owned and *must* be updated
/// through that package manager instead; attempting to overwrite them fails
/// with a permission error and, worse, leaves the sidecar torn down.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum UpdateMode {
    /// Running as an AppImage — the in-app updater may replace the bundle.
    SelfUpdate,
    /// Installed via a distro package manager — delegate to it.
    SystemManaged,
}

/// Decide whether in-app self-update is legal for this process.
///
/// The AppImage runtime exports `APPIMAGE` pointing at the bundle; that is the
/// only layout where the updater owns the executable. Everything else on
/// Linux/macOS is assumed package-managed. Windows installs are all
/// self-updating (NSIS/MSI own the per-user install dir).
#[tauri::command]
#[specta::specta]
pub fn update_mode() -> UpdateMode {
    if cfg!(target_os = "windows") {
        // NSIS/MSI install into a per-user dir the updater owns outright.
        return UpdateMode::SelfUpdate;
    }
    // Elsewhere the AppImage runtime is the only layout we own the binary in;
    // anything else (distro packages under /usr/bin) belongs to the package
    // manager. `cfg!` keeps this a single expression so clippy never sees an
    // unreachable/duplicate block on either platform.
    if std::env::var_os("APPIMAGE").is_some() {
        UpdateMode::SelfUpdate
    } else {
        UpdateMode::SystemManaged
    }
}

/// True when this process may safely replace its own executable.
///
/// Kept platform-agnostic (it just reads `update_mode()`) so the refusal guard
/// in `install_update` is a single shared branch rather than two cfg-gated
/// copies that clippy has to reason about separately per target.
fn can_self_update() -> bool {
    update_mode() == UpdateMode::SelfUpdate
}

/// Error text shown to package-manager users instead of a bare permission
/// failure. Kept in one place so the UI and logs agree.
///
/// Unconditional on purpose: the guard that references it is reachable on
/// every platform (`can_self_update()` is a runtime check), and gating the
/// constant instead made Windows builds treat it as dead code under
/// `clippy -D warnings`.
const SYSTEM_MANAGED_HINT: &str =
    "this build was installed by your system package manager, so it cannot update itself; \
     please upgrade through it instead (e.g. `yay -Syu flexclash-bin` on Arch, \
     `sudo apt upgrade` / `sudo dnf upgrade`) and restart FlexClash";

/// Lightweight update descriptor pushed to the UI.
#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    /// Version announced by the remote feed (e.g. "0.5.0").
    pub version: String,
    /// Version currently installed in this build.
    pub current_version: String,
    /// Release body / notes, if the feed carries them.
    pub body: Option<String>,
}

/// Holds the verified installer between `download_update` and
/// `install_update`, so the UI can sit in `READY_TO_RESTART` until the user
/// explicitly confirms. `Update` is `Send + Sync` (its closure fields are all
/// `Arc<dyn Fn(...) + Send + Sync>`), so the tuple is safe inside managed
/// state. `install` needs the original `Update` (extract path, NSIS args,
/// on_before_exit), which is why the handle travels with the bytes.
#[derive(Default)]
pub struct PendingUpdate(pub Mutex<Option<(Update, Vec<u8>)>>);

/// Check GitHub's update feed for a newer release. Returns `None` when the
/// current version is already the latest. Network failures are surfaced as
/// readable errors — never panics, never crashes the renderer.
#[tauri::command]
#[specta::specta]
pub async fn check_update(app: AppHandle) -> Result<Option<UpdateInfo>, String> {
    let updater = app.updater().map_err(|e| e.to_string())?;
    match updater.check().await {
        Ok(Some(u)) => Ok(Some(UpdateInfo {
            version: u.version,
            current_version: u.current_version,
            body: u.body,
        })),
        Ok(None) => Ok(None),
        Err(e) => Err(format!("update check failed: {e}")),
    }
}

/// Download (and signature-verify) the latest update, but do NOT install it.
/// The verified bytes are parked in `PendingUpdate` for a later
/// `install_update` call. Progress is emitted as `updater://progress` with a
/// cumulative `{ downloaded, total }`; `total` may be null until the server
/// reports a content length.
#[tauri::command]
#[specta::specta]
pub async fn download_update(
    app: AppHandle,
    state: State<'_, PendingUpdate>,
) -> Result<UpdateInfo, String> {
    let updater = app.updater().map_err(|e| e.to_string())?;
    let update = updater
        .check()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no update available".to_string())?;

    let info = UpdateInfo {
        version: update.version.clone(),
        current_version: update.current_version.clone(),
        body: update.body.clone(),
    };

    // The plugin's on_chunk gives `chunk.len()` — a per-chunk length, not a
    // running total. Accumulate so the emitted `downloaded` is monotonic.
    let mut downloaded: u64 = 0;
    let bytes = update
        .download(
            |chunk_len, content_len| {
                downloaded += chunk_len as u64;
                let _ = app.emit(
                    UPDATER_PROGRESS,
                    serde_json::json!({
                        "downloaded": downloaded,
                        "total": content_len,
                    }),
                );
            },
            || {
                // All bytes received and verified; awaiting the user's go.
            },
        )
        .await
        .map_err(|e| format!("download failed: {e}"))?;

    *state.0.lock().expect("pending-update mutex poisoned") = Some((update, bytes));
    Ok(info)
}

/// Install the update downloaded by `download_update`, then let the updater
/// relaunch the app. On Windows `Update::install` runs `ShellExecuteW` and
/// then `std::process::exit(0)`, which *skips* the window-close hook in
/// `core::shutdown` — so we perform the sidecar teardown ourselves, right
/// here, before the installer launches. The NSIS `NSIS_HOOK_PREINSTALL`
/// taskkill is the belt-and-suspenders net on top of this clean shutdown.
#[tauri::command]
#[specta::specta]
pub async fn install_update(app: AppHandle, state: State<'_, PendingUpdate>) -> Result<(), String> {
    // (0) Refuse *before* touching the sidecar. Tearing mihomo down and only
    //     then discovering the binary is root-owned is what used to strand
    //     users with no proxy and a misleading "dns resolve failed" symptom.
    //     Drop the parked bytes too so the UI can't retry into the same wall.
    //
    //     Windows installs always own their install dir, so the guard is a
    //     no-op there; `cfg!` inside keeps a single code path for both
    //     platforms instead of making clippy prove the same thing twice.
    if !can_self_update() {
        let _ = state.0.lock().map(|mut p| p.take());
        return Err(format!("install failed: {SYSTEM_MANAGED_HINT}"));
    }

    let (update, bytes) = state
        .0
        .lock()
        .expect("pending-update mutex poisoned")
        .take()
        .ok_or_else(|| "no downloaded update to install".to_string())?;

    // (1) Restore the system proxy before the sidecar dies (same ordering as
    //     core::shutdown's real-exit path), so no ERR_PROXY_CONNECTION_FAILED.
    let _ = crate::proxy::disable_system_proxy();
    // (2) Graceful sidecar stop, then the taskkill fallback.
    if let Some(handle) = app.try_state::<crate::core::sidecar::SidecarHandle>() {
        let _ = crate::core::sidecar::stop(handle.inner().clone());
    }
    crate::core::sidecar::hard_cleanup();

    // (2b) Nothing may still own the installed `mihomo.exe` when the installer
    //      runs: an elevated leftover holds the file mapped and Windows refuses
    //      the overwrite with `Error opening file for writing`, which leaves the
    //      user staring at a half-finished setup dialog. `hard_cleanup` above is
    //      a non-elevated sweep, so anything still alive needs one UAC prompt —
    //      and if it still survives, abort *here* (with the sidecar revived)
    //      instead of letting the installer fail on a locked file.
    if let Err(e) = crate::core::elevate::retire_kernel_for_install() {
        revive_sidecar(&app).await;
        return Err(format!("install failed: {e}"));
    }

    match update.install(bytes) {
        Ok(()) => Ok(()),
        // (3) The swap can still fail (disk full, signature race, read-only
        //     filesystem). On Linux/macOS `install` returns instead of exiting,
        //     so the kernel is already dead — bring it back before surfacing
        //     the error, otherwise the user loses networking and reads it as a
        //     DNS fault rather than an update fault.
        Err(e) => {
            revive_sidecar(&app).await;
            Err(format!("install failed: {e}"))
        }
    }
}

/// Best-effort sidecar resurrection after a failed self-update.
///
/// The sidecar handle stays in managed state (only the child died), so a plain
/// `start` restores proxying with the *current* binary — which is exactly what
/// we want, since the new one never made it to disk.
async fn revive_sidecar(app: &AppHandle) {
    if let Some(handle) = app.try_state::<crate::core::sidecar::SidecarHandle>() {
        let handle = handle.inner().clone();
        // Let the old socket release the port before rebinding.
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        if let Err(e) = crate::core::sidecar::start(app, handle).await {
            eprintln!("[updater] sidecar revive after failed install failed: {e}");
        }
    }
}
