// ============================================================================
// commands/profile.rs — Tauri command surface for profile / subscription
// management. Every entry point here is callable from the Vue frontend via
// `@tauri-apps/api/core::invoke`.
// ============================================================================

use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::config::overrides as override_ops;
use crate::config::profile as profile_ops;
use crate::config::profile::ProfileStorage;
use crate::config::subscription as sub_ops;
use crate::core::sidecar::{self, SidecarHandle};
use crate::error::AppError;

type CmdResult<T> = Result<T, AppError>;

// ============================================================================
// Wire types (extra result shapes exposed to the frontend)
// ============================================================================

#[derive(Debug, Serialize, specta::Type)]
pub struct ReloadResult {
    pub status: ReloadStatus,
    pub detail: String,
}

#[derive(Debug, Serialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum ReloadStatus {
    /// mihomo was running and reload succeeded.
    Reloaded,
    /// mihomo is not running; the active yaml has been staged for next start.
    Staged,
    /// mihomo is running; reload failed AND restart fallback also failed.
    Failed,
    /// The active config was rolled back to the last known-good snapshot.
    RolledBack,
}

// ============================================================================
// Commands
// ============================================================================

#[tauri::command]
#[specta::specta]
pub fn list_profiles<R: Runtime>(app: AppHandle<R>) -> CmdResult<Vec<profile_ops::ProfileMeta>> {
    let storage = storage_for(&app)?;
    profile_ops::list_profiles(&storage)
}

#[tauri::command]
#[specta::specta]
pub fn get_active_profile<R: Runtime>(
    app: AppHandle<R>,
) -> CmdResult<Option<profile_ops::ProfileMeta>> {
    let storage = storage_for(&app)?;
    profile_ops::get_active_profile(&storage)
}

#[tauri::command]
#[specta::specta]
pub fn get_profile_content<R: Runtime>(app: AppHandle<R>, id: String) -> CmdResult<String> {
    let storage = storage_for(&app)?;
    let path = storage.profile_yaml(&id);
    std::fs::read_to_string(&path)
        .map_err(|e| AppError::Io(format!("read {}: {e}", path.display())))
}

#[tauri::command]
#[specta::specta]
pub fn save_profile<R: Runtime>(
    app: AppHandle<R>,
    id: Option<String>,
    name: String,
    content: String,
) -> CmdResult<profile_ops::ProfileMeta> {
    let storage = storage_for(&app)?;
    let meta = profile_ops::save_profile(&storage, id, name, content, String::new())?;
    let _ = app.emit(crate::events::PROFILE_LIST_CHANGED, &meta);
    Ok(meta)
}

