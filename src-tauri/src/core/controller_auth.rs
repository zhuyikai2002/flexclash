//! Controller authentication.
//!
//! FlexClash talks to mihomo's REST/WS controller on `127.0.0.1:9091`. Binding
//! loopback is **not** an authentication boundary: every web page the user
//! visits can issue cross-origin requests to that port, and with
//! `allow-origins: ["*"]` plus `allow-private-network: true` in the kernel
//! config those requests succeed. A page could then read `/connections`
//! (every host the user visited), `PUT /configs` (swap DNS/rules) or
//! `DELETE /connections`.
//!
//! The fix is one shared secret: generated once, persisted next to the app's
//! data, injected into every config FlexClash writes, and attached to every
//! request this process makes. The renderer never sees it — it talks to Rust,
//! not to the controller.
//!
//! ## Why two UUIDs
//!
//! `uuid` is already a dependency and `Uuid::new_v4()` is backed by the OS
//! CSPRNG. Two of them (64 hex chars, ~244 bits after the version/variant
//! bits) keep the file comfortably above any brute-force budget without
//! pulling in a second RNG crate.

use std::io::Write;
use std::path::Path;
use std::sync::{OnceLock, RwLock};

use tauri::{AppHandle, Manager, Runtime};

use crate::error::AppError;

/// File name inside `app_local_data_dir()`.
const SECRET_FILE: &str = "controller.secret";

/// Anything shorter is treated as corrupt and regenerated. A real secret is
/// 64 hex chars; the floor only guards against a truncated file.
const MIN_SECRET_LEN: usize = 32;

static CACHED: OnceLock<RwLock<Option<String>>> = OnceLock::new();

fn cache() -> &'static RwLock<Option<String>> {
    CACHED.get_or_init(|| RwLock::new(None))
}

/// Load (or create) the process-wide secret. Call once from `setup`, before
/// any controller request or config write.
pub fn init<R: Runtime>(app: &AppHandle<R>) -> Result<(), AppError> {
    let dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| AppError::Path(format!("app_local_data_dir: {e}")))?;
    init_at(&dir)
}

/// Directory-scoped [`init`], for tests and head-less harnesses that have no
/// `AppHandle`. Idempotent: the existing file wins, so a restart keeps the
/// secret the running config already carries.
pub fn init_at(dir: &std::path::Path) -> Result<(), AppError> {
    std::fs::create_dir_all(dir)?;
    let secret = load_or_create(&dir.join(SECRET_FILE))?;
    let mut slot = cache()
        .write()
        .map_err(|_| AppError::Other("controller secret cache poisoned".into()))?;
    *slot = Some(secret);
    Ok(())
}

/// The secret, if `init` has run.
///
/// The environment fallback exists for the head-less `geodata-smoke` harness,
/// which has no `AppHandle` to initialise from. It grants no privilege a
/// same-user process did not already have (the file is readable by that user),
/// and it is ignored once `init` has populated the cache.
pub fn secret() -> Option<String> {
    if let Some(cached) = cache().read().ok().and_then(|s| s.clone()) {
        return Some(cached);
    }
    std::env::var("FLEXCLASH_CONTROLLER_SECRET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// `Authorization: Bearer <secret>` ready to hand to `reqwest` / `tungstenite`.
pub fn bearer() -> Option<String> {
    secret().map(|s| format!("Bearer {s}"))
}

/// True once a non-empty secret is available. Callers that build configs use
/// this to decide whether the field can be written.
pub fn is_active() -> bool {
    secret().is_some_and(|s| !s.trim().is_empty())
}

fn load_or_create(path: &Path) -> Result<String, AppError> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        let trimmed = existing.trim();
        if is_valid(trimmed) {
            return Ok(trimmed.to_string());
        }
        eprintln!(
            "[controller-auth] {} is corrupt (len {}); regenerating",
            path.display(),
            trimmed.len()
        );
    }
    let secret = generate_secret();
    write_private(path, &secret)?;
    Ok(secret)
}

fn generate_secret() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// A persisted secret is valid when it is long enough and contains no
/// whitespace/control characters (which would break the YAML scalar and the
/// `Authorization` header alike).
fn is_valid(secret: &str) -> bool {
    secret.len() >= MIN_SECRET_LEN && !secret.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Write atomically with owner-only permissions.
///
/// The temp file lives in the same directory so the rename stays atomic on
/// every platform. Unix gets `0600`; Windows inherits the per-user ACL of
/// `%LOCALAPPDATA%`, which is already restricted to the current user.
fn write_private(path: &Path, secret: &str) -> Result<(), AppError> {
    let tmp = path.with_extension("tmp");
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(secret.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_secret_is_long_hex() {
        let s = generate_secret();
        assert_eq!(s.len(), 64, "two UUIDs are 64 hex chars: {s}");
        assert!(s.chars().all(|c| c.is_ascii_hexdigit()), "not hex: {s}");
        assert!(is_valid(&s));
    }

    #[test]
    fn short_or_whitespace_secrets_are_rejected() {
        assert!(!is_valid(""));
        assert!(!is_valid("short"));
        assert!(!is_valid(&format!("{}\n", "a".repeat(64))));
    }

    #[test]
    fn load_or_create_reuses_an_existing_file() {
        let dir = std::env::temp_dir().join(format!(
            "flexclash-auth-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SECRET_FILE);

        let first = load_or_create(&path).unwrap();
        let second = load_or_create(&path).unwrap();
        assert_eq!(first, second);
        assert!(is_valid(&first));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "secret must be owner-only");
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn init_at_publishes_a_stable_secret() {
        // `init_at` is what `init(app)` calls; this covers the path that a
        // `cargo test` build cannot reach through an `AppHandle`.
        let dir = std::env::temp_dir().join(format!(
            "flexclash-auth-init-{}",
            uuid::Uuid::new_v4().simple()
        ));

        init_at(&dir).unwrap();
        let first = secret().expect("secret after init_at");
        assert!(is_valid(&first));
        assert!(is_active());

        // A second boot must reuse the on-disk value, otherwise every already
        // written config would be locked out of its own controller.
        init_at(&dir).unwrap();
        assert_eq!(secret().as_deref(), Some(first.as_str()));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn corrupt_file_is_regenerated() {
        let dir = std::env::temp_dir().join(format!(
            "flexclash-auth-corrupt-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SECRET_FILE);
        std::fs::write(&path, "short\n").unwrap();

        let secret = load_or_create(&path).unwrap();
        assert!(is_valid(&secret));
        assert_ne!(secret, "short");

        std::fs::remove_dir_all(&dir).ok();
    }
}
