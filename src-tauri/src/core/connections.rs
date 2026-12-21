// ============================================================================
// core/connections.rs — conditional connection-pool management.
//
// WHY THIS MODULE EXISTS
// ----------------------
// Mihomo exposes two connection-killing verbs on the controller, and no more:
//
//     GET    /connections            -> the live Snapshot (typed metadata)
//     DELETE /connections/{id}       -> close one connection by UUID
//     DELETE /connections            -> close *every* connection
//
// There is deliberately no "close connections matching X" endpoint. That is the
// gap this module fills: fetch the snapshot, filter it by a typed predicate
// over `TrackerInfo.metadata`, and DELETE the survivors one by one.
//
// The predicate (`ConnectionFilter`) is a *flat* AND of optional fields. It is
// intentionally NOT a composable query DSL — an empty filter matches nothing
// (see `is_empty` below) and is rejected before any DELETE, so a malformed or
// over-broad request can never nuke the whole pool. "Kill everything" stays an
// explicit, separate verb (`close_all_mihomo_connections`).
//
// LAYERING
// --------
// `core/` must never depend on `commands/`, so the HTTP client lives here (it
// mirrors the controller dialect already used by `commands/mihomo.rs` and
// `core/ingest.rs`) and the Tauri commands in `commands/mihomo.rs` are thin
// wrappers. The matching logic (`filter_ids`) is pure and unit-tested without
// any kernel.
//
// RATE LIMITING
// -------------
// A condition that matches hundreds of connections would otherwise fire the
// same number of DELETEs back-to-back and hammer the controller. Each DELETE is
// therefore spaced by `DELETE_SPACING` and a single call stops after
// `MAX_KILLS_PER_CALL`; `KillReport.matched` still reports the full count so the
// caller can see it was truncated (`matched > killed`).
// ============================================================================

use std::time::Duration;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use specta::Type;

use crate::config::profile::RESERVED_CONTROLLER;
use crate::core::urlenc::percent_encode;
use crate::error::AppError;

type Result<T> = std::result::Result<T, AppError>;

const DEFAULT_TIMEOUT_MS: u64 = 5_000;
/// Spacing between consecutive DELETEs so a broad match cannot storm the
/// controller.
const DELETE_SPACING: Duration = Duration::from_millis(50);
/// Hard cap on DELETEs issued by a single `kill_by_filter` call.
const MAX_KILLS_PER_CALL: usize = 100;

// ---------------------------------------------------------------------------
// Typed snapshot (mirrors mihomo `hub/route/connections.go` + `TrackerInfo`)
// ---------------------------------------------------------------------------

/// `GET /connections` response body.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ConnectionsSnapshot {
    #[serde(default, rename = "downloadTotal")]
    pub download_total: u64,
    #[serde(default, rename = "uploadTotal")]
    pub upload_total: u64,
    /// `null` with zero live connections — **not** a missing key.
    ///
    /// `#[serde(default)]` alone only covers an absent field, so a bare
    /// `..."connections":null...` (what mihomo actually sends on an idle
    /// kernel) failed to deserialize and blanked the whole monitor.
    #[serde(default, deserialize_with = "null_as_empty")]
    pub connections: Vec<ConnectionInfo>,
}

/// Accept both `null` and a missing key as "no connections".
fn null_as_empty<'de, D>(deserializer: D) -> std::result::Result<Vec<ConnectionInfo>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Vec<ConnectionInfo>>::deserialize(deserializer)?.unwrap_or_default())
}

/// One live connection (`tunnel/statistic/tracker.go::TrackerInfo`).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Type)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionInfo {
    pub id: String,
    /// Present for nearly every connection, but mihomo leaves it `null` for a
    /// bare handful (e.g. some early bootstrap sockets), so it is optional and
    /// a filter over metadata-only fields simply cannot match such a row.
    #[serde(default)]
    pub metadata: Option<ConnectionMetadata>,
    #[serde(default)]
    pub upload: u64,
    #[serde(default)]
    pub download: u64,
    #[serde(default)]
    pub start: String,
    #[serde(default)]
    pub chains: Vec<String>,
    #[serde(default)]
    pub rule: String,
    #[serde(default, rename = "rulePayload")]
    pub rule_payload: String,
    #[serde(default, rename = "providerChains")]
    pub provider_chains: Vec<String>,
}

