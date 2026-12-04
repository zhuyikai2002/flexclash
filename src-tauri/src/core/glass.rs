// ============================================================================
// core/glass.rs — macOS 26 Liquid Glass window material.
//
// Why this module exists
// ---------------------
// FlexClash was already a glassmorphism app in the CSS sense: `src/style.css`
// carries a full set of `--glass-*` tokens and forces `html, body` to
// `background: transparent`, with `tauri.conf.json` already setting
// `"transparent": true` on the window. The missing half was the *native*
// backdrop — on macOS those translucent surfaces blur whatever sits behind the
// WebView, which until now was nothing, so the "glass" had nothing to refract.
//
// `apply_liquid_glass` inserts an `NSGlassEffectView` beneath a window's view
// hierarchy, giving the compositor a real Liquid Glass surface to sample the
// desktop wallpaper through. The existing CSS glass then composites on top of
// an actual glass material — the same two-layer arrangement Safari uses over a
// WKWebView.
//
// Why only the navigation layer
// -----------------------------
// Apple's HIG restricts glass to the *navigation* layer. FlexClash's main
// surface is a dense proxy list, and long tables / form bodies behind glass are
// both an HIG violation and a legibility regression — this app's own CSS
// comments already record fighting exactly that on Windows, where the shell
// alphas had to be raised to 0.82 to keep text readable over an arbitrary
// wallpaper.
//
// So the native material sits under the window as a whole, lighting the
// navigation rail and any floating layer the renderer paints there, while
// `Sidebar` is chosen over `Clear` because the rail is the one region that is
// genuinely navigational. Everything content-side stays on the existing
// opaque CSS tokens.
//
// Platform gating is structural, not a runtime check
// --------------------------------------------------
// `apply_liquid_glass` is `#[cfg(target_os = "macos")]` **at the definition**
// — on Windows and Linux the symbol does not exist, so no amount of runtime
// branching would compile. Hence the whole call is behind a `cfg` attribute on
// the function itself, and the non-macOS build gets a one-line stub. This is
// also why the crate needs no `objc2-app-kit` dependency in *this* crate: the
// library extracts the `NSView` from the `RawWindowHandle` itself.
//
// macOS 26+ and the main thread are the library's own preconditions; it returns
// `Err` rather than panicking, so every failure below is a logged warning and
// an ordinary-looking window.
//
// `macOSPrivateApi: true` in tauri.conf.json (plus the matching `macos-private-api`
// Cargo feature) is required — without it the window is opaque and the glass
// view is invisible behind it.
// ============================================================================

// `Manager` is deliberately NOT imported here. It is only needed by
// `get_webview_window`, which lives inside the macOS-only branch — a
// top-level `use tauri::{Manager, Runtime};` would leave `Manager` unused on
// Windows and Linux, and the CI runs `cargo clippy -- -D warnings` there, so
// the warning becomes a hard build failure. The trait is imported at the
// point of use instead.
use tauri::Runtime;

/// Outcome of the glass install attempt, for logging and for tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlassStatus {
    /// Native Liquid Glass is on the window.
    Applied,
    /// The platform is not macOS; nothing to do and nothing is wrong.
    NotApplicable(&'static str),
    /// macOS, but below 26.0 — the app still runs, just without native glass.
    UnsupportedVersion,
    /// The call failed (not on the main thread, AppKit refused, …). The window
    /// is unaffected; this is never fatal.
    Failed(String),
}

impl GlassStatus {
    pub fn is_applied(&self) -> bool {
        matches!(self, GlassStatus::Applied)
    }

    /// One-line form for the startup log. Written so the non-applied cases
    /// read as intentional rather than as an error the user should worry about.
    pub fn describe(&self) -> String {
        match self {
            GlassStatus::Applied => "liquid glass applied (native macOS 26+)".into(),
            GlassStatus::NotApplicable(why) => {
                format!("liquid glass skipped: {why}")
            }
            GlassStatus::UnsupportedVersion => {
                "liquid glass skipped: needs macOS 26.0+, running on an older system".into()
            }
            GlassStatus::Failed(e) => format!("liquid glass failed (non-fatal): {e}"),
        }
    }
}