#[tauri::command]
#[specta::specta]
pub fn delete_profile<R: Runtime>(app: AppHandle<R>, id: String) -> CmdResult<()> {
    let storage = storage_for(&app)?;
    profile_ops::delete_profile(&storage, &id)?;
    let _ = app.emit(crate::events::PROFILE_LIST_CHANGED, &id);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn import_profile_url<R: Runtime>(
    app: AppHandle<R>,
    url: String,
    name: String,
) -> CmdResult<profile_ops::ProfileMeta> {
    let _ = app.emit(
        crate::events::KERNEL_LOG,
        format!("[subscription] fetching {url}"),
    );

    let (body, user_info) = sub_ops::fetch_subscription(&url, None).await.map_err(|e| {
        let msg = format!("[subscription] fetch failed: {e}");
        let _ = app.emit(crate::events::KERNEL_LOG, &msg);
        e
    })?;

    let _ = app.emit(
        crate::events::KERNEL_LOG,
        format!(
            "[subscription] ok ({} bytes), used={:?}/total={:?}, expire={:?}",
            body.len(),
            user_info.download.or(user_info.upload),
            user_info.total,
            user_info.expire_at
        ),
    );

    let storage = storage_for(&app)?;
    // User overrides are merged in *before* the profile is written, so an
    // import and a later refresh both produce the same document.
    let body = apply_overrides(&app, &name, body);
    let mut meta = profile_ops::save_profile(&storage, None, name.clone(), body, url.clone())?;

    // Attach subscription usage info, if reported.
    if user_info.total.is_some() || user_info.download.is_some() {
        meta.used_bytes = user_info.download;
        meta.remaining_bytes = match (user_info.total, user_info.download) {
            (Some(t), Some(d)) => Some(t.saturating_sub(d)),
            _ => None,
        };
        meta.total_bytes = user_info.total;
        meta.expire_at = user_info.expire_at;
        // Re-upsert so the index file sees the updated meta.
        let _ = storage.upsert_meta(meta.clone())?;
    }

    let _ = app.emit(crate::events::PROFILE_LIST_CHANGED, &meta);
    Ok(meta)
}

#[tauri::command]
#[specta::specta]
pub fn import_profile_file<R: Runtime>(
    app: AppHandle<R>,
    path: String,
    name: String,
) -> CmdResult<profile_ops::ProfileMeta> {
    let content =
        std::fs::read_to_string(&path).map_err(|e| AppError::Io(format!("read {}: {e}", path)))?;
    let storage = storage_for(&app)?;
    let meta = profile_ops::save_profile(&storage, None, name, content, String::new())?;
    let _ = app.emit(crate::events::PROFILE_LIST_CHANGED, &meta);
    Ok(meta)
}

/// Re-fetch an existing subscription profile (M6).
///
/// Fetches the original `url` (must be non-empty), sanitises the yaml,
/// preserves the profile `id` so a subsequent `set_active_profile` is
/// unaffected, and refreshes the `subscription-userinfo` quota fields.
/// If the updated profile is the active one we additionally hot-reload
/// mihomo so the new node list takes effect immediately.
#[tauri::command]
#[specta::specta]
pub async fn update_subscription<R: Runtime>(
    app: AppHandle<R>,
    id: String,
) -> CmdResult<ReloadResult> {
    let storage = storage_for(&app)?;
    let idx = storage.read_index()?;
    let Some(mut meta) = idx.profiles.iter().find(|p| p.id == id).cloned() else {
        return Err(AppError::Config(format!("profile id not found: {id}")));
    };
    if meta.url.trim().is_empty() {
        return Err(AppError::Config(
            "profile has no source URL — cannot update".into(),
        ));
    }
    let url = meta.url.clone();

    let _ = app.emit(
        crate::events::KERNEL_LOG,
        format!(
            "[subscription] updating '{name}' from {url}",
            name = meta.name
        ),
    );

    // 1) Fetch.
    let (body, user_info) = sub_ops::fetch_subscription(&url, None)
        .await
        .map_err(|e| AppError::Subscription(e.to_string()))?;

    // 2) Re-apply the user's override layers, then persist. Pass `id` to
    //    overwrite the existing profile on disk. This is the step that makes a
    //    refresh safe: the airport's new nodes land, and the hand-tuned
    //    `proxy-groups` / `rules` / `dns` edits are re-stitched on top rather
    //    than being thrown away with the previous fetch.
    let body = apply_overrides(&app, &meta.name, body);
    let mut updated = profile_ops::save_profile(
        &storage,
        Some(id.clone()),
        meta.name.clone(),
        body,
        url.clone(),
    )?;

    // 3) Update quota fields from the new header.
    if user_info.total.is_some() || user_info.download.is_some() {
        updated.used_bytes = user_info.download;
        updated.remaining_bytes = match (user_info.total, user_info.download) {
            (Some(t), Some(d)) => Some(t.saturating_sub(d)),
            _ => None,
        };
        updated.total_bytes = user_info.total;
        updated.expire_at = user_info.expire_at;
        let _ = storage.upsert_meta(updated.clone())?;
    }

    // 4) If this is the active profile, hot-reload mihomo.
    let is_active = idx.active_id.as_deref() == Some(id.as_str());
    if is_active {
        // Re-activate so the on-disk active path is updated; this also
        // returns the (now-updated) meta. Then ask mihomo to reload.
        let reactivated = profile_ops::activate_profile(&storage, &id)?;
        meta = reactivated;
        let sidecar = app.state::<SidecarHandle>();
        if sidecar::effective_state(&app, sidecar.inner()) == sidecar::KernelState::Running {
            let rel = reload_via_controller(&meta.file_path).await;
            match rel {
                Ok(()) => {
                    let _ = app.emit(
                        crate::events::KERNEL_LOG,
                        format!("[subscription] hot-reload of '{}' ok", meta.name),
                    );
                    let _ = app.emit(crate::events::PROFILE_RELOADED, &meta);
                    let _ = app.emit(crate::events::PROFILE_LIST_CHANGED, &updated);
                    return Ok(ReloadResult {
                        status: ReloadStatus::Reloaded,
                        detail: "updated + reloaded".into(),
                    });
                }
                Err(e) => {
                    if crate::core::tun::owns_ports(&app) {
                        let msg = format!(
                            "[subscription] reload after update failed ({e}); TUN owns the kernel — rolling back"
                        );
                        let _ = app.emit(crate::events::KERNEL_LOG, &msg);
                        return Ok(match rollback_active_config(&app, &storage).await {
                            Ok(detail) => {
                                let _ =
                                    app.emit(crate::events::PROFILE_LIST_CHANGED, meta.id.clone());
                                ReloadResult {
                                    status: ReloadStatus::RolledBack,
                                    detail: format!("reload: {e}; {detail}"),
                                }
                            }
                            Err(rb) => ReloadResult {
                                status: ReloadStatus::Failed,
                                detail: format!(
                                    "reload: {e}; restart suppressed (TUN active); rollback: {rb}"
                                ),
                            },
                        });
                    } else {
                        let msg =
                            format!("[subscription] reload after update failed ({e}); restarting");
                        let _ = app.emit(crate::events::KERNEL_LOG, &msg);
                        let handle = (*sidecar).clone();
                        if sidecar::restart(&app, handle).await.is_ok() {
                            let _ = app.emit(crate::events::PROFILE_RELOADED, &meta);
                            let _ = app.emit(crate::events::PROFILE_LIST_CHANGED, &updated);
                            return Ok(ReloadResult {
                                status: ReloadStatus::Reloaded,
                                detail: "updated + restart fallback".into(),
                            });
                        }
                    }
                    // Both reload and restart rejected the new config: it is
                    // on disk (the subscription itself succeeded) but must not
                    // stay active, or the next cold start would fail too.
                    let _ = app.emit(
                        crate::events::KERNEL_LOG,
                        "[subscription] turning back to the last known-good config",
                    );
                    return Ok(match rollback_active_config(&app, &storage).await {
                        Ok(detail) => {
                            let _ = app.emit(crate::events::PROFILE_LIST_CHANGED, meta.id.clone());
                            ReloadResult {
                                status: ReloadStatus::RolledBack,
                                detail,
                            }
                        }
                        Err(rb) => ReloadResult {
                            status: ReloadStatus::Failed,
                            detail: format!("rollback failed: {rb}"),
                        },
                    });
                }
            }
        }
    }

    let _ = app.emit(crate::events::PROFILE_LIST_CHANGED, &updated);
    Ok(ReloadResult {
        status: if is_active {
            ReloadStatus::Staged
        } else {
            ReloadStatus::Reloaded
        },
        detail: if is_active {
            "subscription updated (kernel not running)".into()
        } else {
            "subscription updated".into()
        },
    })
}

#[tauri::command]
#[specta::specta]
pub async fn set_active_profile<R: Runtime>(
    app: AppHandle<R>,
    id: String,
) -> CmdResult<ReloadResult> {
    let storage = storage_for(&app)?;

    // 1) Copy the profile yaml over the active config path.
    let meta = profile_ops::activate_profile(&storage, &id)?;
    let _ = app.emit(crate::events::PROFILE_LIST_CHANGED, &meta);

    // 2) If the kernel is running, ask mihomo to reload from disk.
    let sidecar = app.state::<SidecarHandle>();
    let is_running =
        sidecar::effective_state(&app, sidecar.inner()) == sidecar::KernelState::Running;
    if !is_running {
        let _ = app.emit(
            crate::events::KERNEL_LOG,
            format!(
                "[profile] activated '{}' ({}), but kernel is not running — staged for next start",
                meta.name, meta.file_path
            ),
        );
        return Ok(ReloadResult {
            status: ReloadStatus::Staged,
            detail: "kernel not running".into(),
        });
    }

    // 3) Try hot reload via the mihomo external-controller.
    let rel = reload_via_controller(&meta.file_path).await;
    match rel {
        Ok(()) => {
            let _ = app.emit(
                crate::events::KERNEL_LOG,
                format!("[profile] mihomo reloaded '{}' via /configs", meta.name),
            );
            let _ = app.emit(crate::events::PROFILE_RELOADED, &meta);
            Ok(ReloadResult {
                status: ReloadStatus::Reloaded,
                detail: "PUT /configs?force=true ok".into(),
            })
        }
        Err(e) => {
            // 4) Fallback: restart the kernel — but never while TUN owns the
            //    ports, or the restart would fight the elevated kernel.
            if crate::core::tun::owns_ports(&app) {
                let msg = format!(
                    "[profile] reload via API failed ({e}); TUN owns the kernel — rolling back"
                );
                let _ = app.emit(crate::events::KERNEL_LOG, &msg);
                return Ok(match rollback_active_config(&app, &storage).await {
                    Ok(detail) => {
                        let _ = app.emit(crate::events::PROFILE_LIST_CHANGED, meta.id.clone());
                        ReloadResult {
                            status: ReloadStatus::RolledBack,
                            detail: format!("reload: {e}; {detail}"),
                        }
                    }
                    Err(rb) => ReloadResult {
                        status: ReloadStatus::Failed,
                        detail: format!(
                            "reload: {e}; restart suppressed (TUN active); rollback: {rb}"
                        ),
                    },
                });
            }
            let msg = format!("[profile] reload via API failed ({e}); restarting kernel");
            let _ = app.emit(crate::events::KERNEL_LOG, &msg);
            // Deref `tauri::State<SidecarHandle>` to the inner handle and clone.
            let handle = (*sidecar).clone();
            match sidecar::restart(&app, handle).await {
                Ok(()) => {
                    let _ = app.emit(crate::events::PROFILE_RELOADED, &meta);
                    Ok(ReloadResult {
                        status: ReloadStatus::Reloaded,
                        detail: "fallback: restart succeeded".into(),
                    })
                }
                Err(e2) => {
                    let msg = format!(
                        "[profile] restart fallback failed: {e2}; restoring last-good config"
                    );
                    let _ = app.emit(crate::events::KERNEL_LOG, &msg);
                    Ok(match rollback_active_config(&app, &storage).await {
                        Ok(detail) => {
                            let _ = app.emit(crate::events::PROFILE_LIST_CHANGED, meta.id.clone());
                            ReloadResult {
                                status: ReloadStatus::RolledBack,
                                detail: format!("reload: {e}; restart: {e2}; {detail}"),
                            }
                        }
                        Err(rb) => ReloadResult {
                            status: ReloadStatus::Failed,
                            detail: format!("reload: {e}; restart: {e2}; rollback failed: {rb}"),
                        },
                    })
                }
            }
        }
    }
}

// ============================================================================
// Helpers
// ============================================================================

/// Restore `config.yaml.last-good` and make the kernel run it again.
///
/// Called only after both `PUT /configs` and a kernel restart failed, and on
/// the TUN branch where a restart is impossible. Returns a human-readable
/// detail for `ReloadResult`; `Err` means there was nothing to roll back to
/// (or the restored config also failed, which should not happen because
/// `last-good` is only written from a file that parsed).
async fn rollback_active_config<R: Runtime>(
    app: &AppHandle<R>,
    storage: &ProfileStorage,
) -> Result<String, String> {
    let meta = profile_ops::rollback_to_last_good(storage)
        .map_err(|e| format!("rollback write failed: {e}"))?
        .ok_or_else(|| "no last-good snapshot available".to_string())?;

    let who = meta
        .profile_name
        .clone()
        .unwrap_or_else(|| "default config".to_string());
    let restored = format!("[profile] restored last-good config ({who})");
    let _ = app.emit(crate::events::KERNEL_LOG, restored.clone());

    let path = storage.active_config().to_string_lossy().into_owned();
    match reload_via_controller(&path).await {
        Ok(()) => {
            let detail = format!("{restored}; reload ok");
            let _ = app.emit(crate::events::KERNEL_LOG, detail.clone());
            Ok(detail)
        }
        Err(reload_err) => {
            if crate::core::tun::owns_ports(app) {
                return Err(format!(
                    "{restored}; reload: {reload_err}; restart suppressed (TUN active)"
                ));
            }
            let sidecar = app.state::<SidecarHandle>();
            let handle = (*sidecar).clone();
            sidecar::restart(app, handle)
                .await
                .map_err(|e| format!("{restored}; reload: {reload_err}; restart: {e}"))?;
            let detail = format!("{restored}; restart ok");
            let _ = app.emit(crate::events::KERNEL_LOG, detail.clone());
            Ok(detail)
        }
    }
}

fn storage_for<R: Runtime>(app: &AppHandle<R>) -> CmdResult<ProfileStorage> {
    let work_dir = sidecar::work_dir_for(app)?;
    Ok(ProfileStorage::new(&work_dir))
}

/// Run the subscription-override pipeline over freshly fetched YAML and report
/// what happened to the kernel-log stream.
///
/// **The return value is always usable YAML.** `overrides::apply` cannot fail —
/// a broken override degrades to the input plus a warning — and even the
/// failure to *resolve* the overrides directory falls back to the input, since
/// losing contact with `app_local_data_dir` is not a reason to refuse a
/// subscription update. Neither branch is an error path for the caller and
/// neither changes what the command returns.
///
/// `profile_name` is the fetched profile's display name, passed through
/// [`crate::config::profile::normalize_profile_name`] so it matches the name
/// `save_profile` will store — the per-profile layer is keyed on that name.
fn apply_overrides<R: Runtime>(app: &AppHandle<R>, profile_name: &str, raw_yaml: String) -> String {
    let dir = match override_ops::dir_for(app) {
        Ok(dir) => dir,
        Err(e) => {
            let _ = app.emit(
                crate::events::KERNEL_LOG,
                format!("[override] cannot locate the overrides dir ({e}); none applied"),
            );
            return raw_yaml;
        }
    };

    let name = profile_ops::normalize_profile_name(profile_name);
    let outcome = override_ops::apply(&dir, &name, &raw_yaml);

    for warning in &outcome.warnings {
        let _ = app.emit(crate::events::KERNEL_LOG, format!("[override] {warning}"));
    }
    if !outcome.applied.is_empty() {
        let _ = app.emit(
            crate::events::KERNEL_LOG,
            format!(
                "[override] applied {} layer(s) for '{}': {}",
                outcome.applied.len(),
                name,
                outcome.applied.join(", ")
            ),
        );
    }

    outcome.yaml
}

/// `PUT http://127.0.0.1:9091/configs?force=true` with body `{"path":"..."}`.
///
/// `pub(crate)` because the TUN path reuses it: `apply_tun_advanced` rewrites
/// the `tun:` block and then needs the same "make mihomo re-read the file"
/// call. The elevated mihomo TUN spawns listens on the same reserved
/// controller, so one helper covers both.
pub(crate) async fn reload_via_controller(file_path: &str) -> Result<(), String> {
    let url = format!(
        "http://{}/configs?force=true",
        profile_ops::RESERVED_CONTROLLER
    );
    let body = serde_json::json!({ "path": file_path }).to_string();
    // Shared controller client (no proxy, pooled): this runs on every profile
    // activation, so a per-call builder paid a fresh loopback handshake each
    // time. The 8 s budget is this call's own — a `PUT /configs` makes the
    // kernel re-read the whole file.
    let mut request = crate::core::controller_client::client()
        .put(&url)
        .timeout(Duration::from_secs(8))
        .header("Content-Type", "application/json");
    if let Some(auth) = crate::core::controller_auth::bearer() {
        request = request.header("Authorization", auth);
    }
    let resp = request
        .body(body)
        .send()
        .await
        .map_err(|e| format!("PUT {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("PUT {} -> HTTP {}", url, resp.status()));
    }
    Ok(())
}

// ============================================================================
// File-system utilities
// ============================================================================

/// `rename_profile` — Patch a profile's display `name` in the index file.
/// Used by the UI's card-level "rename" action. Empty / whitespace-only
/// names are rejected with `AppError::Config`.  The yaml file is left
/// alone (its file name remains the id-derived directory), but the
/// `ProfileIndex` is rewritten so the list reflects the new label.
#[tauri::command]
#[specta::specta]
pub fn rename_profile<R: Runtime>(
    app: AppHandle<R>,
    id: String,
    name: String,
) -> CmdResult<profile_ops::ProfileMeta> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(AppError::Config("profile name cannot be empty".into()));
    }
    if trimmed.len() > 80 {
        return Err(AppError::Config("profile name too long (>80 chars)".into()));
    }
    let storage = storage_for(&app)?;
    let mut idx = storage.read_index()?;
    let Some(slot) = idx.profiles.iter_mut().find(|p| p.id == id) else {
        return Err(AppError::Config(format!("profile id not found: {id}")));
    };
    slot.name = trimmed.to_string();
    slot.updated_at = chrono::Utc::now();
    storage.write_index(&idx)?;
    let updated = idx
        .profiles
        .iter()
        .find(|p| p.id == id)
        .cloned()
        .ok_or_else(|| AppError::Config("profile disappeared during rename".into()))?;
    let _ = app.emit(crate::events::PROFILE_LIST_CHANGED, &updated);
    Ok(updated)
}