/// `constant/metadata.go::Metadata` — the strongly-typed filter source.
///
/// Field renames are explicit because mihomo's JSON keys are not uniformly
/// camelCase (`sourceIP`, `destinationPort`, `processPath`, `sniffHost` …).
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Type)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionMetadata {
    #[serde(default)]
    pub network: String,
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default, rename = "sourceIP")]
    pub source_ip: String,
    #[serde(default, rename = "destinationIP")]
    pub destination_ip: String,
    #[serde(default, rename = "sourcePort")]
    pub source_port: String,
    #[serde(default, rename = "destinationPort")]
    pub destination_port: String,
    #[serde(default)]
    pub host: String,
    #[serde(default, rename = "sniffHost")]
    pub sniff_host: String,
    #[serde(default)]
    pub process: String,
    #[serde(default, rename = "processPath")]
    pub process_path: String,
    #[serde(default, rename = "dnsMode")]
    pub dns_mode: String,
    #[serde(default, rename = "remoteDestination")]
    pub remote_destination: String,
    #[serde(default, rename = "inboundName")]
    pub inbound_name: String,
}

// ---------------------------------------------------------------------------
// Filter
// ---------------------------------------------------------------------------

/// A flat, AND-combined predicate over a connection's metadata.
///
/// Every `Some` field must match; a `None` field is a wildcard. All fields
/// match as case-insensitive substrings except `destination`, which matches the
/// destination IP exactly, or the `IP:port` form as a prefix.
#[derive(Clone, Debug, Default, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionFilter {
    /// Match `metadata.host` or `metadata.sniffHost`.
    pub host: Option<String>,
    /// Match `metadata.process` or `metadata.processPath`.
    pub process: Option<String>,
    /// Match the matched rule (`rule` or `rulePayload`).
    pub rule: Option<String>,
    /// Match any element of `chains` or `providerChains` (egress proxy).
    pub proxy: Option<String>,
    /// Match the destination IP (exact) or `IP:port` (prefix).
    pub destination: Option<String>,
}

impl ConnectionFilter {
    /// An empty filter matches nothing and must never be turned into a kill
    /// operation: it is the foot-gun that would otherwise mean "close the whole
    /// pool" through an accidentally-`{}`-shaped request.
    pub fn is_empty(&self) -> bool {
        self.host.is_none()
            && self.process.is_none()
            && self.rule.is_none()
            && self.proxy.is_none()
            && self.destination.is_none()
    }
}

/// Case-insensitive substring test.
fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

/// Does `conn` satisfy every specified field of `filter`?
fn matches(conn: &ConnectionInfo, filter: &ConnectionFilter) -> bool {
    let meta = conn.metadata.as_ref();

    if let Some(needle) = &filter.host {
        let hit = meta
            .map(|m| contains_ci(&m.host, needle) || contains_ci(&m.sniff_host, needle))
            .unwrap_or(false);
        if !hit {
            return false;
        }
    }
    if let Some(needle) = &filter.process {
        let hit = meta
            .map(|m| contains_ci(&m.process, needle) || contains_ci(&m.process_path, needle))
            .unwrap_or(false);
        if !hit {
            return false;
        }
    }
    if let Some(needle) = &filter.rule {
        if !(contains_ci(&conn.rule, needle) || contains_ci(&conn.rule_payload, needle)) {
            return false;
        }
    }
    if let Some(needle) = &filter.proxy {
        let hit = conn
            .chains
            .iter()
            .chain(conn.provider_chains.iter())
            .any(|chain| contains_ci(chain, needle));
        if !hit {
            return false;
        }
    }
    if let Some(needle) = &filter.destination {
        let hit = meta
            .map(|m| destination_matches(&m.destination_ip, &m.destination_port, needle))
            .unwrap_or(false);
        if !hit {
            return false;
        }
    }

    true
}

