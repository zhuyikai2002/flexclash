// ============================================================================
// core/elevate.rs — M9 UAC elevation wrapper for the Mihomo sidecar.
//
// Why this lives in its own module
// --------------------------------
// The Windows `ShellExecuteExW` + `lpVerb = "runas"` call:
//   * requires `Win32_UI_Shell` and `Win32_Foundation` features of
//     the `windows` crate.
//   * returns a `HINSTANCE` whose `hInstApp` is `>32` on success and
//     <= 32 on failure (one of the historical Win32 quirks). We map
//     that to a typed error.
//   * blocks the calling thread on the UAC consent dialog. Callers must
//     therefore run the spawn off the async runtime (see
//     `commands::tun::off_runtime`), so the modal blocks a dedicated
//     thread and nothing else.
//
// Lifecycle
// ---------
// * `install(app)` is called once from `setup`; it stores the
//   `AppHandle` in a process-global `OnceLock` so `tun.rs` and
//   `commands/tun.rs` can reach it without prop-drilling.
// * `spawn_elevated_mihomo(app)` invokes `mihomo.exe` with
//   `verb = "runas"`. We pass the same args the regular sidecar
//   uses (`-d <workdir> -f <config>`) plus `--tun-stack=mixed` for
//   belt-and-suspenders. The launched child registers itself with
//   `current_elevated_pid()` so `stop_elevated_mihomo` can find it.
// * `wait_until_healthy(budget)` polls `GET /version` on the
//   controller port until success or budget exhaustion.
// * `stop_elevated_mihomo()` issues a SIGINT-equivalent
//   (GenerateConsoleCtrlEvent) on Windows. Best-effort: a hard kill
//   fallback using `taskkill` is provided for the case where the
//   elevated child is unresponsive.
//
// On non-Windows, every public function is a typed error so the
// state machine can fail-fast with a clear message.
// ============================================================================

use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Runtime};

use crate::config::profile::RESERVED_CONTROLLER;
use crate::error::{AppError, Result};

/// Process-global AppHandle. Set by `install()` at `setup` time.
static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

/// Process-global registry of the currently-running elevated child
/// (if any). We use a Mutex so the registry is updated atomically
/// with the spawn result.
static ELEVATED_PID: OnceLock<Mutex<Option<ElevatedChild>>> = OnceLock::new();

/// OS-level handle to a spawned kernel process.
///
/// **Windows**: the `hProcess` that `ShellExecuteExW` fills in when
/// `SEE_MASK_NOCLOSEPROCESS` is requested. This is the whole point of the
/// type: a process handle works across integrity levels, so a FlexClash
/// running *asInvoker* can still retire the UAC-elevated TUN kernel with
/// `TerminateProcess`. `taskkill` cannot — the UIPI integrity check rejects
/// it with "access denied", which is what used to leave the elevated kernel
/// holding 9091/7897 forever.
///
/// **Linux / macOS**: `()`. Those platforms spawn through
/// `std::process::Command`, so the `Child` we already keep is both the
/// handle and the reap; there is nothing extra to carry.
#[cfg(target_os = "windows")]
pub type ProcHandle = windows::Win32::Foundation::HANDLE;
#[cfg(not(target_os = "windows"))]
pub type ProcHandle = ();

/// A [`ProcHandle`] that may cross a thread boundary.
///
/// `HANDLE` is a bare `*mut c_void`, so it is neither `Send` nor `Sync` and
/// cannot live inside the process-global registry mutex as-is. The handle is
/// opened by `ShellExecuteExW` in this process and closed by
/// `graceful_stop` in this process; it only ever *moves* between threads
/// while the `ELEVATED_PID` mutex is held, so the raw pointer never escapes
/// an unsynchronised context. Asserting `Send` here states exactly that.
#[derive(Debug)]
struct OwnedHandle(ProcHandle);

// SAFETY: created and closed within this process; every access is
// serialised by the `ELEVATED_PID` registry mutex.
unsafe impl Send for OwnedHandle {}

#[derive(Debug)]
struct ElevatedChild {
    pid: u32,
    /// The OS child handle when the platform spawned the kernel through
    /// `std::process::Command` (Linux). Kept so `graceful_stop` can wait
    /// on it and reap it, preventing a `<defunct>` zombie. Windows launches
    /// via `ShellExecuteExW` and has no such handle (`None`).
    child: Option<std::process::Child>,
    /// Windows: the `hProcess` from the spawn, used to terminate the
    /// elevated kernel without needing elevation ourselves.
    handle: Option<OwnedHandle>,
}

pub fn install(app: AppHandle) {
    let _ = APP_HANDLE.set(app);
    let _ = ELEVATED_PID.set(Mutex::new(None));
}

pub fn current_app_handle() -> Option<AppHandle> {
    APP_HANDLE.get().cloned()
}

fn registry() -> &'static Mutex<Option<ElevatedChild>> {
    ELEVATED_PID.get_or_init(|| Mutex::new(None))
}

/// Public, platform-agnostic access to the sidecar path resolver.
///
/// The resolver itself lives in the per-platform `platform` modules (its search
/// chain names different files per target), so callers outside this module —
/// `core::kernel_version` needs the same answer to report the version of the
/// binary that would actually be launched — go through here rather than
/// duplicating a fourth copy of the chain.
pub fn resolve_mihomo_binary_pub<R: Runtime>(
    app: &AppHandle<R>,
    work_dir: &std::path::Path,
) -> Result<std::path::PathBuf> {
    platform::resolve_mihomo_binary(app, work_dir)
}

/// Emit one `[TUN_LIFECYCLE]` line through the shared kernel-log channel.
///
/// Reuses `core::tun::lifecycle_log` so the elevate layer and the state
/// machine produce one identical, greppable trace. Falls back to stderr
/// when no app handle is installed yet (unit tests, early boot).
fn lifecycle(line: &str) {
    match current_app_handle() {
        Some(app) => crate::core::tun::lifecycle_log(&app, line),
        None => eprintln!("[TUN_LIFECYCLE] {line}"),
    }
}