/// `open_profile_in_editor` — Hand the on-disk yaml to whatever the
/// user has registered for `.yaml` (Notepad, VS Code, etc.).  We use
/// `ShellExecuteW` with the `edit` verb when the association supports
/// it, falling back to the `open` verb.
#[tauri::command]
#[specta::specta]
pub fn open_profile_in_editor<R: Runtime>(app: AppHandle<R>, id: String) -> CmdResult<()> {
    let storage = storage_for(&app)?;
    let path = storage.profile_yaml(&id);
    if !path.exists() {
        return Err(AppError::Config(format!(
            "profile yaml missing on disk: {}",
            path.display()
        )));
    }
    open_path_external(&path, true)?;
    Ok(())
}

/// `reveal_profile_file` — Open the profile's containing folder in the
/// system file manager with the file already selected.  Windows uses the
/// Win32 `SHOpenFolderAndSelectItems` shell API, which is exactly what
/// `explorer.exe /select,"path"` does under the hood; macOS uses
/// `open -R` and Linux falls back to opening the parent directory
/// (`xdg-open` has no selection concept).
#[tauri::command]
#[specta::specta]
pub fn reveal_profile_file<R: Runtime>(app: AppHandle<R>, id: String) -> CmdResult<()> {
    let storage = storage_for(&app)?;
    let path = storage.profile_yaml(&id);
    if !path.exists() {
        return Err(AppError::Config(format!(
            "profile yaml missing on disk: {}",
            path.display()
        )));
    }
    reveal_in_explorer(&path)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Platform shims
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
fn open_path_external(path: &std::path::Path, prefer_edit_verb: bool) -> CmdResult<()> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    // Hide the transient console for `cmd /C start` (no black flash).
    let create_no_window: u32 = 0x0800_0000;

    // Prefer `cmd /c start "" "<file>"` for the `open` verb — Windows
    // resolves the file association (Notepad / VS Code / whatever the
    // user installed for `.yaml`).  For the `edit` verb we fall back
    // to the default `open` because most editors don't register an
    // "edit" verb; the `open` verb has the same end-user result.
    //
    // The empty "" after `start` is the window title slot, not a path
    // — `start` interprets the first quoted arg as a title if it is
    // always a literal, but since we want a path there we pass "" to
    // explicitly skip the title.  Without this Windows can mangle
    // paths that start with "/".
    let verb = if prefer_edit_verb { "edit" } else { "open" };
    if verb == "open" {
        let path_arg = path.as_os_str().to_string_lossy().into_owned();
        let status = Command::new("cmd")
            .creation_flags(create_no_window)
            .args(["/C", "start", "", &path_arg])
            .status()
            .map_err(|e| AppError::Shell(format!("cmd /C start {}: {e}", path.display())))?;
        if !status.success() {
            return Err(AppError::Shell(format!(
                "cmd /C start {} exited with {}",
                path.display(),
                status
            )));
        }
    } else {
        // Fallback: run the same `open` path.
        let path_arg = path.as_os_str().to_string_lossy().into_owned();
        let status = Command::new("cmd")
            .creation_flags(create_no_window)
            .args(["/C", "start", "", &path_arg])
            .status()
            .map_err(|e| AppError::Shell(format!("cmd /C start {}: {e}", path.display())))?;
        if !status.success() {
            return Err(AppError::Shell(format!(
                "cmd /C start {} exited with {}",
                path.display(),
                status
            )));
        }
    }
    Ok(())
}