/// `IP` matches exactly; `IP:port` matches as a prefix of `ip:port`.
fn destination_matches(ip: &str, port: &str, needle: &str) -> bool {
    if needle.contains(':') {
        format!("{ip}:{port}").starts_with(needle)
    } else {
        ip == needle
    }
}

/// Project the snapshot down to the UUIDs that satisfy `filter`.
pub fn filter_ids(snapshot: &ConnectionsSnapshot, filter: &ConnectionFilter) -> Vec<String> {
    snapshot
        .connections
        .iter()
        .filter(|c| matches(c, filter))
        .map(|c| c.id.clone())
        .collect()
}

// ---------------------------------------------------------------------------
// Kill report
// ---------------------------------------------------------------------------

/// The outcome of a conditional kill.
#[derive(Clone, Debug, Default, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct KillReport {
    /// How many connections matched the filter (before any DELETE).
    pub matched: usize,
    /// How many DELETEs the controller accepted.
    pub killed: usize,
    /// How many DELETEs failed (connection already gone, controller hiccup…).
    pub failed: usize,
    /// The UUIDs that were successfully closed.
    pub killed_ids: Vec<String>,
}

// ---------------------------------------------------------------------------
// Controller HTTP
// ---------------------------------------------------------------------------

/// Address of the kernel's REST controller, honouring the same env override the
/// `commands/mihomo.rs` façade uses so a scratch kernel can be driven in tests.
fn base_url() -> String {
    let addr = std::env::var("FLEXCLASH_CONTROLLER")
        .ok()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| RESERVED_CONTROLLER.to_string());
    // Never hand `localhost` to reqwest for the loopback controller: an
    // IPv6-first resolver can pick `::1` while mihomo listens on IPv4 only.
    let addr = match addr.strip_prefix("localhost:") {
        Some(rest) => format!("127.0.0.1:{rest}"),
        None => addr,
    };
    format!("http://{addr}")
}

/// Fire one request and return the raw body bytes (empty on 204).
async fn request(method: reqwest::Method, path: &str, timeout_ms: u64) -> Result<Vec<u8>> {
    let client = reqwest::Client::builder()
        // Local controller calls must never be routed through a system /
        // environment proxy, or loopback requests get forwarded to the
        // proxy port and fail with a connect error.
        .no_proxy()
        .timeout(Duration::from_millis(timeout_ms))
        .build()
        .map_err(|e| AppError::Mihomo(format!("build http client: {e}")))?;

    let url = format!("{}{}", base_url(), path);
    let mut req = client.request(method, &url);
    if let Some(auth) = crate::core::controller_auth::bearer() {
        req = req.header("Authorization", auth);
    }
    let resp = req.send().await.map_err(|e| {
        if e.is_connect() {
            AppError::Mihomo("mihomo not reachable — is the kernel running?".into())
        } else {
            AppError::Mihomo(format!("request {url}: {e}"))
        }
    })?;

    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| AppError::Mihomo(format!("read {url}: {e}")))?;

    if !status.is_success() {
        let text = String::from_utf8_lossy(&bytes).into_owned();
        return Err(AppError::Mihomo(format!(
            "mihomo HTTP {status} on {path}: {}",
            if text.trim().is_empty() {
                "(empty body)"
            } else {
                text.trim()
            }
        )));
    }
    Ok(bytes.to_vec())
}

async fn get_json<T: DeserializeOwned>(path: &str, timeout_ms: u64) -> Result<T> {
    let bytes = request(reqwest::Method::GET, path, timeout_ms).await?;
    serde_json::from_slice(&bytes).map_err(|e| AppError::Mihomo(format!("parse {path}: {e}")))
}

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

/// `GET /connections`, parsed into the typed snapshot.
pub async fn fetch_snapshot() -> Result<ConnectionsSnapshot> {
    get_json("/connections", DEFAULT_TIMEOUT_MS).await
}

/// `DELETE /connections/{id}` — close exactly one connection.
pub async fn kill_one(id: &str) -> Result<()> {
    let path = format!("/connections/{}", percent_encode(id));
    request(reqwest::Method::DELETE, &path, DEFAULT_TIMEOUT_MS)
        .await
        .map(|_| ())
}