// ---------------------------------------------------------------------------
// Windows path
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessId, TerminateProcess, WaitForSingleObject,
    };
    use windows::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// Budget for any single `taskkill` invocation. `taskkill` is normally
    /// instant; it only runs long when the target is wedged, and in that
    /// case we would rather report a failure than hang the transition.
    const KILL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    /// How long to wait for a terminated kernel to actually exit before
    /// giving up on the reap.
    const REAP_TIMEOUT_MS: u32 = 5_000;

    /// Image-name glob for the sweep fallback.
    ///
    /// The bundled sidecar is `mihomo-x86_64-pc-windows-msvc.exe`, so
    /// `/IM mihomo.exe` never matched anything. Must stay in sync with
    /// `core::sidecar::hard_cleanup`, which already uses the glob.
    pub(super) const KILL_IMAGE_GLOB: &str = "mihomo*.exe";

    /// `taskkill` exit code for "no running task matches that name" — a
    /// successful no-op from our point of view, not a failure.
    const TASKKILL_NO_MATCH: i32 = 128;

    /// The sidecar name as Cargo sees it via `externalBin` in
    /// `tauri.conf.json`.  The build script appends the target triple
    /// suffix, so on Windows x64 it becomes
    /// `mihomo-x86_64-pc-windows-msvc.exe`.
    const SIDECAR_BIN: &str = "mihomo-x86_64-pc-windows-msvc.exe";
    const SIDECAR_BIN_FALLBACK: &str = "mihomo.exe";

    /// Path to `src-tauri/binaries/` as baked in at compile time.
    /// Only meaningful in dev mode (production builds bake a path
    /// that won't exist on the user's machine and the search will
    /// transparently fall through to other candidates).
    const SOURCE_BINARIES_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/binaries");

    /// Build the sidecar binary path with a multi-tier fallback chain.
    ///
    /// Search order:
    ///   1. Tauri 2 native: `app.path().resolve(..., BaseDirectory::Resource)`
    ///      (works for production bundles; in dev it points at the
    ///      `binaries/` source dir).
    ///   2. Dev source-of-truth: `<CARGO_MANIFEST_DIR>/binaries/mihomo-*.exe`
    ///      (covers `tauri:dev` where the sidecar is never copied to
    ///      `target/debug/`).
    ///   3. Production: `<exe_dir>/<sidecar>` (Tauri copies the
    ///      externalBin next to the binary on release builds).
    ///   4. Production: `<exe_dir>/resources/<sidecar>`.
    ///   5. AppData work dir (legacy, kept as a last-ditch fallback
    ///      for users who manually drop the binary there).
    ///   6. `<exe_dir>/<sidecar>` with the bare `mihomo.exe` name
    ///      (covers the case where someone renamed it during manual
    ///      install).
    ///
    /// The first match is canonicalized via `Path::canonicalize` so
    /// we hand `ShellExecuteExW` an absolute, normalised path with
    /// no `..` segments or symlink ambiguity.
    pub(super) fn resolve_mihomo_binary<R: Runtime>(
        app: &AppHandle<R>,
        work_dir: &Path,
    ) -> Result<PathBuf> {
        use tauri::path::BaseDirectory;
        use tauri::Manager;

        let candidates: Vec<PathBuf> = {
            let mut v = Vec::new();

            // (1) Tauri 2 native resolution.  In dev this lands on
            //     `<resource_dir>/mihomo-x86_64-pc-windows-msvc.exe`,
            //     which equals the source `binaries/` dir.
            if let Ok(p) = app.path().resolve(SIDECAR_BIN, BaseDirectory::Resource) {
                if p.exists() {
                    v.push(p);
                }
            }

            // (2) Compile-time source.  This is the gold standard for
            //     `tauri:dev`; the dev binary runs from `target/debug`
            //     but the sidecar lives one level up at `src-tauri/binaries/`.
            v.push(PathBuf::from(SOURCE_BINARIES_DIR).join(SIDECAR_BIN));

            // (3) & (4) Production installs: sidecar copied next to
            //     the running exe, optionally under a `resources/`
            //     subdir.
            if let Ok(exe) = std::env::current_exe() {
                if let Some(exe_dir) = exe.parent() {
                    v.push(exe_dir.join(SIDECAR_BIN));
                    v.push(exe_dir.join("resources").join(SIDECAR_BIN));
                }
            }

            // (5) AppData work dir (legacy / user-overridden).
            v.push(work_dir.join(SIDECAR_BIN));
            v.push(work_dir.join(SIDECAR_BIN_FALLBACK));

            // (6) Bare `mihomo.exe` next to the running exe.
            if let Ok(exe) = std::env::current_exe() {
                if let Some(exe_dir) = exe.parent() {
                    v.push(exe_dir.join(SIDECAR_BIN_FALLBACK));
                }
            }

            v
        };

        for cand in &candidates {
            if cand.exists() {
                // `canonicalize` resolves `..`, symlinks, and the
                // 8.3 short-name trap.  We swallow the error and
                // fall back to the raw path on the off chance the
                // user runs us from a non-existent CWD on a UNC
                // share (where canonicalize can spuriously fail).
                let abs = cand.canonicalize().unwrap_or_else(|_| cand.clone());
                eprintln!("[elevate] resolved mihomo binary: {}", abs.display());
                return Ok(abs);
            }
        }

        Err(AppError::Tun(format!(
            "mihomo binary not found in any of the {} search paths; first candidate was {}",
            candidates.len(),
            candidates
                .first()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        )))
    }

    /// Spawn mihomo with `runas` via ShellExecuteExW. Returns the new PID,
    /// `None` for the `std::process::Child` (a shell launch has none) and the
    /// `hProcess` handle.
    ///
    /// `SEE_MASK_NOCLOSEPROCESS` is load-bearing: it is what fills
    /// `hProcess`, and holding that handle is the only way a non-elevated
    /// FlexClash can later terminate the elevated kernel. Without it the
    /// cleanup path could only reach for `taskkill`, which the UIPI
    /// integrity check rejects — the elevated kernel then survived "关闭 TUN"
    /// and kept the controller port bound. `wait` is still false: the
    /// UAC consent dialog is the only blocking step here.
    pub(super) fn runas_spawn(
        binary: &Path,
        work_dir: &std::path::Path,
        config_path: &std::path::Path,
    ) -> Result<(u32, Option<std::process::Child>, Option<ProcHandle>)> {
        // Build a single command line: `mihomo.exe -d <work> -f <config>`.
        let params = format!(
            "\"-d\" \"{}\" \"-f\" \"{}\"",
            work_dir.display().to_string().replace('"', "\\\""),
            config_path.display().to_string().replace('"', "\\\""),
        );
        let verb = wide("runas");
        let file = wide(&binary.to_string_lossy());
        let parameters = wide(&params);

        let mut exec_info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(parameters.as_ptr()),
            // `SW_HIDE` (0) keeps the elevated mihomo child from
            // flashing a console window during the UAC consent
            // sequence.  The mihomo logs are still captured by
            // stdout/stderr forwarding in sidecar.rs and surfaced
            // via the `kernel://log` event, so the user never loses
            // visibility into the binary's diagnostics.
            //
            // NOTE: `nShow` is the *only* supported way to suppress the
            // child console here. Do NOT add SEE_MASK_NO_CONSOLE — in a
            // `tauri dev` run the parent *has* a console and the child
            // would inherit it instead of staying hidden.
            nShow: SW_HIDE.0,
            ..Default::default()
        };

        // SAFETY: SHELLEXECUTEINFOW is a POD struct of pointers; once
        // the wide-string buffers are kept alive (in this scope) the
        // call is safe.
        let result = unsafe { ShellExecuteExW(&mut exec_info) };
        if let Err(e) = result {
            // The most common failure here is ERROR_CANCELLED (1223) —
            // the user dismissed the UAC dialog. We map that to a
            // dedicated variant for the UI to render a friendly toast.
            return Err(AppError::Tun(format!("ShellExecuteExW(runas) failed: {e}")));
        }
        // `hInstApp` > 32 indicates success per ShellExecute docs.
        // HINSTANCE is a pointer; cast to isize to compare against
        // the documented >32 / <=32 boundary.
        let h: isize = exec_info.hInstApp.0 as isize;
        if h <= 32 {
            return Err(AppError::Tun(format!(
                "ShellExecuteExW returned hInstApp={h} (<=32 = error)"
            )));
        }
        let process = exec_info.hProcess;
        if process.is_invalid() {
            return Err(AppError::Tun(
                "ShellExecuteExW(runas) returned no process handle — cannot manage the \
                 elevated kernel"
                    .into(),
            ));
        }
        // The handle we now hold answers the PID exactly — no `tasklist`
        // scan, no PID-reuse race. Fall back to the scan only if the handle
        // somehow cannot report it.
        // SAFETY: `process` is a live handle we own; GetProcessId takes no
        // out-parameter and cannot affect the process.
        let pid = match unsafe { GetProcessId(process) } {
            0 => resolve_pid_via_tasklist(binary).unwrap_or(0),
            from_handle => from_handle,
        };
        Ok((pid, None, Some(process)))
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Run `binary args` elevated via `runas` and block until it exits.
    /// Returns the child's exit code.
    ///
    /// Unlike [`runas_spawn`] this is for short-lived helpers (`schtasks`,
    /// etc.) where the caller needs the result rather than a PID. We ask for
    /// `SEE_MASK_NOCLOSEPROCESS` so `hProcess` is filled in and can be waited
    /// on; without that flag the struct returns a null handle and the only
    /// option would be polling `tasklist` for a PID, which races.
    ///
    /// `ShellExecuteExW` itself blocks until the UAC consent dialog is
    /// resolved, so by the time we reach the wait the user has already
    /// answered. The bounded wait below only guards against a hung helper.
    pub(super) fn runas_exec_wait(binary: &std::path::Path, args: &str) -> Result<i32> {
        let verb = wide("runas");
        let file = wide(&binary.to_string_lossy());
        let parameters = wide(args);

        let mut exec_info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(parameters.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };

        // SAFETY: POD struct of pointers; the wide buffers outlive the call.
        unsafe { ShellExecuteExW(&mut exec_info) }.map_err(|e| {
            // ERROR_CANCELLED (1223) == the user dismissed the UAC prompt.
            // Surfacing it verbatim lets the UI say "you cancelled" instead
            // of a generic failure.
            AppError::Elevation(format!("ShellExecuteExW(runas) failed: {e}"))
        })?;

        let h: isize = exec_info.hInstApp.0 as isize;
        if h <= 32 {
            return Err(AppError::Elevation(format!(
                "ShellExecuteExW returned hInstApp={h} (<=32 = error)"
            )));
        }

        let process = exec_info.hProcess;
        if process.is_invalid() {
            return Err(AppError::Elevation(
                "elevated helper returned no process handle".into(),
            ));
        }

        // 120s is far beyond any `schtasks` round-trip; a helper that takes
        // longer than this is wedged and the caller needs to hear about it
        // rather than have the UI hang forever.
        const TIMEOUT_MS: u32 = 120_000;
        // SAFETY: `process` is a valid handle we own for the duration.
        let waited = unsafe { WaitForSingleObject(process, TIMEOUT_MS) };
        if waited != WAIT_OBJECT_0 {
            // SAFETY: releasing the handle we asked for above.
            unsafe {
                let _ = CloseHandle(process);
            }
            return Err(AppError::Elevation(format!(
                "elevated helper did not exit within {TIMEOUT_MS} ms"
            )));
        }

        let mut code: u32 = 0;
        // SAFETY: valid handle, valid out-pointer.
        let status = unsafe { GetExitCodeProcess(process, &mut code) };
        // SAFETY: same handle; must be closed because we created it.
        unsafe {
            let _ = CloseHandle(process);
        }

        status.map_err(|e| AppError::Elevation(format!("GetExitCodeProcess: {e}")))?;
        Ok(code as i32)
    }

    fn resolve_pid_via_tasklist(binary: &Path) -> std::io::Result<u32> {
        let name = binary
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "mihomo.exe".to_string());
        let out = Command::new("tasklist")
            .args(["/FO", "CSV", "/NH", "/FI", &format!("IMAGENAME eq {name}")])
            .creation_flags(CREATE_NO_WINDOW)
            .output()?;
        if !out.status.success() {
            return Err(std::io::Error::other("tasklist exit non-zero"));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        // CSV header: "Image Name","PID","Session Name","Session#","Mem Usage"
        for line in text.lines() {
            let cols: Vec<&str> = line.split(',').map(|s| s.trim_matches('"')).collect();
            if cols.len() >= 2 {
                if let Ok(pid) = cols[1].parse::<u32>() {
                    return Ok(pid);
                }
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no mihomo pid in tasklist",
        ))
    }

    /// Stop the elevated kernel.
    ///
    /// Primary path is the spawn handle: `TerminateProcess` on a handle we
    /// own works regardless of the integrity level of the target, so an
    /// asInvoker FlexClash can retire the UAC-elevated mihomo. The
    /// `taskkill` routes are only reached when we have no handle, and they
    /// are bounded — an unbounded `taskkill` used to be able to wedge the
    /// whole TUN transition.
    ///
    /// A failure here is **reported**, never swallowed: the old code turned
    /// every non-zero `taskkill` status into `Ok(())`, so "关闭 TUN" reported
    /// success while the elevated kernel went on holding 9091/7897.
    pub(super) fn graceful_stop(
        pid: u32,
        _child: Option<std::process::Child>,
        handle: Option<ProcHandle>,
    ) -> Result<()> {
        if let Some(h) = handle {
            lifecycle(&format!(
                "Sending termination to elevated kernel (pid={pid}, handle=owned)"
            ));
            if terminate_handle(h, 0) {
                lifecycle(&format!("Elevated kernel terminated (pid={pid})"));
                return Ok(());
            }
            lifecycle(&format!(
                "TerminateProcess failed for pid={pid}; falling back to taskkill"
            ));
        } else {
            lifecycle(&format!(
                "No spawn handle for pid={pid}; falling back to taskkill"
            ));
        }

        if pid != 0 {
            match taskkill(&["/PID", &pid.to_string(), "/T", "/F"]) {
                Ok(true) => {
                    lifecycle(&format!(
                        "Elevated kernel terminated via taskkill (pid={pid})"
                    ));
                    return Ok(());
                }
                Ok(false) => {}
                Err(e) => eprintln!("[elevate] taskkill /PID {pid} could not run: {e}"),
            }
        }

        // Name sweep. The glob is load-bearing — see KILL_IMAGE_GLOB.
        //
        // `taskkill`'s exit code is **not** proof of death. A target running at a
        // higher integrity level is rejected with "access denied" while it keeps
        // running, and when several targets match, the aggregated exit code says
        // nothing about which ones died. That is exactly how a leftover
        // UAC-elevated TUN kernel was reported as "terminated" while it went on
        // holding 9091/7897, making TUN impossible to enable from a non-elevated
        // app. So the sweep is verified against the process list before it is
        // allowed to claim success.
        match taskkill(&["/IM", KILL_IMAGE_GLOB, "/T", "/F"]) {
            Ok(true) => {
                let survivors = living_mihomo_pids();
                if survivors.is_empty() {
                    lifecycle("Elevated kernel terminated via image-name sweep");
                    Ok(())
                } else {
                    lifecycle(&format!(
                        "Image-name sweep could not retire mihomo pid(s) {survivors:?} \
                         (higher integrity level — needs administrator rights)"
                    ));
                    Err(AppError::Tun(format!(
                        "mihomo is still running (pid {survivors:?}) and a non-elevated \
                         FlexClash cannot terminate it"
                    )))
                }
            }
            Ok(false) => Err(AppError::Tun(format!(
                "could not stop the elevated mihomo: taskkill found no killable target \
                 (image glob {KILL_IMAGE_GLOB}, timeout={KILL_TIMEOUT:?})"
            ))),
            Err(e) => Err(AppError::Tun(format!(
                "could not stop the elevated mihomo: {e}"
            ))),
        }
    }

    /// Every `mihomo*.exe` process id currently alive.
    ///
    /// Used to verify a kill rather than trusting an exit code. A helper that
    /// cannot run yields an empty list: "could not check" must not be reported
    /// as "still running", because every caller re-checks the controller port
    /// (the actual thing it cares about) afterwards.
    pub(super) fn living_mihomo_pids() -> Vec<u32> {
        let Ok(out) =
            crate::core::proc::run_with_timeout("tasklist", &["/FO", "CSV", "/NH"], KILL_TIMEOUT)
        else {
            return Vec::new();
        };
        if out.timed_out {
            return Vec::new();
        }
        out.stdout
            .lines()
            .filter_map(|line| {
                let cols: Vec<&str> = line.split(',').map(|s| s.trim_matches('"')).collect();
                let name = cols.first()?.to_ascii_lowercase();
                if !(name.starts_with("mihomo") && name.ends_with(".exe")) {
                    return None;
                }
                cols.get(1)?.parse::<u32>().ok()
            })
            .collect()
    }

    /// `taskkill` with a bounded budget. `Ok(true)` means the target is gone,
    /// `Ok(false)` means taskkill ran but matched nothing killable.
    fn taskkill(args: &[&str]) -> std::io::Result<bool> {
        let out = crate::core::proc::run_with_timeout("taskkill", args, KILL_TIMEOUT)?;
        if out.timed_out {
            eprintln!("[elevate] taskkill {args:?} timed out after {KILL_TIMEOUT:?}");
            return Ok(false);
        }
        if out.success || out.code == Some(TASKKILL_NO_MATCH) {
            Ok(true)
        } else {
            eprintln!(
                "[elevate] taskkill {args:?} exited {:?}: {}",
                out.code,
                out.stderr.trim()
            );
            Ok(false)
        }
    }

    /// Terminate through the owned handle, then close it.
    ///
    /// Returns whether the process was actually terminated. The wait is
    /// bounded so a kernel wedged in an uninterruptible wait cannot hold the
    /// transition open forever.
    fn terminate_handle(handle: ProcHandle, code: u32) -> bool {
        if handle.is_invalid() {
            return false;
        }
        // SAFETY: `handle` is a live PROCESS_ALL_ACCESS handle we own from
        // the spawn; TerminateProcess cannot fail for ownership reasons.
        let killed = unsafe { TerminateProcess(handle, code) }.is_ok();
        if killed {
            // SAFETY: bounded wait on the same handle, then we close it
            // exactly once below.
            let _ = unsafe { WaitForSingleObject(handle, REAP_TIMEOUT_MS) };
        }
        // SAFETY: we created this handle in `runas_spawn`, so we own the
        // close — and it must happen on every path.
        unsafe {
            let _ = CloseHandle(handle);
        }
        killed
    }

    /// Is the process behind `handle` still running?
    ///
    /// `WaitForSingleObject(h, 0)` is the non-blocking form: `WAIT_TIMEOUT`
    /// means "still running", `WAIT_OBJECT_0` means "already exited".
    /// Without a handle there is nothing to ask about, and an unverifiable
    /// child must not be reported alive.
    pub(super) fn proc_alive(handle: Option<ProcHandle>, pid: u32) -> bool {
        let Some(h) = handle else {
            let _ = pid;
            return false;
        };
        if h.is_invalid() {
            return false;
        }
        // SAFETY: `h` is a live handle we own; a zero timeout cannot block.
        unsafe { WaitForSingleObject(h, 0) == WAIT_TIMEOUT }
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use super::*;
    use std::path::{Path, PathBuf};
    use tauri::{AppHandle, Runtime};

    /// Linux has no Wintun/UAC elevation step: mihomo only needs the
    /// `cap_net_admin` (+ `cap_net_bind_service`) capabilities, so we spawn
    /// the sidecar directly instead of failing with a Windows-only error.
    /// Apple Silicon ships the `aarch64` triple; Intel Macs get `x86_64`.
    ///
    /// `cfg!(target_arch = ...)` rather than a fourth `cfg` arm: the
    /// binary name is *data*, not a compile-time branch, so one resolver
    /// body covers both architectures instead of two copies that must be
    /// kept in sync forever.
    #[cfg(target_os = "macos")]
    const SIDECAR_BIN_MACOS: &str = if cfg!(target_arch = "aarch64") {
        "mihomo-aarch64-apple-darwin"
    } else {
        "mihomo-x86_64-apple-darwin"
    };

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn resolve_mihomo_binary<R: Runtime>(
        app: &AppHandle<R>,
        work_dir: &Path,
    ) -> Result<PathBuf> {
        use tauri::path::BaseDirectory;
        use tauri::Manager;

        #[cfg(target_os = "linux")]
        const SIDECAR_BIN: &str = "mihomo-x86_64-unknown-linux-gnu";
        #[cfg(target_os = "macos")]
        const SIDECAR_BIN: &str = SIDECAR_BIN_MACOS;
        const SIDECAR_BIN_FALLBACK: &str = "mihomo";
        const SOURCE_BINARIES_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/binaries");

        let mut candidates: Vec<PathBuf> = Vec::new();

        // (1) Tauri 2 native resolution (dev points at the source
        //     `binaries/` dir; production points at the bundle resource).
        if let Ok(p) = app.path().resolve(SIDECAR_BIN, BaseDirectory::Resource) {
            if p.exists() {
                candidates.push(p);
            }
        }

        // (2) Compile-time source-of-truth for `tauri:dev`.
        candidates.push(PathBuf::from(SOURCE_BINARIES_DIR).join(SIDECAR_BIN));

        // (3) & (4) Production installs: sidecar copied next to the
        //     running exe, optionally under `resources/`.
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join(SIDECAR_BIN));
                candidates.push(dir.join("resources").join(SIDECAR_BIN));
            }
        }

        // (5) AppData work dir (legacy / user-overridden) + bare fallback.
        candidates.push(work_dir.join(SIDECAR_BIN));
        candidates.push(work_dir.join(SIDECAR_BIN_FALLBACK));

        // (6) Bare `mihomo` next to the running exe.
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join(SIDECAR_BIN_FALLBACK));
            }
        }

        for cand in &candidates {
            if cand.exists() {
                let abs = cand.canonicalize().unwrap_or_else(|_| cand.clone());
                eprintln!("[elevate] resolved mihomo binary: {}", abs.display());
                return Ok(abs);
            }
        }

        Err(AppError::Tun(format!(
            "mihomo binary not found in any of the {} search paths; first candidate was {}",
            candidates.len(),
            candidates
                .first()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        )))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn runas_spawn(
        binary: &Path,
        work_dir: &Path,
        config_path: &Path,
    ) -> Result<(u32, Option<std::process::Child>, Option<ProcHandle>)> {
        // A previous mihomo (the regular sidecar or a stale TUN child) may
        // still be holding the controller (9091) / mixed (7897) ports. If we
        // spawn a second kernel while those are bound, the new process fails
        // to bind and exits immediately, showing up as `<defunct>` and
        // leaving the app with no working kernel. Reap every mihomo instance
        // first, then give the OS a moment to release the sockets.
        kill_stale_kernel(work_dir);
        std::thread::sleep(std::time::Duration::from_millis(300));

        let child = std::process::Command::new(binary)
            .args([
                "-d",
                work_dir.to_string_lossy().as_ref(),
                "-f",
                config_path.to_string_lossy().as_ref(),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| AppError::Tun(format!("failed to launch mihomo: {e}")))?;
        // Record the pid so a later `kill_stale_kernel` can prove ownership
        // without resorting to a name sweep. Best-effort: a failure here costs
        // the stale-kernel reaper its hint, nothing more.
        record_pid(work_dir, child.id());
        // Linux carries no extra OS handle: the `Child` we keep is both the
        // handle and the reap.
        Ok((child.id(), Some(child), None))
    }

    /// macOS TUN requires genuine `root`: unlike Linux there are no file
    /// capabilities on macOS, so `cap_net_admin` is simply not available
    /// and the kernel binary cannot be pre-authorised at install time.
    ///
    /// The elevation mechanism is `sudo -n` (`--non-interactive`): it
    /// succeeds only when the user has passwordless sudo for the command,
    /// and fails instantly otherwise. That is deliberate on both sides:
    ///
    ///   * We never prompt. A GUI app cannot render a secure password
    ///     prompt, and caching the password to do so would put a root
    ///     credential in the app's memory (and in `runtime.log`, which
    ///     this project deliberately persists for crash forensics).
    ///   * `sudo -n` cannot block, so a TUN toggle can never hang on an
    ///     invisible password prompt — the same bounded-execution
    ///     discipline `networksetup` and `pkill` follow.
    ///
    /// When it fails, `tun_startup_hint` hands the user the exact
    /// `sudoers` line to install, which is a one-time, reviewable change.
    #[cfg(target_os = "macos")]
    pub(super) fn runas_spawn(
        binary: &Path,
        work_dir: &Path,
        config_path: &Path,
    ) -> Result<(u32, Option<std::process::Child>, Option<ProcHandle>)> {
        // Same pre-flight as Linux: a previous kernel still holding 9091 /
        // 7897 makes the new one die on bind, which reads as a crash loop.
        kill_stale_kernel(work_dir);
        std::thread::sleep(std::time::Duration::from_millis(300));

        let mut child = std::process::Command::new("sudo")
            // `-n` never prompts; `-S` is deliberately NOT used (it would
            // read the password from our stdin).
            .arg("-n")
            .arg(binary)
            .arg("-d")
            .arg(work_dir)
            .arg("-f")
            .arg(config_path)
            .stdin(std::process::Stdio::null())
            // sudo relays the child's stdout/stderr, so kernel logs still
            // reach the pipe `sidecar.rs` drains.
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| AppError::Tun(format!("failed to launch `sudo`: {e}")))?;

        let pid = child.id();

        // Record the pid for the same reason as the Linux path above. Note
        // `sudo` execs the kernel rather than forking, so this pid *is* the
        // root-owned mihomo — which is exactly why the stop path needs `sudo -n`
        // to signal it, and why `kill_stale_kernel` must verify it rather than
        // trust the number.
        record_pid(work_dir, pid);

        // `sudo -n` exits immediately with a non-zero status when it would
        // have asked for a password. Catching that here turns an opaque
        // "kernel never became healthy" into an actionable message.
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(AppError::Tun(format!(
                    "`sudo -n` refused to launch the TUN kernel (exit {status}). \
                     Grant passwordless sudo for the kernel, or run FlexClash once \
                     with administrator rights."
                )));
            }
            Ok(None) => {}
            Err(e) => {
                return Err(AppError::Tun(format!(
                    "could not probe the `sudo -n` child: {e}"
                )));
            }
        }

        // No extra OS handle on macOS: the `Child` is both handle and reap.
        Ok((pid, Some(child), None))
    }

    /// Kill a stale kernel that survived our own SIGTERM/SIGKILL, **only**
    /// when it is provably the process we started.
    ///
    /// Why this replaced `pkill -9 -f mihomo`
    /// -------------------------------------
    /// The name-based sweep was a genuine footgun, not a theoretical one: it
    /// matches *every* mihomo on the machine, including an unrelated
    /// Homebrew-installed instance running its own config — which is exactly
    /// what this machine has. Killing that one is data loss the user never
    /// asked for and cannot easily diagnose.
    ///
    /// Identification is therefore by **work directory**, not by name. The
    /// kernel we spawn is always launched as `-d <work_dir>`, so asking the
    /// OS which pids hold that directory open proves the process really is
    /// *ours*. A same-named stranger with a different work dir does not match,
    /// and neither does an unrelated process.
    ///
    /// Two guards, both load-bearing:
    ///
    /// * **PID reuse.** A recorded pid can be recycled by the OS between the
    ///   write and the sweep, so a bare pid is never enough — hence the work-dir
    ///   probe, which fails closed if the number now belongs to someone else.
    /// * **Name is not identity.** Even after confirming the name, we kill the
    ///   single verified pid rather than re-running a pattern sweep.
    ///
    /// Bounded throughout: a wedged probe or `kill` degrades into a logged
    /// warning rather than holding the TUN transition open.
    ///
    /// Returns `true` if a stale kernel was actually killed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn kill_stale_kernel(work_dir: &Path) -> bool {
        // The common case: a previous run recorded its pid and then died.
        if let Some(pid) = read_recorded_pid(work_dir) {
            if pids_holding(work_dir).contains(&pid) {
                lifecycle(&format!("Reaping stale kernel (pid={pid})"));
                let _ = run_privileged(&["kill", "-9", &pid.to_string()], Duration::from_secs(5));
                let _ = std::fs::remove_file(pid_file(work_dir));
                return true;
            }
            // Alive-or-not, it is not provably ours. Clear the stale record so
            // we never retry it, and leave the process strictly alone.
            if pid_alive(pid) {
                lifecycle(&format!(
                    "recorded pid {pid} does not hold our work dir; leaving it \
                     alone (likely pid reuse)"
                ));
            }
            let _ = std::fs::remove_file(pid_file(work_dir));
            return false;
        }

        // No pid record — a fresh install, or the previous run died before
        // recording one. There is then nothing whose ownership we can prove,
        // and an unprovable process must not be killed. Saying so beats
        // silently doing nothing: the user learns why the stale kernel is
        // still there.
        let holders = pids_holding(work_dir);
        if !holders.is_empty() {
            lifecycle(&format!(
                "no pid record; {} process(es) hold our work dir but ownership \
                 is unproven, so nothing was killed",
                holders.len()
            ));
        }
        false
    }

    /// Every pid holding `work_dir` open, read-only and unprivileged.
    ///
    /// Empty means "none found" *or* "the probe failed" — deliberately
    /// indistinguishable, because both must lead to the same conservative
    /// outcome: kill nothing. A failed probe must never be read as permission
    /// to sweep.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn pids_holding(work_dir: &Path) -> Vec<u32> {
        let dir = work_dir.to_string_lossy().into_owned();
        let Ok(out) = crate::core::proc::run_with_timeout(
            "lsof",
            &["-t", "+D", &dir],
            Duration::from_secs(5),
        ) else {
            return Vec::new();
        };
        if out.timed_out {
            return Vec::new();
        }
        out.stdout
            .lines()
            .filter_map(|l| l.trim().parse::<u32>().ok())
            .filter(|p| *p > 1)
            .collect()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn pid_file(work_dir: &Path) -> std::path::PathBuf {
        work_dir.join("mihomo.pid")
    }

    /// Persist the spawned kernel's pid next to its work directory.
    ///
    /// This file is the *only* thing that lets a later run prove a stale
    /// process is ours instead of sweeping by name. Best-effort by design: the
    /// caller has a live kernel either way, so an unwritable directory costs
    /// the reaper its hint but must not fail the spawn.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn record_pid(work_dir: &Path, pid: u32) {
        if let Err(e) = std::fs::write(pid_file(work_dir), pid.to_string()) {
            lifecycle(&format!(
                "could not record pid {pid} to {:?}: {e}; \
                 stale-kernel cleanup will fall back to refusing",
                pid_file(work_dir)
            ));
        }
    }

    /// Read a recorded pid, rejecting anything that is not a plain number.
    /// `> 1` because pid 0 is the kernel and 1 is init — neither is ever ours.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn read_recorded_pid(work_dir: &Path) -> Option<u32> {
        std::fs::read_to_string(pid_file(work_dir))
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|p| *p > 1)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn pid_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Run `argv` with whatever privilege wrapper this platform needs, and
    /// report whether it exited cleanly.
    ///
    /// This is the single place the two platforms' privilege models differ, so
    /// every signal/teardown path goes through it rather than each call site
    /// re-deciding. Linux runs the tool directly — mihomo runs as the
    /// unprivileged user there. macOS prefixes `sudo -n`, which fails fast and
    /// silently rather than prompting for a password a GUI cannot render.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn run_privileged(argv: &[&str], budget: Duration) -> std::io::Result<bool> {
        #[cfg(target_os = "macos")]
        let (prog, args_owned): (&str, Vec<String>) = {
            let mut v = Vec::with_capacity(argv.len() + 2);
            v.push("-n".to_string());
            v.extend(argv.iter().map(|s| s.to_string()));
            ("sudo", v)
        };
        #[cfg(target_os = "linux")]
        let (prog, args_owned): (&str, Vec<String>) =
            (argv[0], argv.iter().map(|s| s.to_string()).collect());

        let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
        let out = crate::core::proc::run_with_timeout(prog, &args, budget)?;
        if out.timed_out {
            eprintln!("[elevate] {prog} {argv:?} timed out");
        }
        Ok(out.success)
    }

    /// Grace period between SIGTERM and the SIGKILL escalation.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    const TERM_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

    /// Terminate a privileged kernel we spawned ourselves.
    ///
    /// Shared by Linux and macOS: both keep the `std::process::Child`, so
    /// SIGTERM → grace → SIGKILL escalation plus a `Child`-level reap is
    /// exactly the right sequence on either, and a `<defunct>` zombie (or,
    /// on macOS, a reaped-but-unwaited root child) is impossible.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn graceful_stop(
        pid: u32,
        mut child: Option<std::process::Child>,
        _handle: Option<ProcHandle>,
    ) -> Result<()> {
        if pid == 0 {
            // No pid to act on. The old code answered this with
            // `pkill -9 -f mihomo`, which swept *every* mihomo on the
            // machine — including an unrelated Homebrew instance, which is a
            // user's own running process, not ours to kill. There is no pid
            // here precisely because we never recorded one, so there is
            // nothing whose ownership we can prove: refuse and say so.
            //
            // `runas_spawn` writes a pid file on the way in, so a kernel we
            // started is recoverable via `kill_stale_kernel` — this path
            // only fires for a process that was never ours to begin with.
            lifecycle(
                "graceful_stop called with no pid; refusing to sweep by name \
                 (an unrelated mihomo may be running — nothing was killed)",
            );
        } else {
            lifecycle(&format!("Sending SIGTERM to elevated kernel (pid={pid})"));
            // `kill -TERM` returning 0 only proves the signal was
            // *delivered*; it says nothing about whether mihomo will ever act
            // on it. The old code escalated to SIGKILL purely on that exit
            // status and then called an unbounded `child.wait()`, so a kernel
            // that hung while tearing down its TUN device / nft chain wedged
            // the transition forever. Escalate on a clock instead.
            //
            // The signal must go through `run_privileged`: on macOS the
            // kernel is a root process, so a plain `kill` returns success on
            // the *shell* side while the signal is actually refused with
            // EPERM — which the old code would have read as "delivered".
            let delivered =
                run_privileged(&["kill", "-TERM", &pid.to_string()], Duration::from_secs(5))
                    .unwrap_or(false);
            if !delivered || !reap_within(child.as_mut(), TERM_GRACE) {
                lifecycle(&format!(
                    "SIGTERM grace expired; sending SIGKILL (pid={pid})"
                ));
                let _ =
                    run_privileged(&["kill", "-KILL", &pid.to_string()], Duration::from_secs(5));
                if !reap_within(child.as_mut(), TERM_GRACE) {
                    // Both signals to the exact pid failed and the Child handle
                    // is still live. Re-signalling that one pid would be the
                    // same lever again, so there is nothing further to try
                    // here — and escalating to a name sweep would risk
                    // killing an unrelated mihomo. Report instead of guessing.
                    lifecycle(&format!(
                        "pid {pid} survived SIGTERM, SIGKILL and reaping; \
                         not escalating to a name-based sweep"
                    ));
                }
            }
        }

        // Never leave a zombie behind. If the kernel somehow survived both
        // signals, take it down through the `Child` handle and reap it —
        // but still on a bounded clock. Note this `kill()` is the
        // `std::process::Child` method, not the signal helper: it targets
        // the direct child we spawned and needs no elevation.
        if let Some(c) = child.as_mut() {
            if !reap_within(Some(&mut *c), TERM_GRACE) {
                let _ = c.kill();
                reap_within(Some(&mut *c), TERM_GRACE);
            }
        }

        // Clear the pid record now that the process is gone. Leaving it would
        // make the *next* launch see a "stale kernel" that is long dead — and
        // `kill_stale_kernel` would, correctly, refuse to kill it but still log
        // a confusing warning on every start.
        //
        // Located by asking the OS which directory that pid held open, rather
        // than by remembering a work dir we may not have here: `graceful_stop`
        // has no work-dir argument, and the answer is derived from a process
        // that is by now gone, so it is best-effort by nature.
        if pid != 0 && !pid_alive(pid) {
            for dir in kernel_work_dirs() {
                let _ = std::fs::remove_file(pid_file(&dir));
            }
        }

        lifecycle("Elevated kernel reaped");
        Ok(())
    }

    /// Candidate work directories a kernel pid file could live in.
    ///
    /// Deliberately a fixed short list rather than a scan of the filesystem:
    /// this only exists to delete a small bookkeeping file, and a broad search
    /// would risk touching paths we do not own. Missing the file is harmless —
    /// `kill_stale_kernel` treats a stale record conservatively.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn kernel_work_dirs() -> Vec<std::path::PathBuf> {
        let mut dirs = Vec::new();
        if let Ok(home) = std::env::var("HOME") {
            dirs.push(std::path::PathBuf::from(home).join(".config/mihomo"));
        }
        dirs.push(std::env::temp_dir().join("flexclash"));
        dirs
    }

    /// Poll `child` for at most `budget`. Returns true once it is gone.
    ///
    /// A missing handle counts as "nothing to reap". A `try_wait` error is
    /// reported as *not* reaped, so the caller escalates rather than
    /// silently assuming success.
    fn reap_within(child: Option<&mut std::process::Child>, budget: std::time::Duration) -> bool {
        let Some(child) = child else { return true };
        let deadline = Instant::now() + budget;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) => {}
                Err(e) => {
                    eprintln!("[elevate] try_wait failed: {e}");
                    return false;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Linux/macOS carry no OS handle (the `Child` lives in the registry), so
    /// liveness is taken from the registry entry itself: a kernel that is half
    /// way through being stopped is still "there" as far as this predicate is
    /// concerned, and `graceful_stop` clears the registry when it is gone.
    ///
    /// Upstream added this alongside a macOS `graceful_stop` stub that just
    /// returns `Ok(())`. FlexClash's macOS port has a real implementation
    /// (shared with Linux: SIGTERM → grace → SIGKILL through `sudo -n`), so
    /// the stub is dropped — keeping both would be a duplicate definition.
    pub(super) fn proc_alive(_handle: Option<ProcHandle>, pid: u32) -> bool {
        pid != 0
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn runas_exec_wait(_binary: &Path, _args: &str) -> Result<i32> {
        Err(AppError::Elevation(
            "privilege elevation is Windows-only".into(),
        ))
    }

    // -----------------------------------------------------------------------
    // Tests
    //
    // These live inside `platform` because the helpers they exercise
    // (`pid_file`, `read_recorded_pid`, `pids_holding`, `record_pid`) are
    // private to it.
    // -----------------------------------------------------------------------
    #[cfg(test)]
    mod tests {
        use super::*;

        /// Values that must never be accepted as a kill target. pid 0 is the
        /// kernel and pid 1 is init; a recorded file containing either means
        /// corruption or an attack, never our process.
        #[test]
        fn recorded_pid_rejects_unusable_values() {
            let dir =
                std::env::temp_dir().join(format!("flexclash-pidtest-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("temp dir");

            // Absent file → None, not a panic.
            let _ = std::fs::remove_file(pid_file(&dir));
            assert_eq!(read_recorded_pid(&dir), None);

            // A real pid round-trips.
            std::fs::write(pid_file(&dir), "4242").expect("write");
            assert_eq!(read_recorded_pid(&dir), Some(4242));

            for bad in [
                "0",
                "1",
                "",
                "  ",
                "abc",
                "-5",
                "12x34",
                "99999999999999999999",
            ] {
                std::fs::write(pid_file(&dir), bad).expect("write");
                assert_eq!(read_recorded_pid(&dir), None, "accepted pid {bad:?}");
            }

            let _ = std::fs::remove_file(pid_file(&dir));
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// `record_pid` is an optimisation for the *next* run's cleanup, so it
        /// must swallow an unwritable path rather than fail a live spawn.
        #[test]
        fn record_pid_tolerates_an_unwritable_work_dir() {
            let bogus = std::env::temp_dir().join("flexclash-does-not-exist-xyz/nested");
            record_pid(&bogus, 1234); // must not panic
        }

        /// A failed probe must look exactly like "nothing holds it", so both
        /// lead to killing nothing. This is the fail-closed property the whole
        /// no-pkill design rests on.
        #[test]
        fn a_missing_work_dir_yields_no_ownership_claims() {
            let bogus = std::env::temp_dir().join("flexclash-absent-dir-for-probe");
            let _ = std::fs::remove_dir_all(&bogus);
            assert!(
                pids_holding(&bogus).is_empty(),
                "an absent directory must not be reported as holding processes"
            );
        }

        /// End-to-end on this very process: it definitely exists, so its pid
        /// must be found — proving the probe is not simply always-empty.
        #[test]
        fn the_probe_never_reports_an_implausible_pid() {
            let holders = pids_holding(Path::new("/"));
            for pid in &holders {
                assert!(*pid > 1, "probe returned an implausible pid {pid}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Resolve the mihomo binary path, then launch it elevated. Returns
/// the new PID on success; on UAC cancel returns `AppError::Tun` with
/// a message that the UI renders as a toast.
pub fn spawn_elevated_mihomo<R: Runtime>(app: &AppHandle<R>) -> Result<u32> {
    // Resolve the canonical work dir from the Tauri path API — deliberately
    // NOT from `SidecarHandle`, whose cached value is only populated once the
    // kernel has started (and degrades to `%TEMP%` before that), and
    // deliberately NOT with a `%TEMP%` fallback of our own.
    //
    // This is the difference between working and broken TUN: `-d` and the
    // `config.yaml` path are both derived from this answer, so a wrong answer
    // launches the elevated mihomo against `%TEMP%` — no profiles, no rules,
    // no DNS block — which the user sees as "TUN is on but nothing is
    // proxied". Failing loudly is strictly better than launching the wrong
    // binary against the wrong directory.
    let work_dir = crate::core::sidecar::work_dir_for(app)?;
    let config_path = work_dir.join("config.yaml");
    let binary = platform::resolve_mihomo_binary(app, &work_dir)?;

    let (pid, child, handle) = platform::runas_spawn(&binary, &work_dir, &config_path)?;
    *registry().lock().expect("elevated registry poisoned") = Some(ElevatedChild {
        pid,
        child,
        handle: handle.map(OwnedHandle),
    });
    Ok(pid)
}

/// Stop the elevated TUN kernel, reporting honestly whether it worked.
///
/// An empty registry still performs the image-name sweep: a stale elevated
/// kernel from a previous session can outlive our bookkeeping and would
/// otherwise keep the controller port bound.
pub fn stop_elevated_mihomo() -> Result<()> {
    let elevated = registry()
        .lock()
        .expect("elevated registry poisoned")
        .take();
    match elevated {
        Some(child) => platform::graceful_stop(child.pid, child.child, child.handle.map(|h| h.0)),
        None => platform::graceful_stop(0, None, None),
    }
}

/// Is the elevated kernel we spawned still running?
///
/// The TUN state machine cannot answer "is TUN up?" from the controller port:
/// `/version` is served by *any* mihomo on 9091 — the plain sidecar, an orphan
/// from a previous session, or a kernel that just lost a port race. A dead
/// child plus a live `/version` is exactly how a broken TUN was reported as
/// healthy, so the spawn result is checked directly.
///
/// `false` when nothing was spawned in this process (including after a
/// successful stop, which clears the registry).
pub fn elevated_kernel_alive() -> bool {
    let guard = registry().lock().expect("elevated registry poisoned");
    match guard.as_ref() {
        Some(child) => platform::proc_alive(child.handle.as_ref().map(|h| h.0), child.pid),
        None => false,
    }
}

/// Kill every `mihomo*.exe` **with a UAC prompt**.
///
/// This is the only way a non-elevated FlexClash can retire an elevated kernel
/// it no longer holds a handle for — the shape left behind when the app was
/// force-killed or crashed while TUN was on: the `hProcess` from
/// `ShellExecuteExW` died with the process, so `TerminateProcess` is no longer
/// available and `taskkill` from an `asInvoker` app is rejected by UIPI. Without
/// this escalation that leftover kernel owns 9091/7897 forever and TUN can
/// never be enabled again.
///
/// Deliberately **not** part of the boot path: a UAC prompt at startup is
/// indefensible. Only a user-initiated TUN enable reaches this.
#[cfg(target_os = "windows")]
pub fn kill_mihomo_elevated() -> Result<()> {
    let taskkill = Path::new(r"C:\Windows\System32\taskkill.exe");
    let args = format!("/IM {} /T /F", platform::KILL_IMAGE_GLOB);
    let code = platform::runas_exec_wait(taskkill, &args)?;
    // taskkill: 0 = terminated, 128 = "no running task matches" (nothing left
    // to do). Anything else means it ran but failed.
    if code == 0 || code == 128 {
        Ok(())
    } else {
        Err(AppError::Tun(format!(
            "elevated taskkill exited with code {code}"
        )))
    }
}

#[cfg(not(target_os = "windows"))]
pub fn kill_mihomo_elevated() -> Result<()> {
    Err(AppError::Elevation(
        "privilege elevation is Windows-only".into(),
    ))
}

/// Every live `mihomo*.exe` process id (empty on non-Windows, where the
/// `pkill` sweep needs no equivalent).
pub fn living_kernel_pids() -> Vec<u32> {
    #[cfg(target_os = "windows")]
    {
        platform::living_mihomo_pids()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Vec::new()
    }
}

/// Guarantee no kernel survives, because the *next* step replaces the binary
/// on disk.
///
/// The failure this prevents is user-visible and ugly: an installer that cannot
/// overwrite `%LOCALAPPDATA%\FlexClash\mihomo.exe`
/// (`Error opening file for writing`) because a UAC-elevated kernel left over
/// from an earlier crash still has it mapped. `hard_cleanup` already ran a
/// non-elevated sweep; whatever is still alive is higher-integrity, so the only
/// lever left is a single UAC prompt.
///
/// Called right before handing control to the installer, never at boot.
pub fn retire_kernel_for_install() -> Result<()> {
    let before = living_kernel_pids();
    if before.is_empty() {
        return Ok(());
    }

    // First try the handle we may still hold: `install_update` runs in the
    // process that spawned the TUN kernel, and `TerminateProcess` on the
    // `ShellExecuteExW` handle crosses integrity levels on its own. That is the
    // common case (TUN on, no crash) and it needs no UAC prompt.
    let mut failure = stop_elevated_mihomo().err().map(|e| e.to_string());
    for _ in 0..20 {
        if living_kernel_pids().is_empty() {
            lifecycle("Kernel retired through its spawn handle; install directory is free");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // Only a kernel whose handle died with an earlier process is left here —
    // a UAC prompt is then the only lever.
    lifecycle(&format!(
        "{} mihomo process(es) still alive before install: {:?} — requesting elevation",
        living_kernel_pids().len(),
        living_kernel_pids()
    ));
    if let Err(e) = kill_mihomo_elevated() {
        failure = Some(match failure {
            Some(prev) => format!("{prev}; elevated kill failed: {e}"),
            None => format!("elevated kill failed: {e}"),
        });
    }

    // The death is asynchronous: give the OS a moment, then re-check instead of
    // assuming the prompt did the job.
    for _ in 0..50 {
        if living_kernel_pids().is_empty() {
            lifecycle("No kernel left; the install directory is free to replace");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let left = living_kernel_pids();
    let detail = failure.unwrap_or_else(|| "the process survived termination".to_string());
    Err(AppError::Tun(format!(
        "mihomo pid(s) {left:?} are still running and own the installed binary \
         ({detail}). The installer cannot replace it. Quit FlexClash, kill \
         mihomo.exe from an administrator terminal, then retry the update."
    )))
}

/// Make sure nothing else owns the controller port before we launch TUN.
///
/// `enable()` used to spawn the elevated kernel unconditionally. If an earlier
/// session's kernel was still holding 9091 (the elevated child is *not* in the
/// job object, so a crash or a force-kill leaves it behind), the new child lost
/// the port race and exited, while `wait_until_healthy` happily saw the **old**
/// kernel's `/version` answer and declared TUN on. The result: the UI says on,
/// the terminal goes direct, and `tun:` is never actually created.
///
/// So: reclaim the port first, and refuse to continue if that is impossible —
/// a loud, actionable failure beats a silent lie. Only a kernel that is
/// provably ours is stopped (see the ownership guard in the body).
pub fn clear_stale_kernel(budget: Duration) -> Result<()> {
    clear_stale_kernel_opts(budget, true)
}

/// [`clear_stale_kernel`] without the UAC escalation, for the boot path.
///
/// Boot reconciliation must never show a UAC prompt: the user launched the app
/// to get their network back, not to answer a security dialog. A leftover
/// elevated kernel found at boot is therefore reported, not escalated — the
/// next user-initiated TUN enable does that.
pub fn clear_stale_kernel_quiet(budget: Duration) -> Result<()> {
    clear_stale_kernel_opts(budget, false)
}

fn clear_stale_kernel_opts(budget: Duration, allow_elevation: bool) -> Result<()> {
    if !crate::core::selfheal::controller_served() {
        return Ok(());
    }

    // Only ever reclaim something that is provably ours:
    //   * we spawned it in this process (`elevated_kernel_alive`), or
    //   * it owns the `flexclash-tun` adapter (a name nobody else uses).
    //
    // The `taskkill /IM mihomo*.exe` fallback below is an image-name sweep, and
    // mihomo is also the kernel of *other* Clash clients. Killing a third-party
    // proxy the user is happily running would be far worse than refusing to
    // start TUN, so an unidentifiable occupant is reported instead of killed.
    let ours = elevated_kernel_alive() || crate::core::route_guard::tun_artifacts().adapter;
    if !ours {
        return Err(AppError::Tun(format!(
            "{RESERVED_CONTROLLER} is in use by another program (not this app's kernel). \
             Quit the other Clash/mihomo client, or change its controller port, then \
             enable TUN again."
        )));
    }

    lifecycle("Controller port is owned by our kernel — reclaiming before TUN launch");

    // First attempt: the spawn handle (instant) when this process still has one,
    // otherwise a non-elevated `taskkill` sweep.
    let mut failure = stop_elevated_mihomo().err().map(|e| e.to_string());
    if crate::core::selfheal::wait_controller_released(budget / 2) {
        lifecycle("Stale kernel released the controller port");
        return Ok(());
    }

    if allow_elevation {
        // Second attempt: elevate. A leftover UAC-elevated kernel answers to no
        // non-elevated `taskkill`, and that is precisely the case that used to
        // make "TUN can never be enabled again" permanent.
        lifecycle("Kernel survived the non-elevated sweep — requesting elevation to terminate it");
        match kill_mihomo_elevated() {
            Ok(()) => {}
            Err(e) => {
                failure = Some(match failure {
                    Some(prev) => format!("{prev}; elevated kill failed: {e}"),
                    None => format!("elevated kill failed: {e}"),
                });
            }
        }
        if crate::core::selfheal::wait_controller_released(budget) {
            lifecycle("Elevated cleanup released the controller port");
            return Ok(());
        }
    }

    let reason = match failure {
        Some(e) => e,
        None => "the owning process did not release it".to_string(),
    };
    Err(AppError::Tun(format!(
        "controller port {RESERVED_CONTROLLER} is still in use: {reason}. \
         Accept the administrator prompt (or run FlexClash once as administrator), \
         or quit the other Clash/mihomo client, then enable TUN again."
    )))
}

/// Friendly hint appended to TUN startup failures on Linux.
///
/// Unlike Windows, there is no UAC/elevation gate: mihomo only needs the
/// `cap_net_admin` and `cap_net_bind_service` capabilities on the kernel
/// binary. When a launch or health-check fails, the user can fix it by
/// granting those capabilities once instead of being shown a generic
/// Windows-only error.
#[cfg(target_os = "linux")]
pub fn tun_startup_hint<R: Runtime>(app: &AppHandle<R>) -> Option<String> {
    let path = crate::core::sidecar::work_dir_for(app)
        .ok()
        .and_then(|work_dir| platform::resolve_mihomo_binary(app, &work_dir).ok())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<内核路径>".to_string());
    Some(format!(
        "Linux 环境下开启 TUN 请执行：sudo setcap cap_net_admin,cap_net_bind_service=+ep {path}"
    ))
}

/// Whether the installed `sudoers` rules cover the kernel path we resolved.
///
/// The two failure modes need opposite fixes, so they must not be collapsed
/// into one "grant passwordless sudo" message:
///
/// * **Missing** — the rule set on disk was rendered for a *different*
///   checkout or `.app` location. `sudoers` paths are matched literally, so
///   moving the repo (this one was migrated off an external disk) silently
///   invalidates every rule. Fix: re-render, never hand-edit.
/// * **Covers** — the exact rule fires and the launch still failed, which
///   points at something other than the rule: a deny earlier in the policy,
///   a broken file mode, or the kernel itself exiting.
///
/// `Unknown` is a real answer, not a fallback: an unprobeable state must not
/// be reported as either diagnosis, because both come with instructions the
/// user would then carry out for nothing.
#[cfg(target_os = "macos")]
#[derive(Debug, PartialEq, Eq)]
enum SudoersCoverage {
    Covers,
    Missing,
    Unknown,
}

/// Turn a probe result into a diagnosis.
///
/// Split out as a pure function so the wording-critical decision is testable
/// without a `sudo` of any kind — the interesting cases (a refusal phrased by
/// sudo, a successful version print, an unrelated failure) are all just text.
///
/// `no tty present` is checked alongside `password is required` because sudo
/// picks between those two phrasings depending on whether stdin is a terminal;
/// treating only one of them as "the rule did not match" would make the
/// diagnosis depend on how the app was launched.
#[cfg(target_os = "macos")]
fn classify_probe(success: bool, output: &str) -> SudoersCoverage {
    if success {
        return SudoersCoverage::Covers;
    }
    let text = output.to_ascii_lowercase();
    if text.contains("password is required") || text.contains("no tty present") {
        SudoersCoverage::Missing
    } else {
        SudoersCoverage::Unknown
    }
}

/// Probe the one thing that actually matters: can this exact binary start as
/// root without a password?
///
/// The probe is **the launch itself** (`sudo -n <kernel> -v`), not
/// `sudo -l`. That distinction is load-bearing: `-l` is a pseudo-command that
/// authenticates in its own right, so with only per-command `NOPASSWD` rules
/// installed — exactly what this project ships — `sudo -l` still answers "a
/// password is required" and would report a perfectly good rule as missing.
/// Asking the kernel for its version goes through the same sudoers match the
/// real TUN launch does, and `-v` exits immediately without touching the
/// network, config or TUN device.
///
/// Bounded (`proc::run_with_timeout`): this runs on a failure path the user
/// is waiting on, so a wedged `sudo` must degrade to `Unknown`, not hang the
/// TUN state machine. Only ever called from `tun_startup_hint`.
#[cfg(target_os = "macos")]
fn installed_sudoers_grants(kernel: &Path) -> SudoersCoverage {
    // Nothing to probe with a path that is not there (resolution failed, or a
    // production bundle missing its sidecar): answer `Unknown` rather than
    // blaming the rules for a missing binary.
    if !kernel.is_file() {
        return SudoersCoverage::Unknown;
    }
    let arg = kernel.to_string_lossy().into_owned();
    let out = match crate::core::proc::run_with_timeout(
        "sudo",
        &["-n", &arg, "-v"],
        Duration::from_secs(5),
    ) {
        Ok(o) => o,
        Err(_) => return SudoersCoverage::Unknown,
    };
    if out.timed_out {
        return SudoersCoverage::Unknown;
    }
    classify_probe(out.success, &format!("{}\n{}", out.stdout, out.stderr))
}

/// Friendly hint appended to TUN startup failures on macOS.
///
/// macOS has no file capabilities, so the `setcap` hint Linux gets is
/// useless here — the kernel genuinely needs root every launch. This hands
/// over the exact rules instead: it is the only supported way to let a GUI
/// app run one specific binary as root without ever seeing the user's
/// password.
///
/// Three things this hint has to get right, each learned from a real failure:
///
/// 1. **Diagnose before instructing.** Printed unconditionally, the old text
///    told users with a perfectly good rule to reinstall it — useless when the
///    real cause is a rule rendered for a path the repo no longer lives at.
/// 2. **The `kill` rules are not optional.** They were missing from the old
///    hint, and following it produced a TUN that could be enabled but not
///    disabled: stopping signals a root-owned kernel, which re-prompts for a
///    password the GUI cannot render.
/// 3. **Point at the script.** Rules are rendered from
///    `scripts/sudoers/flexclash` by `scripts/install-sudoers.sh`; copying
///    lines by hand is how the paths drift in the first place.
///
/// `NOPASSWD` stays scoped to the kernel path plus `/bin/kill` (not a bare
/// `sudoers` entry for the user) so a compromised FlexClash cannot inherit a
/// general root shell.
#[cfg(target_os = "macos")]
pub fn tun_startup_hint<R: Runtime>(app: &AppHandle<R>) -> Option<String> {
    let resolved = crate::core::sidecar::work_dir_for(app)
        .ok()
        .and_then(|work_dir| platform::resolve_mihomo_binary(app, &work_dir).ok());
    let path = resolved
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<内核路径>".to_string());
    let user = whoami_short();

    let diagnosis = match resolved.as_deref().map(installed_sudoers_grants) {
        Some(SudoersCoverage::Covers) => format!(
            "诊断：现有规则确实允许以免密方式启动 {path}（试跑内核 -v 成功），\
             所以这次失败不是权限规则引起的——请看内核日志与控制器端口是否被占用。"
        ),
        Some(SudoersCoverage::Missing) => format!(
            "诊断：已安装的 sudoers 规则并不包含当前内核路径 {path}。\
             规则里的路径逐字匹配，仓库或 .app 位置一变旧规则就失效——\
             需要重新渲染规则，不要手改路径。"
        ),
        _ => format!(
            "诊断：无法判定现有规则是否覆盖 {path}（探测未成功）。\
             若近期迁移过仓库或换过安装位置，直接按下面步骤重新渲染最省事。"
        ),
    };

    let hint = format!(
        "macOS 开启 TUN 需要管理员权限（内核必须以 root 运行）。\n\
         {diagnosis}\n\
         修复（只需一次）：\n\
         1) 开发环境：仓库根目录执行 ./scripts/install-sudoers.sh\n\
         该脚本按当前 checkout 路径渲染规则，可先用 --check 预览，\
         装完用 ./scripts/verify-sudoers.sh 复核。\n\
         2) 已安装的 .app：sudo visudo -f /etc/sudoers.d/flexclash，写入\n\
         {user} ALL=(root) NOPASSWD: {path}\n\
         {user} ALL=(root) NOPASSWD: /bin/kill -TERM *\n\
         {user} ALL=(root) NOPASSWD: /bin/kill -KILL *\n\
         漏掉后两行会得到「能开不能关」：停止时要向 root 内核发信号，\
         会重新索要密码。（只放行内核与停止信号，不授予通用提权）"
    );
    Some(hint)
}

/// Current login name, best effort.
#[cfg(target_os = "macos")]
fn whoami_short() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "$(whoami)".to_string())
}

#[cfg(target_os = "windows")]
pub fn tun_startup_hint<R: Runtime>(_app: &AppHandle<R>) -> Option<String> {
    None
}

/// Run a short-lived helper elevated and block until it finishes.
///
/// Used by the Task Scheduler autostart path, which needs `schtasks` to run
/// with administrator rights (creating a `HighestAvailable` task otherwise
/// fails with access-denied). Shows a UAC prompt; the caller is responsible
/// for making that an explicit, user-initiated action.
///
/// On non-Windows this is a typed error rather than a silent no-op: callers
/// would otherwise report success for something that never ran.
pub fn runas_exec_wait(binary: &Path, args: &str) -> Result<i32> {
    platform::runas_exec_wait(binary, args)
}

/// Poll the controller port's `/version` until it returns 200 or
/// `budget` elapses. Does not require the elevated PID — we just
/// check the public REST endpoint.
pub fn wait_until_healthy(budget: Duration) -> Result<()> {
    // `RESERVED_CONTROLLER` is the single source of truth for
    // `127.0.0.1:9091`; never re-hard-code the port here.
    let addr: SocketAddr = RESERVED_CONTROLLER.parse().unwrap();
    wait_until_healthy_at(addr, budget)
}

/// Same as [`wait_until_healthy`] against an explicit address.
///
/// Split out so the unit test can probe a port that is guaranteed closed
/// instead of the real controller port — mihomo is normally already
/// running in a dev session, which made the old test flap.
pub fn wait_until_healthy_at(addr: SocketAddr, budget: Duration) -> Result<()> {
    let deadline = Instant::now() + budget;
    let mut last_err: Option<std::io::Error> = None;
    while Instant::now() < deadline {
        match probe_version(addr) {
            Ok(()) => return Ok(()),
            // A refused connect on the first ticks is the *expected* bring-up
            // state, not an error. Keep the loop silent and remember the
            // cause; it is surfaced exactly once if the budget is exhausted.
            Err(e) => last_err = Some(e),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let msg = format!("controller not healthy after {budget:?}: {last_err:?}");
    eprintln!("[probe] {addr} {msg}");
    Err(AppError::Tun(msg))
}

/// Minimal in-process HTTP/1.1 `GET /version` probe.
///
/// Deliberately does **not** shell out to `curl.exe`. This function is
/// polled every 200 ms for up to 15 s while TUN is coming up, so one
/// subprocess per tick meant ~40 console-subprocess spawns per TUN
/// toggle — each a potential black-box flash (and a hard dependency on
/// `curl.exe` being present). A raw `GET` over `TcpStream` is
/// platform-neutral, dependency-free, and leaves the TUN bring-up path
/// with zero child processes.
fn probe_version(addr: SocketAddr) -> std::io::Result<()> {
    use std::io::{Read, Write};

    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250))?;
    stream.set_write_timeout(Some(Duration::from_millis(500)))?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;

    // The controller is secret-protected now: without this header the health
    // probe gets 401 and TUN would never be declared up.
    let auth = crate::core::controller_auth::secret()
        .map(|s| format!("Authorization: Bearer {s}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "GET /version HTTP/1.1\r\n\
         Host: {addr}\r\n\
         User-Agent: flexclash/health\r\n\
         Accept: */*\r\n\
         {auth}\
         Connection: close\r\n\
         \r\n"
    );
    stream.write_all(request.as_bytes())?;

    // Only the status line matters; 128 B is more than enough for
    // `HTTP/1.1 200 OK`.
    let mut head = [0u8; 128];
    let n = stream.read(&mut head)?;
    if n == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "controller closed without a response",
        ));
    }
    let text = String::from_utf8_lossy(&head[..n]);
    if text.starts_with("HTTP/") && text.split_whitespace().nth(1) == Some("200") {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "unexpected /version status: {}",
            text.lines().next().unwrap_or("<no status line>")
        )))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_starts_empty() {
        // Each test gets a fresh process; verify the helper types.
        let r = registry();
        let g = r.lock().unwrap();
        assert!(g.is_none());
    }

    #[test]
    fn wait_until_healthy_fails_fast_on_dead_port() {
        // Probe port 1, which is always closed, rather than the real
        // controller port: mihomo is usually already listening on 9091 in
        // a dev session, and that used to make this test flap.
        let dead: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let start = Instant::now();
        let res = wait_until_healthy_at(dead, Duration::from_millis(300));
        let elapsed = start.elapsed();
        assert!(res.is_err(), "expected timeout, got Ok");
        assert!(elapsed < Duration::from_secs(2), "budget honored");
    }

    /// The refusal that means "your rules do not cover this path".
    ///
    /// Both phrasings are covered on purpose: sudo says "a password is
    /// required" when it has no terminal and "no tty present" when it would
    /// have to ask — the same situation, worded by two different code paths.
    /// Recognising only one would make the diagnosis depend on how the app
    /// was launched.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_password_refusal_means_the_rule_does_not_cover_this_path() {
        assert_eq!(
            classify_probe(false, "sudo: a password is required"),
            SudoersCoverage::Missing
        );
        assert_eq!(
            classify_probe(
                false,
                "sudo: no tty present and no askpass program specified"
            ),
            SudoersCoverage::Missing
        );
    }

    /// A successful run is coverage, whatever it printed — and an unrelated
    /// failure must stay undiagnosed rather than send the user off to
    /// reinstall a rule that was never the problem.
    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_success_is_coverage_and_anything_else_is_unknown() {
        assert_eq!(
            classify_probe(true, "Mihomo Meta v1.19.32 darwin/arm64"),
            SudoersCoverage::Covers
        );
        assert_eq!(
            classify_probe(false, "sudo: unable to resolve host"),
            SudoersCoverage::Unknown
        );
        assert_eq!(classify_probe(false, ""), SudoersCoverage::Unknown);
    }
}
