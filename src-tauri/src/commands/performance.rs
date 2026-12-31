// ============================================================================
// commands/performance.rs — the renderer's "low performance mode" switch.
//
// Why this is a command and not a CSS class alone
// ----------------------------------------------
// The most expensive layer on an old Intel iGPU is not the CSS: it is the
// native window material. `windows-vibrancy` Mica/Acrylic asks DWM to blur the
// desktop behind the whole window on every frame the window is damaged, and
// the CSS `backdrop-filter` above it then samples that result. Dropping only
// one of the two layers does not recover the cost — the compositor still runs
// the other.
//
// So the renderer owns a *style* decision (`html.perf-mode`, see `style.css`)
// and asks the backend to drop the native material with this one boolean. The
// pair is applied together from `stores/settings.ts`; neither side knows the
// other's storage format.
//
// Scope: this does NOT change the kernel, TUN, proxy or data-plane behaviour.
// It is purely a rendering-cost switch, which is why it needs no managed state
// and survives nothing on the Rust side — the preference lives in the
// renderer's localStorage and is re-applied on every launch.
// ============================================================================

use tauri::{AppHandle, Manager};

use crate::error::{AppError, Result};

/// Enable / disable the native window material (Mica / Acrylic / Liquid Glass).
/// `enabled = true` drops the material and leaves the window on the opaque
/// background the renderer paints in `perf-mode`; `enabled = false` restores
/// the platform's default material.
/// Every failure is reported, not swallowed: a user who turned the mode on and
/// still sees the desktop bleeding through has a compositor problem we should
/// be able to diagnose from the log, not a silent no-op.
#[tauri::command]
#[specta::specta]
pub fn apply_performance_mode(app: AppHandle, enabled: bool) -> Result<()> {
    // Kept non-generic on purpose: the window-material helpers take a concrete
    // `WebviewWindow` (the `Wry` runtime), so an `R: Runtime` parameter here
    // would only fail to type-check on the platforms that call them. This note
    // is in the body, not the doc comment, because specta copies the doc into
    // the generated `src/bindings.ts`.
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| AppError::Path("no window labelled \"main\"".into()))?;

    #[cfg(target_os = "windows")]
    {
        if enabled {
            // Both are attempted: the boot path picks one by build number, and
            // clearing the one that was never applied is a harmless no-op.
            let mica = window_vibrancy::clear_mica(&window);
            let acrylic = window_vibrancy::clear_acrylic(&window);
            eprintln!("[perf] native backdrop cleared (mica={mica:?}, acrylic={acrylic:?})");
        } else {
            crate::core::startup::apply_native_backdrop(&window);
            eprintln!("[perf] native backdrop restored");
        }
    }

    #[cfg(target_os = "macos")]
    {
        if enabled {
            let cleared = window_vibrancy::clear_liquid_glass(&window);
            eprintln!("[perf] liquid glass cleared ({cleared:?})");
        } else {
            let status = crate::core::glass::install(&app);
            eprintln!("[perf] liquid glass restore: {}", status.describe());
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        // Linux has no native material in this build; the CSS layer is the
        // whole story there, so the command is a logged no-op.
        //
        // `enabled` is logged rather than dropped: on the platforms without a
        // native material it is the only observable of the call, and an unused
        // parameter here is a hard error under `-D warnings` on Linux CI.
        let _ = &window;
        eprintln!(
            "[perf] low-performance mode {enabled}; native backdrop is platform-managed here"
        );
    }

    Ok(())
}