/// `GET /connections` → filter → rate-limited `DELETE /connections/{id}` loop.
pub async fn kill_by_filter(filter: &ConnectionFilter) -> Result<KillReport> {
    if filter.is_empty() {
        return Err(AppError::Mihomo(
            "refusing to kill: empty filter would match the whole pool".into(),
        ));
    }

    let snapshot = fetch_snapshot().await?;
    let ids = filter_ids(&snapshot, filter);

    let mut report = KillReport {
        matched: ids.len(),
        ..KillReport::default()
    };

    for id in ids.into_iter().take(MAX_KILLS_PER_CALL) {
        match kill_one(&id).await {
            Ok(()) => {
                report.killed += 1;
                report.killed_ids.push(id);
            }
            Err(_) => report.failed += 1,
        }
        // Space the DELETEs so a broad match cannot storm the controller.
        tokio::time::sleep(DELETE_SPACING).await;
    }

    Ok(report)
}

// ---------------------------------------------------------------------------
// Delta channel
// ---------------------------------------------------------------------------
//
// Mihomo's `/connections` only speaks in full snapshots: every change re-sends
// all live connections (10k rows ≈ 3–5 MB of JSON). Polling that at 1–2 Hz and
// shipping the raw string to the renderer means re-parsing and re-projecting
// every row on the UI thread for a handful of real changes.
//
// This cache keeps the previous snapshot on the Rust side and answers with the
// difference, so the renderer's cost is O(changed) instead of O(total). It is
// deliberately *stateful*: a `seq` is handed out with every reply, and a client
// that presents a stale `seq` gets a full frame instead of a delta (a missed
// frame must never leave the UI diverged from the kernel).

/// What changed since the caller's last `seq`.
#[derive(Clone, Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionsDelta {
    /// Monotonic sequence of this reply; pass it back as `since`.
    pub seq: u64,
    /// `Some` when the caller is too far behind: the whole live set, in which
    /// case `ups`/`removes` are empty and the client should replace its rows.
    pub full: Option<Vec<ConnectionInfo>>,
    /// New or changed connections (byte counters moved, rule re-matched, …).
    pub ups: Vec<ConnectionInfo>,
    /// Ids that are no longer live.
    pub removes: Vec<String>,
    /// Totals are always sent: they change every frame even when no row does.
    pub upload_total: u64,
    pub download_total: u64,
    /// Live connection count, so the UI does not have to recount.
    pub total: usize,
}

#[derive(Default)]
struct DeltaCache {
    seq: u64,
    live: std::collections::HashMap<String, ConnectionInfo>,
}

static DELTA_CACHE: std::sync::Mutex<Option<DeltaCache>> = std::sync::Mutex::new(None);

/// Diff `snapshot` against the cached one and advance the sequence.
///
/// `since == Some(previous seq)` yields a delta; anything else (first call, a
/// skipped poll, a kernel restart) yields a full frame. Ordering inside a delta
/// is sorted by id so the renderer's row order is reproducible, which keeps the
/// "identical frame" hash stable.
pub fn delta_from_snapshot(snapshot: ConnectionsSnapshot, since: Option<u64>) -> ConnectionsDelta {
    let mut guard = DELTA_CACHE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let cache = guard.get_or_insert_with(DeltaCache::default);
    compute_delta(cache, snapshot, since)
}

