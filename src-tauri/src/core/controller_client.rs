// ============================================================================
// core/controller_client.rs — one HTTP client for the local Mihomo controller.
//
// WHY THIS MODULE EXISTS
// ----------------------
// Every controller request must satisfy the same three invariants, and each
// call site used to re-derive them by hand (or forget one):
//
//   1. `no_proxy()` — a loopback request routed through the system/environment
//      proxy is forwarded to the proxy port and fails with a connect error.
//   2. `Authorization: Bearer <secret>` — the controller is started with an
//      auth secret (see `core::controller_auth`), so a bare GET answers 401.
//   3. A bounded timeout — a wedged controller must never pin a background
//      task forever.
//
// `core::watcher` (1 Hz `/configs`) and `store::sampler` (`/traffic` every 5 s)
// were the two that missed (2): they dialled the controller anonymously, so the
// push-mode snapshot silently kept its previous value and traffic history
// stopped recording. The REST facade (`commands::mihomo`) and the connections
// poller had the header but built a brand-new `reqwest::Client` — and a new TLS
// config + connection pool — per request.
//
// So: one process-wide client carrying (1) and (2), with call sites overriding
// only the timeout they actually need. The client is cheap to share (`reqwest`
// pools loopback connections internally) and the auth header is resolved per
// request, so a secret initialised after this module is first touched still
// applies.
// ============================================================================

use std::sync::OnceLock;
use std::time::Duration;

use crate::config::profile::RESERVED_CONTROLLER;

/// Default per-request ceiling. Overridable with `RequestBuilder::timeout`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);

/// Process-wide controller client. Built once; never carries credentials
/// itself (see [`get`]).
pub fn client() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            // Local controller call: bypass any system / environment proxy.
            .no_proxy()
            .timeout(DEFAULT_TIMEOUT)
            .build()
            .expect("build shared local-controller client")
    })
}

/// Absolute URL of `path` on the reserved controller address.
///
/// Deliberately fixed to `RESERVED_CONTROLLER`: the config writer stamps that
/// address onto every profile, so a second source of truth here could only
/// drift. Call sites that honour the `FLEXCLASH_CONTROLLER` override (the REST
/// facade) keep their own `base_url` and only borrow [`client`].
pub fn url(path: &str) -> String {
    format!("http://{RESERVED_CONTROLLER}{path}")
}

/// `GET path` with the controller's bearer header already attached.
pub fn get(path: &str) -> reqwest::RequestBuilder {
    let mut req = client().get(url(path));
    if let Some(bearer) = crate::core::controller_auth::bearer() {
        req = req.header(reqwest::header::AUTHORIZATION, bearer);
    }
    req
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_targets_the_reserved_controller() {
        assert_eq!(url("/configs"), "http://127.0.0.1:9091/configs");
    }

    #[test]
    fn client_is_built_once_and_reused() {
        let a = client();
        let b = client();
        assert!(std::ptr::eq(a, b));
    }
}