/// macOS / Linux: hand the file to the desktop's default handler.
///
/// `prefer_edit_verb` has no portable equivalent here — macOS LaunchServices
/// has a single "open with default app" verb and Linux desktops route
/// everything through the XDG MIME database — so the flag is accepted and
/// ignored rather than silently mapped onto something surprising.
///
/// Bounded via [`crate::core::proc::run_with_timeout`], like every other
/// external call in this crate: a wedged opener must surface as an error,
/// not freeze the IPC thread the UI is awaiting.
#[cfg(target_os = "macos")]
fn open_path_external(path: &std::path::Path, _prefer_edit_verb: bool) -> CmdResult<()> {
    let Some(arg) = safe_arg(path) else {
        return Err(AppError::Shell(format!(
            "refusing to open a path that is not a single existing file: {}",
            path.display()
        )));
    };
    // `open` exits as soon as LaunchServices has taken the request, so a
    // short budget is generous; the timeout only guards against a hung
    // `open` binary.
    let out = crate::core::proc::run_with_timeout("open", &[&arg], Duration::from_secs(5))
        .map_err(|e| AppError::Shell(format!("open {}: {e}", path.display())))?;
    if !out.success {
        return Err(AppError::Shell(format!(
            "open {} failed{}: {}",
            path.display(),
            if out.timed_out { " (timed out)" } else { "" },
            out.stderr.trim()
        )));
    }
    Ok(())
}