/// The actual diff, against an explicit cache.
///
/// Tests each get their own `DeltaCache`: the process-global one would make
/// them race (cargo runs them in parallel) and depend on execution order.
fn compute_delta(
    cache: &mut DeltaCache,
    snapshot: ConnectionsSnapshot,
    since: Option<u64>,
) -> ConnectionsDelta {
    let previous_seq = cache.seq;
    let incremental = previous_seq > 0 && since == Some(previous_seq);

    let upload_total = snapshot.upload_total;
    let download_total = snapshot.download_total;

    let mut incoming = std::collections::HashMap::with_capacity(snapshot.connections.len());
    for info in snapshot.connections {
        incoming.insert(info.id.clone(), info);
    }

    let mut ups = Vec::new();
    let mut removes = Vec::new();
    if incremental {
        for (id, info) in &incoming {
            if cache.live.get(id) != Some(info) {
                ups.push(info.clone());
            }
        }
        for id in cache.live.keys() {
            if !incoming.contains_key(id) {
                removes.push(id.clone());
            }
        }
        ups.sort_by(|a, b| a.id.cmp(&b.id));
        removes.sort();
    }

    cache.seq = previous_seq + 1;
    cache.live = incoming;

    let total = cache.live.len();
    let full = if incremental {
        None
    } else {
        let mut all: Vec<ConnectionInfo> = cache.live.values().cloned().collect();
        all.sort_by(|a, b| a.id.cmp(&b.id));
        Some(all)
    };

    ConnectionsDelta {
        seq: cache.seq,
        full,
        ups,
        removes,
        upload_total,
        download_total,
        total,
    }
}

#[cfg(test)]
mod delta_tests {
    use super::*;

    /// Each test owns its cache, so parallel execution cannot interleave.
    fn cache() -> DeltaCache {
        DeltaCache::default()
    }

    fn info(id: &str, up: u64) -> ConnectionInfo {
        ConnectionInfo {
            id: id.to_string(),
            metadata: None,
            upload: up,
            download: 0,
            start: String::new(),
            chains: Vec::new(),
            rule: String::new(),
            rule_payload: String::new(),
            provider_chains: Vec::new(),
        }
    }

    fn snap(conns: Vec<ConnectionInfo>) -> ConnectionsSnapshot {
        ConnectionsSnapshot {
            upload_total: 10,
            download_total: 20,
            connections: conns,
        }
    }

    #[test]
    fn first_call_is_always_full() {
        let mut c = cache();
        let d = compute_delta(&mut c, snap(vec![info("a", 1)]), None);
        let full = d.full.expect("first frame must be full");
        assert_eq!(full.len(), 1);
        assert!(d.ups.is_empty() && d.removes.is_empty());
        assert_eq!(d.total, 1);
    }

    #[test]
    fn following_the_seq_yields_only_changes() {
        let mut c = cache();
        let first = compute_delta(&mut c, snap(vec![info("a", 1), info("b", 2)]), None);

        // Same rows, one counter moved: exactly one ups, no removes.
        let second = compute_delta(
            &mut c,
            snap(vec![info("a", 5), info("b", 2)]),
            Some(first.seq),
        );
        assert!(second.full.is_none(), "a follower must get a delta");
        assert_eq!(second.ups.len(), 1);
        assert_eq!(second.ups[0].id, "a");
        assert!(second.removes.is_empty());

        // A vanished row becomes a remove.
        let third = compute_delta(&mut c, snap(vec![info("a", 5)]), Some(second.seq));
        assert!(third.full.is_none());
        assert!(third.ups.is_empty(), "unchanged rows must not be resent");
        assert_eq!(third.removes, vec!["b".to_string()]);
    }

    #[test]
    fn a_stale_seq_forces_a_full_frame() {
        let mut c = cache();
        let first = compute_delta(&mut c, snap(vec![info("a", 1)]), None);
        let _skipped = compute_delta(&mut c, snap(vec![info("a", 2)]), Some(first.seq));

        // Presenting the *first* seq again means one frame was lost.
        let late = compute_delta(&mut c, snap(vec![info("a", 3)]), Some(first.seq));
        assert!(
            late.full.is_some(),
            "a client that missed a frame must be resynchronised, not patched"
        );
        assert!(late.ups.is_empty() && late.removes.is_empty());
    }