/// Attach Liquid Glass to the app's main window.
///
/// Safe to call unconditionally on every platform. Returns what actually
/// happened instead of failing the caller, because a missing material is a
/// cosmetic regression and must never take the app down with it.
///
/// # Panics
/// None. `apply_liquid_glass` returns errors rather than unwinding, and the
/// only `unwrap`-adjacent operation is a `let ... else` that returns a status.
pub fn install<R: Runtime>(app: &tauri::AppHandle<R>) -> GlassStatus {
    #[cfg(target_os = "macos")]
    {
        install_macos(app)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        GlassStatus::NotApplicable("macOS only")
    }
}

#[cfg(target_os = "macos")]
fn install_macos<R: Runtime>(app: &tauri::AppHandle<R>) -> GlassStatus {
    // Imported here rather than at module scope: see the note on the
    // `use tauri::Runtime;` line above.
    use tauri::Manager;
    use window_vibrancy::{apply_liquid_glass, LiquidGlassOptions, NSGlassEffectViewStyle};

    // The window label is set in tauri.conf.json. Getting it wrong would
    // silently skip the material, so the failure is named rather than ignored.
    let Some(window) = app.get_webview_window("main") else {
        return GlassStatus::Failed("no window labelled \"main\"".into());
    };

    let options = LiquidGlassOptions::new(NSGlassEffectViewStyle::Sidebar)
        // 0 = follow the window's own corner radius. Hard-coding a radius is
        // exactly what makes a glass layer visibly mismatch the window shape
        // the system draws, and macOS 27 changed that shape again.
        .radius(0.0)
        // `opaque: false` keeps the WebView's own translucent panels visible;
        // `true` would lay an opaque slab over them.
        .opaque(false)
        // macOS 27+ only; ignored on 26. Opting in now means the app picks up
        // the interactive highlight automatically once the user upgrades.
        .interactive(true);

    // `&window` is enough: the library pulls the `NSView` out of the
    // `RawWindowHandle` itself, so this module never names an objc2 type.
    //
    // `setup` runs on the main thread, which the library requires.
    match apply_liquid_glass(&window, options) {
        Ok(()) => GlassStatus::Applied,
        Err(e) => {
            // `UnsupportedPlatformVersion` is the expected path on 26-and-under
            // machines and deserves its own status so the startup log does not
            // read like a crash. Matched on text because the error enum is not
            // re-exported with a matching variant per platform.
            let msg = e.to_string();
            if msg.contains("26.0") || msg.contains("UnsupportedPlatformVersion") {
                GlassStatus::UnsupportedVersion
            } else {
                GlassStatus::Failed(msg)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_applied_counts_as_applied() {
        assert!(GlassStatus::Applied.is_applied());
        assert!(!GlassStatus::NotApplicable("macOS only").is_applied());
        assert!(!GlassStatus::UnsupportedVersion.is_applied());
        assert!(!GlassStatus::Failed("boom".into()).is_applied());
    }

    /// The whole point of `GlassStatus` is that a missing material is never
    /// fatal. Lock that in: exactly one of the four variants means "on", and
    /// the rest must all describe themselves without panicking.
    #[test]
    fn exactly_one_variant_means_applied() {
        let all = [
            GlassStatus::Applied,
            GlassStatus::NotApplicable("x"),
            GlassStatus::UnsupportedVersion,
            GlassStatus::Failed(String::new()),
        ];
        assert_eq!(all.iter().filter(|s| s.is_applied()).count(), 1);
    }

    /// Every variant must produce a log line. An `unreachable!` here would
    /// turn a startup-path cosmetic detail into a crash, which is precisely
    /// what this module exists to prevent.
    #[test]
    fn every_variant_describes_itself() {
        for s in [
            GlassStatus::Applied,
            GlassStatus::NotApplicable("linux"),
            GlassStatus::UnsupportedVersion,
            GlassStatus::Failed("no handle".into()),
        ] {
            assert!(
                !s.describe().is_empty(),
                "{s:?} produced an empty description"
            );
        }
    }

    /// `UnsupportedVersion` must not be phrased like a failure — it is the
    /// expected outcome for every macOS 15 user, and the startup log is where
    /// they will read it.
    #[test]
    fn unsupported_version_reads_as_expected_not_as_an_error() {
        let d = GlassStatus::UnsupportedVersion.describe();
        assert!(d.contains("skipped"), "{d}");
        assert!(!d.contains("failed"), "{d}");
    }
}