/// Same contract as the macOS branch, via the XDG MIME database.
#[cfg(target_os = "linux")]
fn open_path_external(path: &std::path::Path, _prefer_edit_verb: bool) -> CmdResult<()> {
    let Some(arg) = safe_arg(path) else {
        return Err(AppError::Shell(format!(
            "refusing to open a path that is not a single existing file: {}",
            path.display()
        )));
    };
    let out = crate::core::proc::run_with_timeout("xdg-open", &[&arg], Duration::from_secs(5))
        .map_err(|e| AppError::Shell(format!("xdg-open {}: {e}", path.display())))?;
    if !out.success {
        return Err(AppError::Shell(format!(
            "xdg-open {} failed{}: {}",
            path.display(),
            if out.timed_out { " (timed out)" } else { "" },
            out.stderr.trim()
        )));
    }
    Ok(())
}

/// Build a shell-safe argument, or `None` when the target is not a single
/// existing file.
///
/// Both `open` and `xdg-open` are invoked through `Command` (no shell), so
/// quoting is not the hazard — *argument injection* is. A path that exists
/// but is a directory, a dangling symlink, or a relative fragment must never
/// reach the opener, and neither must anything that could be mistaken for an
/// option. Canonicalising first also collapses the `..` / symlink forms that
/// made the old behaviour ambiguous.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn safe_arg(path: &std::path::Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let abs = path.canonicalize().ok()?;
    Some(abs.to_string_lossy().into_owned())
}