    /// A byte-for-byte response captured from a live mihomo 1.19 kernel.
    ///
    /// The hand-written case above documents intent; this one pins the actual
    /// JSON, including fields we ignore (`sourceGeoIP`, `inboundUser`, …) and
    /// the `providerChains: [""]` shape that a stricter type would reject.
    #[test]
    fn parses_a_captured_controller_response() {
        let raw = include_str!("../../tests/fixtures/controller-connections.json");
        let snapshot: ConnectionsSnapshot =
            serde_json::from_str(raw).expect("captured frame must parse");
        assert_eq!(snapshot.connections.len(), 1);

        let c = &snapshot.connections[0];
        let meta = c.metadata.as_ref().expect("metadata present");
        assert_eq!(meta.network, "tcp");
        assert_eq!(meta.kind, "HTTP");
        assert_eq!(meta.host, "example.com");
        assert_eq!(meta.destination_port, "80");
        assert_eq!(meta.inbound_name, "DEFAULT-MIXED");
        assert_eq!(meta.remote_destination, "104.20.23.154");
        assert_eq!(c.chains, vec!["DIRECT".to_string()]);

        let d = compute_delta(&mut cache(), snapshot, None);
        let full = d.full.expect("first frame is full");
        assert_eq!(full.len(), 1);
        assert_eq!(d.total, 1);
    }

    /// The controller's real field names (`sourceIP`, `processPath`,
    /// `rulePayload`) must keep deserialising now that the struct also
    /// serialises with `rename_all = "camelCase"` for the UI.
    ///
    /// Real output from an idle kernel: `"connections": null`. The monitor
    /// must render "nothing connected", not an error banner.
    #[test]
    fn tolerates_a_null_connections_array() {
        let snapshot: ConnectionsSnapshot = serde_json::from_str(
            r#"{"downloadTotal":0,"uploadTotal":0,"connections":null,"memory":0}"#,
        )
        .expect("null must deserialize to an empty list");
        assert!(snapshot.connections.is_empty());
        let d = compute_delta(&mut cache(), snapshot, None);
        assert!(d.full.expect("full frame").is_empty());
        assert_eq!(d.total, 0);
    }