#[cfg(target_os = "windows")]
fn reveal_in_explorer(path: &std::path::Path) -> CmdResult<()> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    // Uniform with the rest of the Windows branch: never let a child
    // allocate a console. explorer.exe is GUI-subsystem so this is a
    // no-op in practice, but it keeps every spawn site consistent.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    // `explorer.exe /select,"<path>"` opens the parent folder in a
    // new window with the file already highlighted.  This is the
    // exact same call `SHOpenFolderAndSelectItems` makes under the
    // hood, but it doesn't need the COM-style PIDL plumbing or any
    // extra `windows` crate features.  The `/n` switch keeps the
    // call from accidentally opening an existing Explorer window.
    let arg = format!("/select,{}", path.display());
    let status = Command::new("explorer.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .arg(&arg)
        .status()
        .map_err(|e| AppError::Shell(format!("explorer.exe {arg}: {e}")))?;
    if !status.success() {
        // explorer.exe often returns 1 even on success; treat any
        // "the process ran" as success, only bail on OS-level error.
        eprintln!(
            "[profile] explorer.exe {} returned {} (usually benign)",
            arg, status
        );
    }
    Ok(())
}

/// macOS: `open -R` opens the enclosing Finder window with the file selected
/// — the direct counterpart of `explorer.exe /select,` on Windows.
#[cfg(target_os = "macos")]
fn reveal_in_explorer(path: &std::path::Path) -> CmdResult<()> {
    let Some(arg) = safe_arg(path) else {
        return Err(AppError::Shell(format!(
            "cannot reveal a path that is not a single existing file: {}",
            path.display()
        )));
    };
    let out = crate::core::proc::run_with_timeout("open", &["-R", &arg], Duration::from_secs(5))
        .map_err(|e| AppError::Shell(format!("open -R {}: {e}", path.display())))?;
    if !out.success {
        return Err(AppError::Shell(format!(
            "open -R {} failed{}: {}",
            path.display(),
            if out.timed_out { " (timed out)" } else { "" },
            out.stderr.trim()
        )));
    }
    Ok(())
}