    #[test]
    fn parses_the_controller_shape_and_reports_it() {
        let raw = r#"{
            "downloadTotal": 4096,
            "uploadTotal": 2048,
            "connections": [{
                "id": "c1",
                "metadata": {
                    "network": "tcp",
                    "type": "HTTP",
                    "sourceIP": "192.168.1.5",
                    "destinationIP": "93.184.216.34",
                    "sourcePort": "51514",
                    "destinationPort": "443",
                    "host": "example.com",
                    "process": "curl",
                    "processPath": "/usr/bin/curl",
                    "sniffHost": "example.com"
                },
                "upload": 100,
                "download": 200,
                "start": "2026-12-22T00:00:00Z",
                "chains": ["Proxy", "HK-01"],
                "rule": "DOMAIN-SUFFIX,example.com,Proxy",
                "rulePayload": "example.com",
                "providerChains": []
            }]
        }"#;
        let snapshot: ConnectionsSnapshot = serde_json::from_str(raw).unwrap();
        let mut c = cache();
        let d = compute_delta(&mut c, snapshot, None);
        let full = d.full.expect("first call is full");
        assert_eq!(full.len(), 1);
        let c = &full[0];
        let meta = c.metadata.as_ref().expect("metadata parsed");
        assert_eq!(meta.host, "example.com");
        assert_eq!(meta.source_ip, "192.168.1.5");
        assert_eq!(meta.destination_port, "443");
        assert_eq!(meta.process_path, "/usr/bin/curl");
        assert_eq!(c.chains, vec!["Proxy".to_string(), "HK-01".to_string()]);
        assert_eq!(c.rule_payload, "example.com");
        assert_eq!(d.upload_total, 2048);
        assert_eq!(d.download_total, 4096);
    }

    #[test]
    fn totals_survive_a_delta_with_no_row_changes() {
        let mut c = cache();
        let first = compute_delta(&mut c, snap(vec![info("a", 1)]), None);
        let second = compute_delta(&mut c, snap(vec![info("a", 1)]), Some(first.seq));
        assert_eq!(second.upload_total, 10);
        assert_eq!(second.download_total, 20);
        assert!(second.ups.is_empty() && second.removes.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(id: &str, metadata: ConnectionMetadata) -> ConnectionInfo {
        ConnectionInfo {
            id: id.to_string(),
            metadata: Some(metadata),
            upload: 0,
            download: 0,
            start: String::new(),
            chains: Vec::new(),
            rule: String::new(),
            rule_payload: String::new(),
            provider_chains: Vec::new(),
        }
    }

    fn meta_with(host: &str, process: &str, ip: &str, port: &str) -> ConnectionMetadata {
        ConnectionMetadata {
            host: host.to_string(),
            process: process.to_string(),
            destination_ip: ip.to_string(),
            destination_port: port.to_string(),
            ..ConnectionMetadata::default()
        }
    }

    #[test]
    fn empty_filter_is_empty() {
        assert!(ConnectionFilter::default().is_empty());
        let f = ConnectionFilter {
            host: Some("x".into()),
            ..ConnectionFilter::default()
        };
        assert!(!f.is_empty());
    }

    #[test]
    fn host_matches_case_insensitive_substring() {
        let s = ConnectionsSnapshot {
            connections: vec![conn("a", meta_with("Example.COM", "", "", ""))],
            ..ConnectionsSnapshot::default()
        };
        let f = ConnectionFilter {
            host: Some("example".into()),
            ..ConnectionFilter::default()
        };
        assert_eq!(filter_ids(&s, &f), vec!["a"]);
    }

    #[test]
    fn host_also_matches_sniff_host() {
        let mut m = meta_with("", "", "", "");
        m.sniff_host = "cdn.example.net".into();
        let s = ConnectionsSnapshot {
            connections: vec![conn("a", m)],
            ..ConnectionsSnapshot::default()
        };
        let f = ConnectionFilter {
            host: Some("example.net".into()),
            ..ConnectionFilter::default()
        };
        assert_eq!(filter_ids(&s, &f), vec!["a"]);
    }

    #[test]
    fn proxy_matches_chain_element() {
        let mut c = conn("a", ConnectionMetadata::default());
        c.chains = vec!["DIRECT".into(), "HK-01".into()];
        let s = ConnectionsSnapshot {
            connections: vec![c],
            ..ConnectionsSnapshot::default()
        };
        let f = ConnectionFilter {
            proxy: Some("hk-01".into()),
            ..ConnectionFilter::default()
        };
        assert_eq!(filter_ids(&s, &f), vec!["a"]);
    }

    #[test]
    fn destination_exact_ip_and_port_prefix() {
        let s = ConnectionsSnapshot {
            connections: vec![conn("a", meta_with("", "", "1.2.3.4", "443"))],
            ..ConnectionsSnapshot::default()
        };
        let ip_only = ConnectionFilter {
            destination: Some("1.2.3.4".into()),
            ..ConnectionFilter::default()
        };
        assert_eq!(filter_ids(&s, &ip_only), vec!["a"]);
        let ip_port = ConnectionFilter {
            destination: Some("1.2.3.4:44".into()),
            ..ConnectionFilter::default()
        };
        assert_eq!(filter_ids(&s, &ip_port), vec!["a"]);
        let wrong = ConnectionFilter {
            destination: Some("1.2.3.5".into()),
            ..ConnectionFilter::default()
        };
        assert!(filter_ids(&s, &wrong).is_empty());
    }

    #[test]
    fn and_semantics_require_all_fields() {
        let s = ConnectionsSnapshot {
            connections: vec![
                conn("a", meta_with("example.com", "chrome", "1.2.3.4", "443")),
                conn("b", meta_with("example.com", "firefox", "1.2.3.4", "443")),
            ],
            ..ConnectionsSnapshot::default()
        };
        let f = ConnectionFilter {
            host: Some("example.com".into()),
            process: Some("chrome".into()),
            ..ConnectionFilter::default()
        };
        assert_eq!(filter_ids(&s, &f), vec!["a"]);
    }

    #[test]
    fn missing_metadata_never_matches_metadata_filters() {
        let mut c = conn("a", ConnectionMetadata::default());
        c.metadata = None;
        let s = ConnectionsSnapshot {
            connections: vec![c],
            ..ConnectionsSnapshot::default()
        };
        let f = ConnectionFilter {
            host: Some("example.com".into()),
            ..ConnectionFilter::default()
        };
        assert!(filter_ids(&s, &f).is_empty());
    }
}