/// Linux: the freedesktop portal has no "reveal with selection" verb, so the
/// best available behaviour is opening the parent directory. Saying so in the
/// error text keeps the UI honest about why the file is not highlighted.
#[cfg(target_os = "linux")]
fn reveal_in_explorer(path: &std::path::Path) -> CmdResult<()> {
    let Some(arg) = safe_arg(path) else {
        return Err(AppError::Shell(format!(
            "cannot reveal a path that is not a single existing file: {}",
            path.display()
        )));
    };
    let parent = std::path::Path::new(&arg)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| arg.clone());
    let out = crate::core::proc::run_with_timeout("xdg-open", &[&parent], Duration::from_secs(5))
        .map_err(|e| AppError::Shell(format!("xdg-open {parent}: {e}")))?;
    if !out.success {
        return Err(AppError::Shell(format!(
            "xdg-open {parent} failed{}: {}",
            if out.timed_out { " (timed out)" } else { "" },
            out.stderr.trim()
        )));
    }
    Ok(())
}

/// Any other non-Windows target (FreeBSD etc.): say so instead of pretending
/// to have opened anything.
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn reveal_in_explorer(path: &std::path::Path) -> CmdResult<()> {
    Err(AppError::Shell(format!(
        "revealing files in a file manager is not implemented on this platform: {}",
        path.display()
    )))
}
