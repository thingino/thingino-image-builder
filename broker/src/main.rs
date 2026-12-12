//! Thingino Image Builder broker — control plane + scheduler.
//!
//! It NEVER builds. It:
//!   * serves the static frontend (same-origin, no CORS),
//!   * issues a per-user id (cookie + `X-Builder-Uid` mirror) and rate-limits
//!     per user and per IP bucket (IPv4 /32, IPv6 /64),
//!   * holds a global concurrency cap (default 6) with a FIFO queue,
//!   * dispatches `repository_dispatch` (event `web-build`) and tracks each
//!     build's lifecycle in SQLite (survives restarts),
//!   * correlates each build to its Actions run to detect completion/failure
//!     and to cancel it,
//!   * reaps finished builds after a retention window — deleting the release
//!     asset AND the Actions run (build-log history),
//!   * writes an audit event for everything,
//!   * exposes an admin API (stats + global kill switch) behind ADMIN_TOKEN.
//!
//! Env: GITHUB_TOKEN, GITHUB_REPO (required); BIND_ADDR (default [::]:8080),
//! STATIC_DIR, DB_PATH, DEFCONFIGS_PATH, ROLLING_TAG, PER_USER_HOURLY_LIMIT,
//! PER_IP_HOURLY_LIMIT, MAX_CONCURRENT_BUILDS, MAX_QUEUE, RETENTION_SECS,
//! FAILED_RETENTION_SECS, BUILD_TIMEOUT_SECS, IP_HEADER, ADMIN_TOKEN.

use std::{
    collections::{BTreeMap, HashSet},
    net::{IpAddr, SocketAddr},
    sync::{Arc, LazyLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

// parking_lot mutexes don't poison: a panic while holding the lock releases it
// cleanly instead of wedging every later `.lock()` (which would kill the scheduler).
use parking_lot::Mutex;

use axum::{
    body::Bytes,
    extract::{ConnectInfo, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::json;
use tower_http::services::ServeDir;
use uuid::Uuid;

const WINDOW_SECS: i64 = 3600;
const DAY_SECS: i64 = 86400;
const THINGINO_CACHE_SECS: i64 = 300; // trust a resolved commit/list this long
const SESSION_TTL_SECS: i64 = 8 * 3600;
// Sliding inactivity timeout: any authenticated admin request refreshes the session; one
// idle for this long is dropped. SESSION_TTL_SECS stays the absolute cap. The admin page
// enforces the same window client-side on real user input, so its 10s stats poll can't
// keep an abandoned-but-visible tab logged in forever (admin.js).
const SESSION_IDLE_SECS: i64 = 2 * 3600;
const TOKEN_REFRESH_SECS: i64 = 3300; // re-mint the App token before its ~1h expiry
const RELEASE_CACHE_SECS: i64 = 600;
const EVENT_TTL_SECS: i64 = 7 * DAY_SECS; // prune audit events older than this
const EXPIRED_BUILD_TTL_SECS: i64 = 7 * DAY_SECS; // drop long-expired build rows
const LOGIN_FAIL_WINDOW_SECS: i64 = 900; // admin-login throttle window
const LOGIN_FAIL_MAX: i64 = 10; // ...and max failures within it per IP

struct Config {
    github_token: Option<String>,
    github_app_id: Option<String>,
    github_app_installation_id: Option<String>,
    github_app_key: Option<Vec<u8>>,
    app_mode: bool,
    github_repo: String,
    thingino_repo: String,
    rolling_tag: String,
    per_user_hourly: i64,
    per_ip_hourly: i64,
    global_hourly: i64,
    max_concurrent: i64,
    max_queue: i64,
    retention_secs: i64,
    failed_retention_secs: i64,
    build_timeout_secs: i64,
    ip_header: Option<String>,
    admin_token: Option<String>,
    admin_totp_secret: Option<String>,
    /// AES-256-GCM key (32 bytes) sealing admins.totp_secret at rest; absent = plaintext
    /// legacy mode. See seal_totp/open_totp for the format and migration story.
    totp_enc_key: Option<Vec<u8>>,
    update_marker: Option<String>,
}

/// Thingino's pinned commit + the buildable defconfig list AT that commit, for one
/// branch. Seeded from the baked defconfigs.json, then refreshed live from GitHub so
/// new boards appear without a redeploy. List and commit always move together. One of
/// these is cached per branch (master/ciao/stable) in `AppState.thingino`.
#[derive(Clone)]
struct Thingino {
    commit: Option<String>,
    list: Arc<Vec<String>>,
    set: Arc<HashSet<String>>,
    list_commit: Option<String>,
    fetched_at: i64,
}

/// One selectable extra build option (e.g. NetConsole). The catalog lives in
/// `build-options.json` at the repo root, shared verbatim with the Cloudflare Worker so
/// the two backends cannot drift, and is compiled into the binary. It is the single
/// source of truth: a request may only carry ids it contains, so arbitrary config lines
/// can never reach the build. `defs` holds the Buildroot config lines the id expands
/// to; the workflow injects them through thingino's user-layer `local.fragment`.
/// `label`/`desc`/`warn` map a primary language subtag to text, `en` being the
/// fallback; `warn`, when present, is the short caution shown next to the Build button
/// while the option is selected.
#[derive(Deserialize)]
struct BuildOption {
    id: String,
    defs: Vec<String>,
    label: BTreeMap<String, String>,
    #[serde(default)]
    desc: BTreeMap<String, String>,
    #[serde(default)]
    warn: BTreeMap<String, String>,
}

// ids: lowercase letters, digits, dash/underscore (go into JSON, URLs and event logs
// unchanged); defs: whole `BR2_*` assignment lines in the shape the workflow
// re-validates, so nothing else can ever be written into the fragment. Both are
// checked by the `build_options_catalog_is_well_formed` test.
static BUILD_OPTIONS: LazyLock<Vec<BuildOption>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../build-options.json")).expect("build-options.json is valid")
});

fn build_option(id: &str) -> Option<&'static BuildOption> {
    BUILD_OPTIONS.iter().find(|o| o.id == id)
}

/// Pick a localized field: exact lang → English → fallback.
fn build_option_text(fields: &BTreeMap<String, String>, lang: &str, fallback: &str) -> String {
    fields
        .get(lang)
        .or_else(|| fields.get("en"))
        .cloned()
        .unwrap_or_else(|| fallback.to_string())
}

/// Validate and canonicalise a requested option-id list: unknown ids → error,
/// duplicates dropped, result sorted and comma-joined (the canonical DB/dispatch
/// form; empty string = no options). Empty id strings are ignored rather than an
/// error, so a trailing comma in a hand-written share link doesn't fail the build.
fn normalize_options(req: &[String]) -> Result<String, String> {
    let mut ids: Vec<&str> = Vec::with_capacity(req.len());
    for s in req {
        if s.is_empty() {
            continue;
        }
        if build_option(s).is_none() {
            return Err(format!("unknown option: {s}"));
        }
        if !ids.contains(&s.as_str()) {
            ids.push(s);
        }
    }
    ids.sort_unstable();
    Ok(ids.join(","))
}

/// Canonical options string → the Buildroot config lines the workflow injects.
fn build_option_defs(options: &str) -> String {
    options.split(',').filter_map(build_option).flat_map(|o| o.defs.iter().map(String::as_str)).collect::<Vec<_>>().join(",")
}

#[derive(Clone)]
struct AppState {
    db: Arc<Mutex<Connection>>,
    http: reqwest::Client,
    cfg: Arc<Config>,
    // Pinned commit + defconfig list per branch (keyed by validated ref: master/ciao/stable),
    // each with its own TTL. Seeded lazily from the fallback below on first access/miss.
    thingino: Arc<Mutex<std::collections::HashMap<String, Thingino>>>,
    fallback_list: Arc<Vec<String>>,
    fallback_set: Arc<HashSet<String>>,
    // Admin sessions: token -> (identity, absolute expiry, last_active). RAM only, never
    // the SQLite file, so a copy of the DB can't replay sessions; that's why the Worker's
    // hashed-token scheme has no analogue here (its sessions must live in D1).
    sessions: Arc<Mutex<std::collections::HashMap<String, (String, i64, i64)>>>,
    // Per-IP request throttle (audit F12): ip -> (window_start, count), in-memory.
    request_limiter: Arc<Mutex<std::collections::HashMap<String, (i64, u32)>>>,
    installation_token: Arc<Mutex<(Option<String>, i64)>>,
    latest_release: Arc<Mutex<(Option<String>, i64)>>,
    // MaxMind GeoLite2 reader (GEOIP_DB env), for the origin-country column. The Worker
    // twin gets this for free from Cloudflare's edge (request.cf.country); this broker
    // fronts no CDN, so a local database is the only way to answer the same question.
    geoip: Option<Arc<maxminddb::Reader<Vec<u8>>>>,
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.into())
}
fn env_i64(key: &str, default: i64) -> i64 {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}
fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Apply the standard GitHub REST headers to a request builder.
fn gh(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    req.header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
}

/// Builder version: Cargo package version + git short-sha (baked via BUILD_SHA at build time).
fn version_string() -> String {
    match option_env!("BUILD_SHA") {
        // A release tag (e.g. v1.2.0) IS the version.
        Some(t) if t.starts_with('v') && t.as_bytes().get(1).is_some_and(|b| b.is_ascii_digit()) => t.to_string(),
        Some(sha) if !sha.is_empty() && sha != "dev" => format!("v{} ({sha})", env!("CARGO_PKG_VERSION")),
        _ => format!("v{}", env!("CARGO_PKG_VERSION")),
    }
}

fn valid_build_id(s: &str) -> bool {
    let n = s.len();
    (8..=40).contains(&n) && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}
fn valid_uid(s: &str) -> bool {
    let n = s.len();
    (8..=64).contains(&n) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Bucket the client IP for rate limiting: full address for IPv4, /64 prefix for
/// IPv6 (a user usually owns a whole /64, so limiting /128 is pointless).
fn ip_bucket(ip: IpAddr) -> String {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        other => other,
    };
    match ip {
        IpAddr::V4(a) => format!("v4:{a}"),
        IpAddr::V6(a) => {
            let o = a.octets();
            format!(
                "v6:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}::/64",
                o[0], o[1], o[2], o[3], o[4], o[5], o[6], o[7]
            )
        }
    }
}

fn client_ip(headers: &HeaderMap, peer: SocketAddr, ip_header: &Option<String>) -> IpAddr {
    if let Some(h) = ip_header {
        if let Some(v) = headers.get(h.as_str()).and_then(|v| v.to_str().ok()) {
            if let Some(first) = v.split(',').next() {
                if let Ok(ip) = first.trim().parse::<IpAddr>() {
                    return ip;
                }
            }
        }
    }
    peer.ip()
}

fn parse_cookie_uid(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';')
        .filter_map(|p| p.trim().strip_prefix("uid="))
        .find(|v| valid_uid(v))
        .map(|s| s.to_string())
}

/// Resolve the user id: prefer the explicit header (survives a cookie clear via
/// the localStorage mirror), then the cookie, else mint a fresh one.
fn resolve_uid(headers: &HeaderMap) -> String {
    if let Some(h) = headers.get("x-builder-uid").and_then(|v| v.to_str().ok()) {
        if valid_uid(h) {
            return h.to_string();
        }
    }
    parse_cookie_uid(headers).unwrap_or_else(|| Uuid::new_v4().to_string())
}

fn asset_url(cfg: &Config, build_id: &str) -> String {
    format!(
        "https://github.com/{}/releases/download/{}/{}.bin",
        cfg.github_repo, cfg.rolling_tag, build_id
    )
}

// ---- response helpers -----------------------------------------------------

fn json_err(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({ "error": msg }))).into_response()
}
fn set_uid_cookie(resp: &mut Response, uid: &str) {
    // HttpOnly: JS never reads it (the uid is mirrored from the JSON body to
    // localStorage). Secure: production is HTTPS; on plain-HTTP dev the localStorage
    // mirror still carries the uid via X-Builder-Uid.
    let cookie = format!("uid={uid}; Path=/; Max-Age=31536000; SameSite=Lax; Secure; HttpOnly");
    if let Ok(hv) = header::HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
}
fn json_uid(code: StatusCode, uid: &str, body: serde_json::Value) -> Response {
    let mut resp = (code, Json(body)).into_response();
    set_uid_cookie(&mut resp, uid);
    resp
}

// ---- settings + audit -----------------------------------------------------

fn get_setting(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0))
        .optional()
        .ok()
        .flatten()
}
fn set_setting(conn: &Connection, key: &str, value: &str) {
    let _ = conn.execute(
        "INSERT INTO settings(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        rusqlite::params![key, value],
    );
}
fn builds_enabled(conn: &Connection) -> bool {
    get_setting(conn, "builds_enabled").map(|v| v != "0").unwrap_or(true)
}

/// An admin-posted banner for the builder page, kept in ONE settings row ({text, level,
/// until}) so a stats poll costs a single read. until=0 stays up until cleared; an expired
/// notice is filtered on read rather than swept, so nothing has to run to hide it.
/// The levels are GitHub's five markdown alert types, so the page can borrow a vocabulary
/// (and colours) readers already know from every README they've ever opened.
const NOTICE_LEVELS: [&str; 5] = ["note", "tip", "important", "warning", "caution"];
/// Levels arrive from the admin page and from the settings row, and "info"/"danger" are
/// what note/caution used to be called: mapping them here means a notice posted before
/// the rename still renders, and an admin page from before it can still post.
fn norm_level(l: &str) -> &'static str {
    let name = match l {
        "info" => "note",
        "danger" => "caution",
        other => other,
    };
    NOTICE_LEVELS.into_iter().find(|&l| l == name).unwrap_or("note")
}
/// The text is admin-typed and lands on a public page, so it is normalised on the way in:
/// controls and bidi overrides (which could visually spoof the rest of the banner) become
/// spaces, runs of whitespace collapse, and the whole thing is length-capped. The page
/// still inserts it as text, never as markup: defence in depth, not the defence.
fn clean_notice(s: &str) -> String {
    let spaced: String = s
        .chars()
        .map(|c| {
            let bad = c.is_control()
                || ('\u{200b}'..='\u{200f}').contains(&c)
                || ('\u{202a}'..='\u{202e}').contains(&c)
                || ('\u{7f}'..='\u{9f}').contains(&c);
            if bad { ' ' } else { c }
        })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(500).collect()
}
/// The live notice, or None when unset/expired/unparseable.
fn get_notice(conn: &Connection) -> Option<serde_json::Value> {
    let raw = get_setting(conn, "notice")?;
    if raw.is_empty() {
        return None;
    }
    let n: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let text = n.get("text").and_then(|v| v.as_str()).unwrap_or("");
    if text.is_empty() {
        return None;
    }
    let until = n.get("until").and_then(|v| v.as_i64()).unwrap_or(0);
    if until > 0 && until <= now() {
        return None;
    }
    let level = norm_level(n.get("level").and_then(|v| v.as_str()).unwrap_or(""));
    Some(json!({ "text": text, "level": level, "until": until }))
}

#[allow(clippy::too_many_arguments)]
/// In-memory per-IP request throttle (audit F12, parity with the Worker's Durable
/// Object limiter): a fixed window of 20 requests / 60s per IP, checked before any DB
/// work so a `/api/build` flood can't hammer the broker. The broker is a singleton
/// process, so one in-memory counter is authoritative. Returns true if allowed.
fn request_rate_ok(st: &AppState, ip: &str) -> bool {
    const LIMIT: u32 = 20;
    const WINDOW: i64 = 60;
    let now_ts = now();
    let mut m = st.request_limiter.lock();
    if m.len() > 4096 {
        m.retain(|_, v| now_ts - v.0 < WINDOW);
    }
    let e = m.entry(ip.to_string()).or_insert((now_ts, 0));
    if now_ts - e.0 >= WINDOW {
        *e = (now_ts, 0);
    }
    e.1 += 1;
    e.1 <= LIMIT
}

fn log_event(
    conn: &Connection,
    kind: &str,
    build_id: Option<&str>,
    uid: Option<&str>,
    ip: Option<&str>,
    detail: &str,
    ip_full: Option<&str>,
) {
    let _ = conn.execute(
        "INSERT INTO events(ts, kind, build_id, uid, ip_bucket, ip_full, detail) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        rusqlite::params![now(), kind, build_id, uid, ip, ip_full, detail],
    );
    tracing::info!("event {kind}: {detail}");
}

/// ISO country code from an open GeoIP2/GeoLite2 database. (maxminddb 0.27 API:
/// lookup() returns a lazy LookupResult; decode() yields Option<T>, and the geoip2
/// structs' nested fields are non-optional defaults.)
fn mmdb_country(reader: &maxminddb::Reader<Vec<u8>>, ip: std::net::IpAddr) -> Option<String> {
    let c: maxminddb::geoip2::Country = reader.lookup(ip).ok()?.decode().ok()??;
    c.country.iso_code.map(str::to_string)
}
/// ISO country code for a client address, when a GeoLite2 database is configured.
fn ip_country(st: &AppState, ip: std::net::IpAddr) -> Option<String> {
    mmdb_country(st.geoip.as_ref()?, ip)
}
/// log_event plus the origin country, for the few request-context call sites; everything
/// else keeps the plain 7-arg log_event and writes NULL country.
#[allow(clippy::too_many_arguments)]
fn log_event_geo(
    conn: &Connection,
    kind: &str,
    build_id: Option<&str>,
    uid: Option<&str>,
    ip: Option<&str>,
    detail: &str,
    ip_full: Option<&str>,
    country: Option<&str>,
) {
    let _ = conn.execute(
        "INSERT INTO events(ts, kind, build_id, uid, ip_bucket, ip_full, detail, country) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        rusqlite::params![now(), kind, build_id, uid, ip, ip_full, detail, country],
    );
    tracing::info!("event {kind}: {detail}");
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        d |= x ^ y;
    }
    d == 0
}
fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|s| s.strip_prefix("Bearer "))
}

/// Admin requests authenticate with a session token minted by /api/admin/login.
/// Returns the session's admin identity ("master" for the break-glass token, else
/// a username), or None when the token is missing/expired/unknown. Fails closed on
/// an empty stored identity so it can never be mistaken for "master" or any user.
fn session_admin(headers: &HeaderMap, st: &AppState) -> Option<String> {
    let tok = bearer(headers)?;
    let now_ts = now();
    let id = {
        let mut s = st.sessions.lock();
        let idle_cutoff = now_ts - SESSION_IDLE_SECS;
        s.retain(|_, (_, exp, last_active)| *exp > now_ts && *last_active > idle_cutoff);
        // A surviving session is unexpired and non-idle; any authenticated request
        // slides its inactivity window.
        match s.get_mut(tok) {
            Some((id, _, last_active)) if !id.is_empty() => {
                *last_active = now_ts;
                Some(id.clone())
            }
            _ => None,
        }
    }?;
    // Revocation is authoritative: a named admin's session is valid only while their
    // account still exists and isn't disabled (master is env-based, always valid).
    if id != "master" {
        let conn = st.db.lock();
        let ok = conn
            .query_row("SELECT disabled FROM admins WHERE username=?1", [&id], |r| r.get::<_, i64>(0))
            .optional().ok().flatten().map(|d| d == 0).unwrap_or(false);
        if !ok {
            return None;
        }
    }
    Some(id)
}
fn session_ok(headers: &HeaderMap, st: &AppState) -> bool {
    session_admin(headers, st).is_some()
}
/// Gate a master-only endpoint: returns `Some(error response)` for any non-master
/// identity (including unauthenticated), matching the Worker's `!== "master"` check;
/// `None` means the caller is the master and may proceed.
fn require_master(headers: &HeaderMap, st: &AppState) -> Option<Response> {
    match session_admin(headers, st) {
        Some(id) if id == "master" => None,
        _ => Some(json_err(StatusCode::FORBIDDEN, "master token required")),
    }
}

/// Does this admin identity hold a given privilege? The master always does (root); a named
/// admin only if `priv_` is in their granted set (the `privileges` column, a JSON array of
/// strings). Unknown user / NULL / empty / bad JSON → false. Mirrors the Worker's adminCan.
/// Takes the already-locked connection (callers hold the DB lock) to avoid re-locking.
fn admin_can(conn: &Connection, who: &str, priv_: &str) -> bool {
    if who == "master" {
        return true;
    }
    if who.is_empty() {
        return false;
    }
    let stored: Option<String> = conn
        .query_row("SELECT privileges FROM admins WHERE username=?1", [who], |r| r.get::<_, Option<String>>(0))
        .ok()
        .flatten();
    stored
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .is_some_and(|v| v.iter().any(|p| p == priv_))
}

// ---- TOTP (RFC 6238, Google Authenticator compatible) --------------------

fn base32_decode(s: &str) -> Option<Vec<u8>> {
    const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut buf = 0u64;
    let mut bits = 0u32;
    let mut out = Vec::new();
    for c in s.trim().to_ascii_uppercase().bytes() {
        if c == b'=' || c == b' ' {
            continue;
        }
        let v = ALPHA.iter().position(|&x| x == c)? as u64;
        buf = (buf << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

fn hotp(secret: &[u8], counter: u64) -> u32 {
    use hmac::{Hmac, Mac};
    use sha1::Sha1;
    let mut mac = Hmac::<Sha1>::new_from_slice(secret).expect("hmac accepts any key length");
    mac.update(&counter.to_be_bytes());
    let h = mac.finalize().into_bytes();
    let off = (h[19] & 0x0f) as usize;
    let bin = ((h[off] as u32 & 0x7f) << 24)
        | ((h[off + 1] as u32) << 16)
        | ((h[off + 2] as u32) << 8)
        | (h[off + 3] as u32);
    bin % 1_000_000
}

/// Validate a 6-digit code against the base32 secret, accepting the current 30s step ±1,
/// and return the matching step (step-1, step, or step+1) — or None if it doesn't match.
/// The step lets callers enforce single-use (anti-replay): accept only a strictly newer
/// step than the last one recorded for that identity, so a code can't be reused inside its
/// ±90s acceptance window.
fn totp_step(secret_b32: &str, code: &str) -> Option<u64> {
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secret = base32_decode(secret_b32)?;
    let want = code.parse::<u32>().ok()?;
    let step = (now() as u64) / 30;
    [step.wrapping_sub(1), step, step + 1].into_iter().find(|&c| hotp(&secret, c) == want)
}

// ---- account crypto (passwords, TOTP secrets, invite tokens) --------------

/// RFC4648 base32 encode, no padding (matches the Worker's base32Encode), used to
/// render a freshly-generated TOTP secret for the authenticator app.
fn base32_encode(bytes: &[u8]) -> String {
    const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut bits = 0u32;
    let mut val = 0u32;
    let mut out = String::new();
    for &b in bytes {
        val = (val << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHA[((val >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHA[((val << (5 - bits)) & 31) as usize] as char);
    }
    out
}

fn rand_bytes(n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    getrandom::getrandom(&mut v).expect("getrandom");
    v
}
/// Invite token: 24 random bytes, hex-encoded (matches the Worker's randToken).
fn rand_token() -> String {
    rand_bytes(24).iter().map(|b| format!("{b:02x}")).collect()
}
/// A fresh base32 TOTP secret from 20 random bytes (matches the Worker's newTotpSecret).
fn new_totp_secret() -> String {
    base32_encode(&rand_bytes(20))
}

// ---- TOTP secret sealing (AES-256-GCM, key = TOTP_ENC_KEY env) --------------------
// 2FA seeds used to sit in the SQLite file as plaintext base32, so anyone reading the DB
// could mint valid codes and bypass the second factor. Sealed rows are
// "enc1.<ivB64>.<ctB64>", byte-identical to the Worker's format (same key => the two
// deployments can read each other's rows). base32 has no dot, so legacy plaintext stays
// unambiguous and keeps working; each row re-seals on its owner's next successful login.
// Key absent: plaintext keeps verifying and new secrets are written plaintext (deploy
// order can't brick login); sealed rows fail closed, decrypting them needs the key.
fn seal_totp(cfg: &Config, secret_b32: &str) -> String {
    use aes_gcm::aead::Aead;
    use aes_gcm::{Aes256Gcm, Key, KeyInit, Nonce};
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let Some(key) = cfg.totp_enc_key.as_deref() else { return secret_b32.to_string() };
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let iv = rand_bytes(12);
    // Encrypt can only fail on absurd plaintext lengths; a 32-char base32 seed cannot.
    let ct = cipher.encrypt(Nonce::from_slice(&iv), secret_b32.as_bytes()).expect("aes-gcm encrypt");
    format!("enc1.{}.{}", STANDARD.encode(&iv), STANDARD.encode(&ct))
}
/// The stored secret back as plaintext base32, or None when it can't be recovered
/// (sealed row + missing key, or tampered ciphertext => GCM auth failure).
fn open_totp(cfg: &Config, stored: &str) -> Option<String> {
    use aes_gcm::aead::Aead;
    use aes_gcm::{Aes256Gcm, Key, KeyInit, Nonce};
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    if !stored.starts_with("enc1.") {
        return if stored.is_empty() { None } else { Some(stored.to_string()) };
    }
    let key = cfg.totp_enc_key.as_deref()?;
    let mut parts = stored.splitn(3, '.');
    let (_, iv_b64, ct_b64) = (parts.next()?, parts.next()?, parts.next()?);
    let iv = STANDARD.decode(iv_b64).ok()?;
    let ct = STANDARD.decode(ct_b64).ok()?;
    if iv.len() != 12 {
        return None;
    }
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let pt = cipher.decrypt(Nonce::from_slice(&iv), ct.as_slice()).ok()?;
    String::from_utf8(pt).ok()
}

// OWASP-recommended work factor for PBKDF2-HMAC-SHA256. This is the VPS broker, which has
// no per-request CPU limit, so it can afford it. The Cloudflare Worker deliberately stays
// at 100k: one verify there already costs ~24ms, right at the free plan's tolerated CPU
// envelope, and 600k would blow the budget (login 1102s). Each hash stores its own
// iteration count, so the two backends stay format-compatible despite the different value.
const PBKDF2_ITERS: u32 = 600_000;
/// A syntactically valid but unmatchable PBKDF2 hash ("iters.saltB64.hashB64") with the
/// same iteration count as freshly written real hashes. `verify_password` against it runs
/// the full PBKDF2 work and always fails, used on the absent/disabled/unenrolled login
/// paths so response timing doesn't reveal whether a username exists. Its iteration prefix
/// MUST track PBKDF2_ITERS, or a wrong-password on a real (current-count) account would take
/// measurably longer than on a missing one, handing back the username-enumeration oracle.
const DUMMY_PW_HASH: &str = "600000.AAAAAAAAAAAAAAAAAAAAAA==.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
/// The PBKDF2 iteration count baked into a stored "iters.saltB64.hashB64" hash (0 if it
/// won't parse), so a hash written before a work-factor raise can be spotted and upgraded.
fn hash_iters(stored: &str) -> u32 {
    stored.split('.').next().and_then(|s| s.parse().ok()).unwrap_or(0)
}
fn pbkdf2_sha256(password: &[u8], salt: &[u8], iters: u32) -> [u8; 32] {
    use pbkdf2::pbkdf2_hmac;
    use sha2::Sha256;
    let mut out = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password, salt, iters, &mut out);
    out
}
/// Stored as "iters.saltB64.hashB64" (PBKDF2-HMAC-SHA256, standard base64 with
/// padding) so the work factor can change without breaking old hashes — byte-for-byte
/// the same format the Worker writes (btoa = standard base64).
fn hash_password(password: &str) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let salt = rand_bytes(16);
    let hash = pbkdf2_sha256(password.as_bytes(), &salt, PBKDF2_ITERS);
    format!("{}.{}.{}", PBKDF2_ITERS, STANDARD.encode(&salt), STANDARD.encode(hash))
}
fn verify_password(password: &str, stored: &str) -> bool {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let parts: Vec<&str> = stored.split('.').collect();
    if parts.len() != 3 || parts[0].is_empty() || parts[1].is_empty() || parts[2].is_empty() {
        return false;
    }
    let Ok(iters) = parts[0].parse::<u32>() else { return false; };
    let Ok(salt) = STANDARD.decode(parts[1]) else { return false; };
    let recomputed = STANDARD.encode(pbkdf2_sha256(password.as_bytes(), &salt, iters));
    // Compare the recomputed base64 string to the stored one, like the Worker's ctEq.
    constant_time_eq(recomputed.as_bytes(), parts[2].as_bytes())
}

/// `^[a-z0-9_.-]{3,32}$` — the admin username charset (validated after lowercasing).
fn valid_username(s: &str) -> bool {
    let n = s.len();
    (3..=32).contains(&n)
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.' || c == '-')
}

/// `^[a-z0-9_.-]{1,32}$` — looser charset gating which (lowercased) login username is safe
/// to record in the audit log, so arbitrary attacker text can't enter events.detail.
fn safe_log_username(s: &str) -> bool {
    let n = s.len();
    (1..=32).contains(&n)
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.' || c == '-')
}

/// encodeURIComponent-equivalent (escapes everything outside the JS unreserved set),
/// so the otpauth URL is byte-identical to the Worker's.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}
/// otpauth:// URL for the invitee's authenticator (matches the Worker's inviteOtpauth).
fn invite_otpauth(username: &str, secret: &str) -> String {
    let issuer = "thingino image builder";
    format!(
        "otpauth://totp/{}:{}?secret={}&issuer={}&algorithm=SHA1&digits=6&period=30",
        encode_uri_component(issuer),
        encode_uri_component(username),
        secret,
        encode_uri_component(issuer),
    )
}

// ---- runtime limits (env defaults + D1/SQLite override) -------------------

/// Effective rate-limit knobs: the env/Config defaults, with the admin-set `limits`
/// JSON setting layered on top (matches the Worker's `limits(env)`).
#[derive(Clone, Copy)]
struct Limits {
    user_hourly: i64,
    ip_hourly: i64,
    global_hourly: i64,
    max_concurrent: i64,
    max_queue: i64,
    retention: i64,
    failed_retention: i64,
    build_timeout: i64,
}

fn effective_limits(conn: &Connection, cfg: &Config) -> Limits {
    let mut l = Limits {
        user_hourly: cfg.per_user_hourly,
        ip_hourly: cfg.per_ip_hourly,
        global_hourly: cfg.global_hourly,
        max_concurrent: cfg.max_concurrent,
        max_queue: cfg.max_queue,
        retention: cfg.retention_secs,
        failed_retention: cfg.failed_retention_secs,
        build_timeout: cfg.build_timeout_secs,
    };
    if let Some(ov) = get_setting(conn, "limits") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&ov) {
            let g = |key: &str| v.get(key).and_then(serde_json::Value::as_i64);
            if let Some(n) = g("userHourly") { l.user_hourly = n; }
            if let Some(n) = g("ipHourly") { l.ip_hourly = n; }
            if let Some(n) = g("globalHourly") { l.global_hourly = n; }
            if let Some(n) = g("maxConcurrent") { l.max_concurrent = n; }
            if let Some(n) = g("maxQueue") { l.max_queue = n; }
            if let Some(n) = g("retention") { l.retention = n; }
            if let Some(n) = g("failedRetention") { l.failed_retention = n; }
            if let Some(n) = g("buildTimeout") { l.build_timeout = n; }
        }
    }
    l
}

/// JS `parseInt(x, 10)`-equivalent over a JSON value (number truncated toward zero,
/// or a leading-integer parse of a string), used to validate the `limits` POST body.
fn js_parse_int(v: &serde_json::Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(f) = v.as_f64() {
        return if f.is_finite() { Some(f.trunc() as i64) } else { None };
    }
    if let Some(s) = v.as_str() {
        let t = s.trim_start();
        let bytes = t.as_bytes();
        let mut i = 0;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let digits_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == digits_start {
            return None;
        }
        return t[..i].parse::<i64>().ok();
    }
    None
}

// ---- main -----------------------------------------------------------------

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    // Singleton guard — refuse to start if another broker already holds the lock.
    let lock_path = env_or("LOCK_PATH", "broker.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| anyhow::anyhow!("opening lock {lock_path}: {e}"))?;
    if unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&lock_file), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        anyhow::bail!("another broker already holds {lock_path} — refusing to start a second instance");
    }
    std::mem::forget(lock_file); // hold the advisory lock for the whole process lifetime
    let _ = std::fs::write(env_or("PID_PATH", "broker.pid"), std::process::id().to_string());
    tracing::info!("singleton lock {lock_path} acquired, pid {}", std::process::id());

    // GitHub auth: a static token, OR a GitHub App (App ID + installation + private key).
    let github_token = std::env::var("GITHUB_TOKEN").ok().filter(|s| !s.is_empty());
    let github_app_id = std::env::var("GITHUB_APP_ID").ok().filter(|s| !s.is_empty());
    let github_app_installation_id = std::env::var("GITHUB_APP_INSTALLATION_ID").ok().filter(|s| !s.is_empty());
    let github_app_key = match std::env::var("GITHUB_APP_KEY_PATH").ok().filter(|s| !s.is_empty()) {
        Some(p) => Some(std::fs::read(&p).map_err(|e| anyhow::anyhow!("reading GITHUB_APP_KEY_PATH {p}: {e}"))?),
        None => None,
    };
    let app_mode = github_app_id.is_some() && github_app_installation_id.is_some() && github_app_key.is_some();
    if !app_mode && github_token.is_none() {
        anyhow::bail!("set GITHUB_TOKEN, or GITHUB_APP_ID + GITHUB_APP_INSTALLATION_ID + GITHUB_APP_KEY_PATH");
    }
    tracing::info!("github auth: {}", if app_mode { "GitHub App" } else { "static token" });

    let cfg = Config {
        github_token,
        github_app_id,
        github_app_installation_id,
        github_app_key,
        app_mode,
        github_repo: std::env::var("GITHUB_REPO").map_err(|_| anyhow::anyhow!("GITHUB_REPO required (owner/repo)"))?,
        thingino_repo: env_or("THINGINO_REPO", "themactep/thingino-firmware"),
        rolling_tag: env_or("ROLLING_TAG", "web-builds"),
        per_user_hourly: env_i64("PER_USER_HOURLY_LIMIT", 2),
        per_ip_hourly: env_i64("PER_IP_HOURLY_LIMIT", 3),
        global_hourly: env_i64("GLOBAL_HOURLY_LIMIT", 20),
        max_concurrent: env_i64("MAX_CONCURRENT_BUILDS", 6),
        max_queue: env_i64("MAX_QUEUE", 50),
        retention_secs: env_i64("RETENTION_SECS", 1800),
        failed_retention_secs: env_i64("FAILED_RETENTION_SECS", 28800),
        build_timeout_secs: env_i64("BUILD_TIMEOUT_SECS", 5400),
        ip_header: std::env::var("IP_HEADER").ok().filter(|s| !s.is_empty()),
        admin_token: std::env::var("ADMIN_TOKEN").ok().filter(|s| !s.is_empty()),
        admin_totp_secret: std::env::var("ADMIN_TOTP_SECRET").ok().filter(|s| !s.is_empty()),
        // Fail loud on a malformed key: silently continuing would mean silently unencrypted.
        totp_enc_key: match std::env::var("TOTP_ENC_KEY").ok().filter(|s| !s.is_empty()) {
            Some(b64) => {
                use base64::{engine::general_purpose::STANDARD, Engine as _};
                let raw = STANDARD.decode(b64.trim()).map_err(|e| anyhow::anyhow!("TOTP_ENC_KEY is not valid base64: {e}"))?;
                anyhow::ensure!(raw.len() == 32, "TOTP_ENC_KEY must decode to 32 bytes (got {})", raw.len());
                Some(raw)
            }
            None => None,
        },
        update_marker: std::env::var("UPDATE_MARKER_PATH").ok().filter(|s| !s.is_empty()),
    };
    let bind_addr = env_or("BIND_ADDR", "[::]:8080");
    let static_dir = env_or("STATIC_DIR", "web");
    let db_path = env_or("DB_PATH", "broker.db");
    let defconfigs_path = env_or("DEFCONFIGS_PATH", "defconfigs.json");

    let raw = std::fs::read_to_string(&defconfigs_path)
        .map_err(|e| anyhow::anyhow!("reading {defconfigs_path}: {e}"))?;
    let mut fallback_list: Vec<String> = serde_json::from_str(&raw)?;
    fallback_list.sort();
    let fallback_set: HashSet<String> = fallback_list.iter().cloned().collect();
    tracing::info!("loaded {} fallback defconfigs", fallback_list.len());
    let fallback_list = Arc::new(fallback_list);
    let fallback_set = Arc::new(fallback_set);

    let conn = Connection::open(&db_path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS builds(
            id TEXT PRIMARY KEY,
            uid TEXT NOT NULL,
            ip_bucket TEXT NOT NULL,
            ip_full TEXT,
            defconfig TEXT NOT NULL,
            ref TEXT,  -- thingino branch the build was requested from (master/ciao/stable; NULL = predates the column)
            state TEXT NOT NULL,
            run_id INTEGER,
            attempts INTEGER NOT NULL DEFAULT 0,
            cancel_requested INTEGER NOT NULL DEFAULT 0,
            created_ts INTEGER NOT NULL,
            dispatched_ts INTEGER,
            finished_ts INTEGER,
            commit_sha TEXT,
            outcome TEXT,
            options TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_state ON builds(state);
        CREATE INDEX IF NOT EXISTS idx_uid_created ON builds(uid, created_ts);
        CREATE INDEX IF NOT EXISTS idx_ip_created ON builds(ip_bucket, created_ts);
        CREATE INDEX IF NOT EXISTS idx_builds_created ON builds(created_ts);
        CREATE TABLE IF NOT EXISTS events(
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts INTEGER NOT NULL,
            kind TEXT NOT NULL,
            build_id TEXT,
            uid TEXT,
            ip_bucket TEXT,
            ip_full TEXT,
            detail TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_events_ts ON events(ts);
        CREATE INDEX IF NOT EXISTS idx_events_kind_ip_ts ON events(kind, ip_bucket, ts);
        CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS admins(
            username TEXT PRIMARY KEY,
            pw_hash TEXT,
            totp_secret TEXT NOT NULL,
            invite_token TEXT,
            invite_expires INTEGER,
            disabled INTEGER NOT NULL DEFAULT 0,
            created_ts INTEGER NOT NULL,
            created_by TEXT,
            last_login INTEGER,
            privileges TEXT,
            last_totp_step INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_admins_invite ON admins(invite_token);",
    )?;
    // Idempotent migrations for older DBs (swallow the "duplicate column" error on re-run).
    let _ = conn.execute("ALTER TABLE builds ADD COLUMN commit_sha TEXT", []);
    let _ = conn.execute("ALTER TABLE builds ADD COLUMN outcome TEXT", []);
    let _ = conn.execute("ALTER TABLE builds ADD COLUMN ref TEXT", []);
    let _ = conn.execute("ALTER TABLE builds ADD COLUMN ip_full TEXT", []);
    let _ = conn.execute("ALTER TABLE events ADD COLUMN ip_full TEXT", []);
    let _ = conn.execute("ALTER TABLE admins ADD COLUMN privileges TEXT", []);
    let _ = conn.execute("ALTER TABLE admins ADD COLUMN last_totp_step INTEGER", []);
    let _ = conn.execute("ALTER TABLE builds ADD COLUMN country TEXT", []);
    let _ = conn.execute("ALTER TABLE events ADD COLUMN country TEXT", []);
    let _ = conn.execute("ALTER TABLE builds ADD COLUMN options TEXT NOT NULL DEFAULT ''", []);

    let http = reqwest::Client::builder()
        .user_agent("thingino-image-builder-broker")
        .build()?;

    let state = AppState {
        db: Arc::new(Mutex::new(conn)),
        http,
        cfg: Arc::new(cfg),
        // Per-branch commit + defconfig list, filled in lazily (and warmed by the scheduler).
        thingino: Arc::new(Mutex::new(std::collections::HashMap::new())),
        fallback_list,
        fallback_set,
        sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        request_limiter: Arc::new(Mutex::new(std::collections::HashMap::new())),
        installation_token: Arc::new(Mutex::new((None, 0))),
        latest_release: Arc::new(Mutex::new((None, 0))),
        // Fail loud on a set-but-unreadable database, like TOTP_ENC_KEY: silently starting
        // without geo when the operator configured it would just look like a bug later.
        geoip: match std::env::var("GEOIP_DB").ok().filter(|s| !s.is_empty()) {
            Some(path) => Some(Arc::new(
                maxminddb::Reader::open_readfile(&path)
                    .map_err(|e| anyhow::anyhow!("GEOIP_DB {path}: {e}"))?,
            )),
            None => None,
        },
    };

    {
        let st = state.clone();
        tokio::spawn(async move { scheduler_loop(st).await });
    }

    let app = Router::new()
        .route("/api/health", get(|| async { "ok" }))
        .route("/api/defconfigs", get(get_defconfigs))
        .route("/api/build-options", get(get_build_options))
        .route("/api/stats", get(get_stats))
        .route("/api/build", post(post_build))
        .route("/api/status/{build_id}", get(get_status))
        .route("/api/cancel/{build_id}", post(post_cancel))
        .route("/api/admin/cancel/{build_id}", post(admin_cancel))
        .route("/api/admin/expire/{build_id}", post(admin_expire))
        .route("/api/admin/login", post(admin_login))
        .route("/api/admin/stats", get(admin_stats))
        .route("/api/admin/toggle", post(admin_toggle))
        .route("/api/admin/notice", post(admin_notice))
        .route("/api/admin/clear-logs", post(admin_clear_logs))
        .route("/api/admin/clear-builds", post(admin_clear_builds))
        .route("/api/admin/reset-limits", post(admin_reset_limits))
        .route("/api/admin/limits", post(admin_limits))
        .route("/api/admin/branches", get(admin_branches).post(admin_set_branches))
        .route("/api/admin/update", post(admin_update))
        .route("/api/admin/users", post(admin_invite).get(admin_list_users))
        .route("/api/admin/users/{username}", delete(admin_delete_user))
        .route("/api/admin/users/{username}/disable", post(admin_disable_user))
        .route("/api/admin/users/{username}/privileges", post(admin_set_privileges))
        .route("/api/admin/invite/{token}", get(admin_get_invite))
        .route("/api/admin/accept-invite", post(admin_accept_invite))
        .route("/api/admin/logout", post(admin_logout))
        .fallback_service(ServeDir::new(&static_dir).append_index_html_on_directories(true))
        .with_state(state);

    let addr: SocketAddr = bind_addr.parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("broker listening on http://{addr}");
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

/// Resolve on SIGINT or SIGTERM so `systemctl stop/restart` drains cleanly.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
    tracing::info!("shutdown signal received");
}

// ---- public handlers ------------------------------------------------------

/// `?ref=<branch>` query param (defconfigs + stats). Absent/empty/unknown is validated
/// down to "master" by `resolve_thingino`, so it's safe to forward verbatim.
/// `?my=<build_id>` (stats only): embed that build's status as `my_build`.
#[derive(Deserialize)]
struct RefQuery {
    #[serde(rename = "ref", default)]
    req_ref: String,
    #[serde(default)]
    my: String,
}

async fn get_defconfigs(State(st): State<AppState>, Query(q): Query<RefQuery>) -> Response {
    let t = resolve_thingino(&st, &q.req_ref).await;
    Json(t.list.as_ref().clone()).into_response()
}

/// The selectable extra build options (allowlist above), localized from Accept-Language
/// the same way the UI localizes: first tag whose primary subtag matches a `<lang>`
/// suffix, else the untagged English entry.
async fn get_build_options(headers: HeaderMap) -> Response {
    let lang = accept_lang(&headers);
    let list: Vec<serde_json::Value> = BUILD_OPTIONS
        .iter()
        .map(|o| {
            json!({
                "id": o.id,
                "label": build_option_text(&o.label, &lang, &o.id),
                "desc": build_option_text(&o.desc, &lang, ""),
                "warn": build_option_text(&o.warn, &lang, ""),
            })
        })
        .collect();
    Json(list).into_response()
}

/// Primary language of an Accept-Language header: first quality-ordered tag, with its
/// region stripped ("sk-SK,cs;q=0.8" → "sk"). Anything the option catalog has no
/// translation for falls through to its English entry.
fn accept_lang(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    // Parse the q-values properly enough: "q=0" tags (never send) are skipped. RFC 9110
    // allows whitespace around the ';' ("de ; q=0.8"), so split on ';' and trim each
    // parameter rather than matching the literal ";q=".
    let mut best: Option<(f32, &str)> = None;
    for part in raw.split(',') {
        let mut it = part.split(';');
        let tag = it.next().unwrap_or("").trim();
        if tag.is_empty() || tag == "*" {
            continue;
        }
        let q: f32 = it
            .find_map(|p| {
                let p = p.trim();
                p.strip_prefix("q=").or_else(|| p.strip_prefix("Q="))
            })
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(1.0);
        if q <= 0.0 {
            continue;
        }
        match best {
            Some((bq, _)) if bq >= q => {}
            _ => best = Some((q, tag)),
        }
    }
    best.map(|(_, t)| t.split('-').next().unwrap_or("").to_ascii_lowercase())
        .unwrap_or_default()
}

async fn get_stats(State(st): State<AppState>, Query(q): Query<RefQuery>, headers: HeaderMap) -> Response {
    let uid = resolve_uid(&headers);
    let now_ts = now();
    // Read once, use twice: resolving the caller's ref and reporting the list to the page.
    let rc = { let conn = st.db.lock(); ref_config(&conn) };
    let commit = resolve_thingino_ref(&st, &rc.norm(&q.req_ref)).await.commit;
    let conn = st.db.lock();
    let lim = effective_limits(&conn, &st.cfg);
    let running: i64 = conn.query_row("SELECT count(*) FROM builds WHERE state='running'", [], |r| r.get(0)).unwrap_or(0);
    let queued: i64 = conn.query_row("SELECT count(*) FROM builds WHERE state='queued'", [], |r| r.get(0)).unwrap_or(0);
    let avg: Option<f64> = conn
        .query_row(
            "SELECT avg(finished_ts - dispatched_ts) FROM builds WHERE (outcome='done' OR (outcome IS NULL AND state='done')) AND finished_ts IS NOT NULL AND dispatched_ts IS NOT NULL AND finished_ts > ?1",
            [now_ts - DAY_SECS],
            |r| r.get(0),
        )
        .optional().ok().flatten();
    let you = latest_user_build(&conn, &st.cfg, &uid, now_ts);
    let enabled = builds_enabled(&conn);
    // The expiry is admin bookkeeping, so the public payload carries only what it renders.
    let notice = get_notice(&conn).map(|n| json!({ "text": n["text"], "level": n["level"] }));
    // Embedded status of the caller's tracked build (?my=<id>), so the page needs one
    // request per poll instead of stats + status. JSON null = unknown/expired-and-purged.
    let my_build = if q.my.is_empty() {
        None
    } else {
        Some(status_payload(&conn, &st.cfg, &q.my).unwrap_or(serde_json::Value::Null))
    };
    drop(conn);
    let mut body = json!({
        "running": running,
        "queued": queued,
        "max_concurrent": lim.max_concurrent,
        "user_hourly": lim.user_hourly,
        "retention_secs": lim.retention,
        "avg_build_secs": avg.map(|v| v.round() as i64),
        "builds_enabled": enabled,
        "notice": notice,
        "commit": commit,
        // The branches the page may offer, and which one a visitor who has never chosen
        // gets. The page caches these, so its Settings dialog is populated before the first
        // poll of a return visit; it re-resolves its selection whenever this list changes.
        "branches": rc.enabled,
        "branch_default": rc.default_ref,
        "version": version_string(),
        "you": you,
        "uid": uid,
    });
    if let Some(mb) = my_build {
        body["my_build"] = mb;
    }
    json_uid(StatusCode::OK, &uid, body)
}

#[derive(Deserialize)]
struct BuildReq {
    defconfig: String,
    // Chosen thingino branch; absent/empty/unknown → "master" (validated in resolve_thingino).
    #[serde(rename = "ref", default)]
    req_ref: String,
    // Extra build options (ids from BUILD_OPTIONS); validated against the allowlist.
    #[serde(default)]
    options: Vec<String>,
}

async fn post_build(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<BuildReq>,
) -> Response {
    let defconfig = req.defconfig.trim().to_string();
    // Resolve the pinned commit + defconfig list for the chosen branch; the build is then
    // dispatched/deduped against that branch's commit (stored per-build below, unchanged).
    // One read of the branch config: it both coerces the requested branch and is what the
    // build row records, so the stored ref is exactly the one that was resolved.
    let git_ref = { let conn = st.db.lock(); ref_config(&conn) }.norm(&req.req_ref);
    let thingino = resolve_thingino_ref(&st, &git_ref).await;
    if !thingino.set.contains(&defconfig) {
        return json_err(StatusCode::BAD_REQUEST, "unknown defconfig");
    }
    // Options are allowlisted ids; canonical form (sorted, deduped, comma-joined) is
    // what gets stored and dispatched, so (defconfig, commit, options) dedup works
    // regardless of the order the client sent them in.
    let options = match normalize_options(&req.options) {
        Ok(o) => o,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, &e),
    };
    let uid = resolve_uid(&headers);
    let client = client_ip(&headers, peer, &st.cfg.ip_header);
    let ip_full = client.to_string();
    let ip = ip_bucket(client);
    let country = ip_country(&st, client);
    // F12: cheap per-IP request throttle in front of the DB work (parity with the
    // Worker's Durable Object limiter) — a flood can't hammer the broker.
    if !request_rate_ok(&st, &ip) {
        return json_uid(StatusCode::TOO_MANY_REQUESTS, &uid, json!({"error": "too many requests from your network — slow down"}));
    }
    let now_ts = now();
    let build_id = Uuid::new_v4().to_string();
    let commit = thingino.commit.clone();

    let position: i64 = {
        let conn = st.db.lock();
        if !builds_enabled(&conn) {
            return json_uid(StatusCode::SERVICE_UNAVAILABLE, &uid, json!({"error": "builds are temporarily disabled during maintenance, check back later"}));
        }
        let lim = effective_limits(&conn, &st.cfg);
        // Hourly window, but never count builds created before an admin "reset limits".
        let reset_ts = get_setting(&conn, "limits_reset_ts").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        let cutoff = (now_ts - WINDOW_SECS).max(reset_ts);
        // Dedup: same (defconfig, commit, options) already built (within retention) or in flight → reuse it.
        if let Some(c) = commit.as_deref() {
            if let Some((eid, estate, edl)) = find_existing(&conn, &defconfig, c, &options, now_ts - lim.retention, &st.cfg) {
                log_event_geo(&conn, "dedup", Some(&eid), Some(&uid), Some(&ip), &format!("reused {estate} for {defconfig}"), Some(&ip_full), country.as_deref());
                return json_uid(StatusCode::OK, &uid, json!({
                    "build_id": eid,
                    "defconfig": defconfig,
                    "options": options,
                    "state": estate,
                    "deduped": true,
                    "download_url": edl,
                    "status_url": format!("/api/status/{eid}"),
                    "commit": c,
                }));
            }
        }
        let queued_now: i64 = conn.query_row("SELECT count(*) FROM builds WHERE state='queued'", [], |r| r.get(0)).unwrap_or(0);
        if queued_now >= lim.max_queue {
            return json_uid(StatusCode::SERVICE_UNAVAILABLE, &uid, json!({"error": "the build queue is full, try again shortly"}));
        }
        // Global hourly cap across everyone (counts builds that actually got going).
        let global_n: i64 = conn
            .query_row(
                "SELECT count(*) FROM builds WHERE created_ts > ?1 AND NOT (state='cancelled' AND dispatched_ts IS NULL)",
                [cutoff],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if global_n >= lim.global_hourly {
            // No durable event per rejection (bounds the events table under a flood).
            return json_uid(StatusCode::TOO_MANY_REQUESTS, &uid, json!({"error": format!("the builder is at its hourly limit ({}/hr) — try again later", lim.global_hourly)}));
        }
        // Per-user cap. NB: uid is client-supplied, so this is a soft/UX limit — the
        // per-IP and global caps are the real enforcement. Builds count toward a limit
        // unless they were cancelled before ever dispatching.
        let user_n: i64 = conn
            .query_row(
                "SELECT count(*) FROM builds WHERE uid=?1 AND created_ts > ?2 AND NOT (state='cancelled' AND dispatched_ts IS NULL)",
                rusqlite::params![uid, cutoff],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if user_n >= lim.user_hourly {
            return json_uid(StatusCode::TOO_MANY_REQUESTS, &uid, json!({"error": format!("you've reached {} builds this hour — try again later", lim.user_hourly)}));
        }
        let ip_n: i64 = conn
            .query_row(
                "SELECT count(*) FROM builds WHERE ip_bucket=?1 AND created_ts > ?2 AND NOT (state='cancelled' AND dispatched_ts IS NULL)",
                rusqlite::params![ip, cutoff],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if ip_n >= lim.ip_hourly {
            return json_uid(StatusCode::TOO_MANY_REQUESTS, &uid, json!({"error": "too many builds from your network this hour — try again later"}));
        }
        if let Err(e) = conn.execute(
            "INSERT INTO builds(id, uid, ip_bucket, ip_full, defconfig, state, created_ts, commit_sha, ref, country, options) VALUES (?1,?2,?3,?4,?5,'queued',?6,?7,?8,?9,?10)",
            rusqlite::params![build_id, uid, ip, ip_full, defconfig, now_ts, commit, git_ref, country, options],
        ) {
            tracing::error!("insert failed: {e}");
            return json_err(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
        let queue_detail = if options.is_empty() { defconfig.clone() } else { format!("{defconfig} [{options}]") };
        log_event_geo(&conn, "queued", Some(&build_id), Some(&uid), Some(&ip), &queue_detail, Some(&ip_full), country.as_deref());
        conn.query_row("SELECT count(*) FROM builds WHERE state='queued'", [], |r| r.get(0)).unwrap_or(1)
    };

    json_uid(
        StatusCode::ACCEPTED,
        &uid,
        json!({
            "build_id": build_id,
            "defconfig": defconfig,
            "options": options,
            "state": "queued",
            "position": position,
            "status_url": format!("/api/status/{build_id}"),
            "download_url": asset_url(&st.cfg, &build_id),
            "commit": commit,
        }),
    )
}

/// One build's public status object, shared by /api/status/<id> and /api/stats?my=<id>
/// (the page piggybacks its own build's status onto the stats poll: one request instead
/// of two). Returns None for an invalid or unknown id. Mirrors the Worker's statusPayload.
fn status_payload(conn: &Connection, cfg: &Config, id: &str) -> Option<serde_json::Value> {
    if !valid_build_id(id) {
        return None;
    }
    let (defconfig, real_state, created_ts, dispatched_ts, finished_ts, cancel_req, options) = conn
        .query_row(
            "SELECT defconfig, state, created_ts, dispatched_ts, finished_ts, cancel_requested, COALESCE(options,'') FROM builds WHERE id=?1",
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, Option<i64>>(4)?, r.get::<_, i64>(5)?, r.get::<_, String>(6)?)),
        )
        .optional().ok().flatten()?;
    let now_ts = now();
    // A running build with a pending cancel surfaces as "cancelling" — persisted via
    // cancel_requested, so it survives reloads until the run actually stops.
    let state = if real_state == "running" && cancel_req != 0 { "cancelling".to_string() } else { real_state };
    let position: i64 = if state == "queued" {
        conn.query_row("SELECT count(*) FROM builds WHERE state='queued' AND created_ts <= ?1", [created_ts], |r| r.get(0)).unwrap_or(1)
    } else {
        0
    };
    let elapsed = match state.as_str() {
        "running" | "cancelling" => dispatched_ts.map(|d| now_ts - d).unwrap_or(0),
        "queued" => now_ts - created_ts,
        _ => match (finished_ts, dispatched_ts) {
            (Some(f), Some(d)) => f - d,
            _ => 0,
        },
    };
    let ready = state == "done";
    Some(json!({
        "build_id": id,
        "defconfig": defconfig,
        "options": options,
        "state": state,
        "ready": ready,
        "position": position,
        "elapsed_secs": elapsed,
        "download_url": if ready { Some(asset_url(cfg, id)) } else { None },
    }))
}

async fn get_status(State(st): State<AppState>, Path(build_id): Path<String>) -> Response {
    if !valid_build_id(&build_id) {
        return json_err(StatusCode::BAD_REQUEST, "bad build_id");
    }
    let payload = {
        let conn = st.db.lock();
        status_payload(&conn, &st.cfg, &build_id)
    };
    match payload {
        Some(p) => Json(p).into_response(),
        None => json_err(StatusCode::NOT_FOUND, "unknown build"),
    }
}

/// Shared cancel logic: queued → cancelled; running → set cancel_requested and try to
/// stop the GitHub run inline (the scheduler retries otherwise). Returns the new state.
/// Mirrors the Worker's doCancel.
async fn do_cancel(st: &AppState, id: &str, state: &str, run_id: Option<i64>, uid: Option<&str>) -> String {
    let now_ts = now();
    if state == "queued" {
        let conn = st.db.lock();
        conn.execute("UPDATE builds SET state='cancelled', outcome='cancelled', finished_ts=?2 WHERE id=?1", rusqlite::params![id, now_ts]).ok();
        log_event(&conn, "cancelled", Some(id), uid, None, "cancelled while queued", None);
        return "cancelled".to_string();
    }
    if state == "running" {
        {
            let conn = st.db.lock();
            conn.execute("UPDATE builds SET cancel_requested=1 WHERE id=?1", [id]).ok();
        }
        // Try to stop the run now; if the runs list doesn't show it yet, the scheduler retries.
        let mut note = "cancel queued (run not yet listed)";
        if let Ok(runs) = fetch_runs(st).await {
            if let Some(m) = runs.iter().find(|r| run_id.map(|rid| rid == r.run_id).unwrap_or(false) || r.name.contains(id)) {
                let _ = cancel_run(st, m.run_id).await;
                let conn = st.db.lock();
                conn.execute("UPDATE builds SET run_id=?2 WHERE id=?1", rusqlite::params![id, m.run_id]).ok();
                note = "cancel sent to run";
            }
        }
        let conn = st.db.lock();
        log_event(&conn, "cancel_requested", Some(id), uid, None, note, None);
        return "cancelling".to_string();
    }
    "already finished".to_string()
}

async fn post_cancel(State(st): State<AppState>, headers: HeaderMap, Path(build_id): Path<String>) -> Response {
    if !valid_build_id(&build_id) {
        return json_err(StatusCode::BAD_REQUEST, "bad build_id");
    }
    let uid = resolve_uid(&headers);
    let row = {
        let conn = st.db.lock();
        conn.query_row("SELECT uid, state, run_id FROM builds WHERE id=?1", [&build_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?))
        })
        .optional().ok().flatten()
    };
    let Some((owner, state, run_id)) = row else {
        return json_err(StatusCode::NOT_FOUND, "unknown build");
    };
    if owner != uid {
        return json_err(StatusCode::FORBIDDEN, "not your build");
    }
    let new_state = do_cancel(&st, &build_id, &state, run_id, Some(&uid)).await;
    json_uid(StatusCode::OK, &uid, json!({ "state": new_state }))
}

// ---- admin ----------------------------------------------------------------

#[derive(Deserialize)]
struct LoginReq {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    totp: String,
}

/// Exchange credentials for a session token. Two paths, matching the Worker: a named
/// admin (username + password (PBKDF2) + that user's own TOTP), or master break-glass
/// (the ADMIN_TOKEN + the master TOTP secret). On success the session carries the
/// identity ("master" or the username).
async fn admin_login(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<LoginReq>,
) -> Response {
    let client = client_ip(&headers, peer, &st.cfg.ip_header);
    let ip_full = client.to_string();
    let ip = ip_bucket(client);
    let country = ip_country(&st, client);
    // Throttle brute force: too many recent failures from this IP bucket → reject early.
    {
        let conn = st.db.lock();
        let fails: i64 = conn
            .query_row(
                "SELECT count(*) FROM events WHERE kind='admin_login_fail' AND ip_bucket=?1 AND ts > ?2",
                rusqlite::params![ip, now() - LOGIN_FAIL_WINDOW_SECS],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if fails >= LOGIN_FAIL_MAX {
            log_event_geo(&conn, "admin_login_throttled", None, None, Some(&ip), "too many failed logins", Some(&ip_full), country.as_deref());
            return json_err(StatusCode::TOO_MANY_REQUESTS, "too many attempts — try again later");
        }
    }
    let totp = body.totp.trim();
    let username = body.username.as_deref().filter(|s| !s.is_empty());
    let identity: Option<String> = if let Some(uname) = username {
        // Named admin: username + password + their own TOTP (all enforced).
        let u = uname.to_lowercase();
        let row = {
            let conn = st.db.lock();
            conn.query_row(
                "SELECT pw_hash, totp_secret, disabled, last_totp_step FROM admins WHERE username=?1",
                [&u],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<i64>>(3)?)),
            )
            .optional().ok().flatten()
        };
        // Always run the PBKDF2 verify exactly once — against the real hash for a usable
        // (enrolled + enabled) account, else a fixed dummy — so a missing/disabled/unenrolled
        // username costs the same as a wrong password and timing can't enumerate usernames.
        let usable = matches!(&row, Some((Some(_), _, 0, _)));
        let pw_hash = match &row {
            Some((Some(h), _, 0, _)) => h.as_str(),
            _ => DUMMY_PW_HASH,
        };
        let pw_ok = verify_password(&body.password, pw_hash);
        // Single-use TOTP: accept the code only if its 30s step is strictly newer than the
        // last one recorded for this admin (NULL → 0, so a fresh admin's first valid code
        // passes). Carries the matched step so it can be persisted on success. The stored
        // secret is unsealed first; a sealed row without the key yields None => login fails.
        let totp_match: Option<u64> = match &row {
            Some((_, stored_secret, _, last_step)) => {
                let last = last_step.unwrap_or(0);
                open_totp(&st.cfg, stored_secret)
                    .and_then(|secret| totp_step(&secret, totp))
                    .filter(|&step| (step as i64) > last)
            }
            None => None,
        };
        match (usable && pw_ok, totp_match) {
            (true, Some(step)) => {
                let conn = st.db.lock();
                conn.execute(
                    "UPDATE admins SET last_login=?2, last_totp_step=?3 WHERE username=?1",
                    rusqlite::params![u, now(), step as i64],
                ).ok();
                // Opportunistic work-factor upgrade: if this hash predates a raise in
                // PBKDF2_ITERS, re-hash the just-verified password at the current cost. Only
                // fires once per account (next login it already matches). No CPU limit here.
                if hash_iters(pw_hash) < PBKDF2_ITERS {
                    let rehashed = hash_password(&body.password);
                    conn.execute("UPDATE admins SET pw_hash=?2 WHERE username=?1", rusqlite::params![u, rehashed]).ok();
                }
                // Same idea for the 2FA seed: a plaintext legacy row is re-written sealed
                // the first time its owner logs in after the key exists.
                if let Some((_, stored_secret, _, _)) = &row {
                    if st.cfg.totp_enc_key.is_some() && !stored_secret.starts_with("enc1.") {
                        conn.execute(
                            "UPDATE admins SET totp_secret=?2 WHERE username=?1",
                            rusqlite::params![u, seal_totp(&st.cfg, stored_secret)],
                        ).ok();
                    }
                }
                Some(u)
            }
            _ => None,
        }
    } else if let (Some(admin_token), Some(secret)) = (st.cfg.admin_token.as_deref(), st.cfg.admin_totp_secret.as_deref()) {
        // Master break-glass: token + master TOTP (env secrets, independent of the DB).
        // Single-use: the matched 30s step must be strictly newer than the last accepted one
        // (the `master_totp_step` setting, default 0), so a master code can't be replayed.
        let token_ok = constant_time_eq(body.token.as_bytes(), admin_token.as_bytes());
        let last_step = {
            let conn = st.db.lock();
            get_setting(&conn, "master_totp_step").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0)
        };
        match totp_step(secret, totp) {
            Some(step) if token_ok && step > last_step => {
                let conn = st.db.lock();
                set_setting(&conn, "master_totp_step", &step.to_string());
                Some("master".to_string())
            }
            _ => None,
        }
    } else {
        None
    };

    let Some(identity) = identity else {
        let conn = st.db.lock();
        let detail = match username {
            // Only record the username if it's in the safe charset; otherwise keep arbitrary
            // attacker-supplied text out of events.detail.
            Some(u) => {
                let lu = u.to_lowercase();
                if safe_log_username(&lu) {
                    format!("bad login ({lu})")
                } else {
                    "bad login (invalid username)".to_string()
                }
            }
            None => "bad token or 2FA".to_string(),
        };
        log_event_geo(&conn, "admin_login_fail", None, None, Some(&ip), &detail, Some(&ip_full), country.as_deref());
        return json_err(StatusCode::UNAUTHORIZED, "invalid credentials");
    };

    let session = Uuid::new_v4().to_string();
    st.sessions.lock().insert(session.clone(), (identity.clone(), now() + SESSION_TTL_SECS, now()));
    {
        let conn = st.db.lock();
        log_event_geo(&conn, "admin_login_ok", None, None, Some(&ip), &format!("session created ({identity})"), Some(&ip_full), country.as_deref());
    }
    let master = identity == "master";
    Json(json!({ "session": session, "expires_in": SESSION_TTL_SECS, "admin": identity, "master": master })).into_response()
}

async fn admin_stats(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::RawQuery(q): axum::extract::RawQuery,
) -> Response {
    // ?all=builds / ?all=events / ?all=builds,events widens that table from the light
    // default to the whole 7-day window, clamped here so the panel can't ask for an
    // unbounded read. Independent per table.
    let all_of = |what: &str| {
        q.as_deref().is_some_and(|s| {
            s.split('&')
                .filter_map(|kv| kv.strip_prefix("all="))
                .any(|v| v.split(',').any(|x| x == what))
        })
    };
    let want_all_b = all_of("builds");
    let want_all_e = all_of("events");
    let Some(me) = session_admin(&headers, &st) else {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    };
    let master = me == "master";
    let current = version_string();
    let latest = check_latest_release(&st).await;
    let update_available = latest.as_ref().is_some_and(|l| l != &current);
    let now_ts = now();
    let conn = st.db.lock();
    let lim = effective_limits(&conn, &st.cfg);
    let branch_cfg = ref_config(&conn);
    let mut counts = serde_json::Map::new();
    let mut running_n = 0i64;
    let mut queued_n = 0i64;
    for s in ["queued", "running", "done", "failed", "cancelled", "expired"] {
        let n: i64 = conn.query_row("SELECT count(*) FROM builds WHERE state=?1", [s], |r| r.get(0)).unwrap_or(0);
        if s == "running" { running_n = n; }
        if s == "queued" { queued_n = n; }
        counts.insert(s.to_string(), json!(n));
    }
    let last24: i64 = conn.query_row("SELECT count(*) FROM builds WHERE created_ts > ?1", [now_ts - DAY_SECS], |r| r.get(0)).unwrap_or(0);
    let total_done: i64 = get_setting(&conn, "total_done").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    let avg: Option<f64> = conn
        .query_row("SELECT avg(finished_ts - dispatched_ts) FROM builds WHERE (outcome='done' OR (outcome IS NULL AND state='done')) AND finished_ts IS NOT NULL AND dispatched_ts IS NOT NULL", [], |r| r.get(0))
        .optional().ok().flatten();
    // Builds counted against the global hourly cap in the current (post-reset) window.
    let reset_ts = get_setting(&conn, "limits_reset_ts").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    let usage_cutoff = (now_ts - WINDOW_SECS).max(reset_ts);
    let usage_global: i64 = conn
        .query_row(
            "SELECT count(*) FROM builds WHERE created_ts > ?1 AND NOT (state='cancelled' AND dispatched_ts IS NULL)",
            [usage_cutoff],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let recent_builds = query_recent_builds(&conn, if want_all_b { 500 } else { 25 });
    let recent_events = query_recent_events(&conn, if want_all_e { 1000 } else { 60 });
    let events_total: i64 = conn.query_row("SELECT count(*) FROM events", [], |r| r.get(0)).unwrap_or(0);
    let enabled = builds_enabled(&conn);
    let manage_users = admin_can(&conn, &me, "manage_users");
    let edit_notice = admin_can(&conn, &me, "edit_notice");
    // With the expiry, unlike the public payload: the card shows when it clears itself.
    let notice = get_notice(&conn);
    drop(conn);
    Json(json!({
        "builds_enabled": enabled,
        "counts": counts,
        "last24h": last24,
        "events_total": events_total,
        "kept_days": 7,
        "total_done": total_done,
        "avg_build_secs": avg.map(|v| v.round() as i64),
        "max_concurrent": lim.max_concurrent,
        "retention_secs": lim.retention,
        "recent_builds": recent_builds,
        "recent_events": recent_events,
        // Lets the panel link a build's run id straight to its Actions run, without the
        // static page having to hardcode the repo (config.js is rewritten at deploy time).
        "repo": st.cfg.github_repo.clone(),
        "version": current,
        "latest_version": latest,
        "update_available": update_available,
        // This backend self-updates (container swap via the update marker), so the admin
        // keeps its version + update card. The Worker sets this false and footers the version.
        "self_update": true,
        "limits": {
            "userHourly": lim.user_hourly,
            "ipHourly": lim.ip_hourly,
            "globalHourly": lim.global_hourly,
            "maxConcurrent": lim.max_concurrent,
            "maxQueue": lim.max_queue,
            "retention": lim.retention,
        },
        // What the branches card shows when collapsed. The repo's full branch list is a
        // separate call, made only when someone opens the card to edit it.
        "branches": { "enabled": branch_cfg.enabled, "default": branch_cfg.default_ref },
        "usage": {
            "globalHourly": usage_global,
            "maxConcurrent": running_n,
            "maxQueue": queued_n,
        },
        "me": me,
        "master": master,
        "manage_users": manage_users,
        "edit_notice": edit_notice,
        "notice": notice,
    }))
    .into_response()
}

/// Post or clear the single public notice banner. Empty text clears it, so the panel's
/// Clear button is just a post with no text. One notice exists at a time by construction:
/// it is one settings row, independent of the builds-disabled banner.
async fn admin_notice(State(st): State<AppState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    let Some(identity) = session_admin(&headers, &st) else {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    };
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return json_err(StatusCode::BAD_REQUEST, "bad request");
    };
    let conn = st.db.lock();
    if !admin_can(&conn, &identity, "edit_notice") {
        drop(conn);
        return json_err(StatusCode::FORBIDDEN, "not permitted");
    }
    let text = clean_notice(body.get("text").and_then(|v| v.as_str()).unwrap_or(""));
    if text.is_empty() {
        set_setting(&conn, "notice", "");
        log_event(&conn, "admin_notice", None, None, None, "notice cleared", None);
        drop(conn);
        return Json(json!({ "ok": true, "notice": serde_json::Value::Null })).into_response();
    }
    let level = norm_level(body.get("level").and_then(|v| v.as_str()).unwrap_or(""));
    // hours <= 0 or absent means no expiry; the cap keeps a typo from parking a banner for years.
    let hours = body.get("hours").and_then(|v| v.as_i64()).unwrap_or(0);
    let until = if hours > 0 { now() + hours.min(720) * 3600 } else { 0 };
    let notice = json!({ "text": text, "level": level, "until": until });
    set_setting(&conn, "notice", &notice.to_string());
    let detail = if until > 0 { format!("notice set ({level}, {hours}h)") } else { format!("notice set ({level}, no expiry)") };
    log_event(&conn, "admin_notice", None, None, None, &detail, None);
    drop(conn);
    Json(json!({ "ok": true, "notice": notice })).into_response()
}

#[derive(Deserialize)]
struct ToggleReq {
    enabled: bool,
}

/// Admin: global build kill switch (enable/disable all builds). Requires the `kill_switch`
/// privilege (or master).
async fn admin_toggle(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<ToggleReq>) -> Response {
    let Some(identity) = session_admin(&headers, &st) else {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    };
    let conn = st.db.lock();
    if !admin_can(&conn, &identity, "kill_switch") {
        drop(conn);
        return json_err(StatusCode::FORBIDDEN, "not permitted");
    }
    set_setting(&conn, "builds_enabled", if body.enabled { "1" } else { "0" });
    log_event(&conn, "admin_toggle", None, None, None, &format!("builds_enabled={}", body.enabled), None);
    drop(conn);
    Json(json!({ "builds_enabled": body.enabled })).into_response()
}

/// UI-triggered self-update: drop a marker file that a host systemd path-unit watches,
/// which runs `podman auto-update` (pull newer image + restart). The broker gets no
/// host/socket access — it only touches a file on a shared volume.
async fn admin_update(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if !session_ok(&headers, &st) {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    }
    let Some(path) = st.cfg.update_marker.as_deref() else {
        return json_err(StatusCode::NOT_IMPLEMENTED, "self-update is not configured on this deployment");
    };
    match std::fs::write(path, "update\n") {
        Ok(_) => {
            let conn = st.db.lock();
            log_event(&conn, "admin_update", None, None, None, "self-update requested", None);
            drop(conn);
            Json(json!({ "ok": true, "status": "update requested — the broker will restart on the new image shortly" })).into_response()
        }
        Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, &format!("could not write update marker: {e}")),
    }
}

/// Revoke the current admin session server-side (not just client-side).
async fn admin_logout(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(tok) = bearer(&headers) {
        st.sessions.lock().remove(tok);
    }
    Json(json!({ "ok": true })).into_response()
}

/// Admin: cancel any build (session-gated), attributed to the build's owner.
async fn admin_cancel(State(st): State<AppState>, headers: HeaderMap, Path(build_id): Path<String>) -> Response {
    if !session_ok(&headers, &st) {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    }
    if !valid_build_id(&build_id) {
        return json_err(StatusCode::BAD_REQUEST, "bad build_id");
    }
    let row = {
        let conn = st.db.lock();
        conn.query_row("SELECT uid, state, run_id FROM builds WHERE id=?1", [&build_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?))
        })
        .optional().ok().flatten()
    };
    let Some((owner, state, run_id)) = row else {
        return json_err(StatusCode::NOT_FOUND, "unknown build");
    };
    {
        let conn = st.db.lock();
        log_event(&conn, "admin_cancel", Some(&build_id), Some(&owner), None, &format!("admin cancelled (was {state})"), None);
    }
    let new_state = do_cancel(&st, &build_id, &state, run_id, Some(&owner)).await;
    Json(json!({ "state": new_state })).into_response()
}

/// Admin: remove a finished build's artifact + Actions run early (the reaper's job, on demand).
async fn admin_expire(State(st): State<AppState>, headers: HeaderMap, Path(build_id): Path<String>) -> Response {
    let Some(identity) = session_admin(&headers, &st) else {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    };
    {
        let conn = st.db.lock();
        if !admin_can(&conn, &identity, "clear_builds") {
            return json_err(StatusCode::FORBIDDEN, "not permitted");
        }
    }
    if !valid_build_id(&build_id) {
        return json_err(StatusCode::BAD_REQUEST, "bad build_id");
    }
    let row = {
        let conn = st.db.lock();
        conn.query_row("SELECT uid, state, run_id FROM builds WHERE id=?1", [&build_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?))
        })
        .optional().ok().flatten()
    };
    let Some((owner, state, run_id)) = row else {
        return json_err(StatusCode::NOT_FOUND, "unknown build");
    };
    if !matches!(state.as_str(), "done" | "failed" | "cancelled") {
        return json_err(StatusCode::BAD_REQUEST, "build is not finished");
    }
    let asset_ok = if state == "done" { delete_release_assets(&st, &build_id).await.is_ok() } else { true };
    let run_ok = match run_id {
        Some(rid) => delete_run(&st, rid).await.is_ok(),
        None => true,
    };
    if !(asset_ok && run_ok) {
        return json_err(StatusCode::BAD_GATEWAY, "GitHub cleanup failed; the cron will retry");
    }
    {
        let conn = st.db.lock();
        conn.execute("UPDATE builds SET state='expired' WHERE id=?1", [&build_id]).ok();
        log_event(&conn, "expired", Some(&build_id), Some(&owner), None, "admin removed early", None);
    }
    Json(json!({ "ok": true, "state": "expired" })).into_response()
}

/// Admin: wipe the audit log. Requires the `clear_logs` privilege (or master).
async fn admin_clear_logs(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let Some(identity) = session_admin(&headers, &st) else {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    };
    let conn = st.db.lock();
    if !admin_can(&conn, &identity, "clear_logs") {
        drop(conn);
        return json_err(StatusCode::FORBIDDEN, "not permitted");
    }
    // Keep recent admin_login_fail rows (within the throttle window) so wiping the audit
    // log can't be used to reset the per-IP brute-force throttle.
    let cleared = conn
        .execute(
            "DELETE FROM events WHERE NOT (kind='admin_login_fail' AND ts > ?1)",
            [now() - LOGIN_FAIL_WINDOW_SECS],
        )
        .unwrap_or(0);
    log_event(&conn, "admin_clear_logs", None, None, None, &format!("cleared {cleared} events"), None);
    drop(conn);
    Json(json!({ "ok": true, "cleared": cleared })).into_response()
}

/// Admin: delete finished builds (done/failed/cancelled/expired) from the list; never queued/running.
async fn admin_clear_builds(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let Some(identity) = session_admin(&headers, &st) else {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    };
    // Reap the GitHub artifacts for done/failed rows before deleting them, so clearing the
    // list doesn't orphan release assets / Actions runs (cancelled/expired already had theirs
    // removed by the reaper). Collect the rows + drop the lock before any GitHub .await —
    // never hold the DB mutex across an async call.
    let reap: Vec<(String, Option<i64>, String)> = {
        let conn = st.db.lock();
        if !admin_can(&conn, &identity, "clear_builds") {
            drop(conn);
            return json_err(StatusCode::FORBIDDEN, "not permitted");
        }
        let Ok(mut stmt) = conn.prepare("SELECT id, run_id, state FROM builds WHERE state IN ('done','failed')") else {
            return json_err(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        };
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, String>(2)?)))
            .map(|it| it.filter_map(|x| x.ok()).collect())
            .unwrap_or_default()
    };
    for (id, run_id, state) in reap {
        if state == "done" {
            let _ = delete_release_assets(&st, &id).await; // best-effort: ignore GitHub errors
        }
        if let Some(rid) = run_id {
            let _ = delete_run(&st, rid).await; // best-effort: ignore GitHub errors
        }
    }
    let conn = st.db.lock();
    let cleared = conn
        .execute("DELETE FROM builds WHERE state IN ('done','failed','cancelled','expired')", [])
        .unwrap_or(0);
    log_event(&conn, "admin_clear_builds", None, None, None, &format!("cleared {cleared} finished builds"), None);
    drop(conn);
    Json(json!({ "ok": true, "cleared": cleared })).into_response()
}

/// Admin: reset the hourly rate-limit window (mark "now"; queries ignore earlier builds).
/// Requires the `reset_limits` privilege (or master).
async fn admin_reset_limits(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let Some(identity) = session_admin(&headers, &st) else {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    };
    let conn = st.db.lock();
    if !admin_can(&conn, &identity, "reset_limits") {
        drop(conn);
        return json_err(StatusCode::FORBIDDEN, "not permitted");
    }
    set_setting(&conn, "limits_reset_ts", &now().to_string());
    log_event(&conn, "admin_reset_limits", None, None, None, "hourly limits reset", None);
    drop(conn);
    Json(json!({ "ok": true })).into_response()
}

/// Admin: set runtime limit overrides (stored as the `limits` setting, layered over env).
/// Requires the `edit_limits` privilege (or master).
async fn admin_limits(State(st): State<AppState>, headers: HeaderMap, raw: Bytes) -> Response {
    let Some(identity) = session_admin(&headers, &st) else {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    };
    let body: serde_json::Value = serde_json::from_slice(&raw).unwrap_or_else(|_| json!({}));
    let conn = st.db.lock();
    if !admin_can(&conn, &identity, "edit_limits") {
        drop(conn);
        return json_err(StatusCode::FORBIDDEN, "not permitted");
    }
    let cur = effective_limits(&conn, &st.cfg);
    // Each key: a positive int ≤ 100000 wins, else keep the current value.
    let pick = |key: &str, cur_val: i64| -> i64 {
        match js_parse_int(&body[key]) {
            Some(v) if v > 0 && v <= 100_000 => v,
            _ => cur_val,
        }
    };
    let next = json!({
        "userHourly": pick("userHourly", cur.user_hourly),
        "ipHourly": pick("ipHourly", cur.ip_hourly),
        "globalHourly": pick("globalHourly", cur.global_hourly),
        "maxConcurrent": pick("maxConcurrent", cur.max_concurrent),
        "maxQueue": pick("maxQueue", cur.max_queue),
        "retention": pick("retention", cur.retention),
    });
    let next_str = next.to_string();
    set_setting(&conn, "limits", &next_str);
    log_event(&conn, "admin_limits", None, None, None, &next_str, None);
    drop(conn);
    Json(json!({ "ok": true, "limits": next })).into_response()
}

/// The branch picker's own data: the repo's real branch list alongside what is enabled now.
/// Fetched when the card is opened for editing, not on the panel's poll — the current
/// selection rides along on admin stats, which is all the collapsed view needs.
async fn admin_branches(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if session_admin(&headers, &st).is_none() {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    }
    let rc = { let conn = st.db.lock(); ref_config(&conn) };
    let all = repo_branches(&st).await;
    Json(json!({
        "all": all,
        "repo": st.cfg.thingino_repo.clone(),
        "enabled": rc.enabled,
        "default": rc.default_ref,
    }))
    .into_response()
}

/// Set which branches visitors may build from. Shares the edit_limits privilege: both are
/// "what the builder will accept from a visitor", and neither can reach anyone's account.
async fn admin_set_branches(State(st): State<AppState>, headers: HeaderMap, raw: Bytes) -> Response {
    let Some(identity) = session_admin(&headers, &st) else {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    };
    {
        let conn = st.db.lock();
        if !admin_can(&conn, &identity, "edit_limits") {
            return json_err(StatusCode::FORBIDDEN, "not permitted");
        }
    }
    let body: serde_json::Value = serde_json::from_slice(&raw).unwrap_or_else(|_| json!({}));
    let mut want: Vec<String> = Vec::new();
    for name in body["enabled"].as_array().unwrap_or(&Vec::new()).iter().filter_map(|e| e.as_str()) {
        if !want.iter().any(|r| r == name) {
            want.push(name.to_string());
        }
    }
    // An empty set would leave the page with nothing to offer and every request coerced to a
    // branch nobody picked. Turning the builder off is the kill switch's job, not this one's.
    if want.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "enable at least one branch");
    }
    if want.len() > MAX_REFS {
        return json_err(StatusCode::BAD_REQUEST, &format!("at most {MAX_REFS} branches"));
    }
    // Echoed names are capped and land in the panel via textContent, never as markup.
    let clip = |s: &str| s.chars().take(60).collect::<String>();
    if let Some(bad) = want.iter().find(|b| !valid_ref_name(b)) {
        return json_err(StatusCode::BAD_REQUEST, &format!("not a usable branch name: {}", clip(bad)));
    }
    // Must exist upstream: enabling a typo would offer visitors a branch whose build can only
    // fail at checkout, minutes later. Skipped when the list is empty, which means the fetch
    // failed rather than that the repo has no branches — no reason to block an edit on that.
    let all = repo_branches(&st).await;
    if !all.is_empty() {
        if let Some(gone) = want.iter().find(|b| !all.contains(b)) {
            return json_err(StatusCode::BAD_REQUEST, &format!("no such branch: {}", clip(gone)));
        }
    }
    let wanted_default = body["default"].as_str().unwrap_or("");
    let default_ref = if want.iter().any(|r| r == wanted_default) {
        wanted_default.to_string()
    } else {
        want[0].clone()
    };
    let next = json!({ "enabled": want, "default": default_ref });
    let next_str = next.to_string();
    {
        let conn = st.db.lock();
        set_setting(&conn, "branches", &next_str);
        log_event(&conn, "admin_branches", None, None, None, &next_str, None);
    }
    Json(json!({ "ok": true, "enabled": want, "default": default_ref })).into_response()
}

// --- Admin user management (master only) + invite self-enrollment ----------

#[derive(Deserialize)]
struct InviteReq {
    #[serde(default)]
    username: String,
}

/// Master or a `manage_users` admin: invite a new named admin (generates a one-time invite
/// token + TOTP secret). The actual inviter is recorded as `created_by`.
async fn admin_invite(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<InviteReq>) -> Response {
    let Some(identity) = session_admin(&headers, &st) else {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    };
    let conn = st.db.lock();
    if !admin_can(&conn, &identity, "manage_users") {
        drop(conn);
        return json_err(StatusCode::FORBIDDEN, "not permitted");
    }
    let u = body.username.to_lowercase().trim().to_string();
    // "master" is the reserved break-glass identity — never let it be created as a named
    // admin (the regex below would otherwise allow it). Empty/whitespace is rejected by
    // valid_username (length < 3 after the trim above).
    if u == "master" {
        return json_err(StatusCode::BAD_REQUEST, "reserved username");
    }
    if !valid_username(&u) {
        return json_err(StatusCode::BAD_REQUEST, "username must be 3-32 chars: a-z 0-9 . _ -");
    }
    let token = rand_token();
    let secret = new_totp_secret();
    let exp = now() + 3600; // invite valid 60 minutes
    let exists = conn
        .query_row("SELECT 1 FROM admins WHERE username=?1", [&u], |_| Ok(()))
        .optional().ok().flatten().is_some();
    if exists {
        return json_err(StatusCode::CONFLICT, "that username already exists");
    }
    if conn
        .execute(
            "INSERT INTO admins(username, totp_secret, invite_token, invite_expires, created_ts, created_by) VALUES (?1,?2,?3,?4,?5,?6)",
            rusqlite::params![u, seal_totp(&st.cfg, &secret), token, exp, now(), identity],
        )
        .is_err()
    {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
    }
    log_event(&conn, "admin_user_invited", None, None, None, &format!("invited {u}"), None);
    drop(conn);
    Json(json!({ "ok": true, "username": u, "invite_token": token, "expires_in": 3600 })).into_response()
}

/// Master or a `manage_users` admin: list admin users with their state
/// (active/invited/invite-expired/disabled).
async fn admin_list_users(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let Some(identity) = session_admin(&headers, &st) else {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    };
    let conn = st.db.lock();
    if !admin_can(&conn, &identity, "manage_users") {
        drop(conn);
        return json_err(StatusCode::FORBIDDEN, "not permitted");
    }
    let users = query_admin_users(&conn);
    drop(conn);
    Json(json!({ "users": users })).into_response()
}

/// Master or a `manage_users` admin: delete a named admin + kill its live sessions.
async fn admin_delete_user(State(st): State<AppState>, headers: HeaderMap, Path(username): Path<String>) -> Response {
    let Some(identity) = session_admin(&headers, &st) else {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    };
    let u = username.to_lowercase();
    let deleted = {
        let conn = st.db.lock();
        if !admin_can(&conn, &identity, "manage_users") {
            drop(conn);
            return json_err(StatusCode::FORBIDDEN, "not permitted");
        }
        let n = conn.execute("DELETE FROM admins WHERE username=?1", [&u]).unwrap_or(0);
        log_event(&conn, "admin_user_deleted", None, None, None, &format!("deleted {u}"), None);
        n
    };
    st.sessions.lock().retain(|_, (id, _, _)| id != &u);
    Json(json!({ "ok": true, "deleted": deleted })).into_response()
}

#[derive(Deserialize)]
struct DisableReq {
    #[serde(default)]
    disabled: bool,
}

/// Master or a `manage_users` admin: disable/enable a named admin (disabling also kills its
/// sessions). Not used by the current frontend; present for full Worker parity. Tolerates an
/// empty/invalid body (defaults to enabled), like the Worker's `catch { body = {} }`.
async fn admin_disable_user(State(st): State<AppState>, headers: HeaderMap, Path(username): Path<String>, raw: Bytes) -> Response {
    let Some(identity) = session_admin(&headers, &st) else {
        return json_err(StatusCode::UNAUTHORIZED, "admin auth required");
    };
    let disabled = serde_json::from_slice::<DisableReq>(&raw).map(|b| b.disabled).unwrap_or(false);
    let u = username.to_lowercase();
    {
        let conn = st.db.lock();
        if !admin_can(&conn, &identity, "manage_users") {
            drop(conn);
            return json_err(StatusCode::FORBIDDEN, "not permitted");
        }
        conn.execute("UPDATE admins SET disabled=?2 WHERE username=?1", rusqlite::params![u, i64::from(disabled)]).ok();
        log_event(&conn, "admin_user_disabled", None, None, None, &format!("{} {}", if disabled { "disabled" } else { "enabled" }, u), None);
    }
    if disabled {
        st.sessions.lock().retain(|_, (id, _, _)| id != &u);
    }
    Json(json!({ "ok": true })).into_response()
}

/// Master only: replace a named admin's granted privilege set (the per-action grants gated
/// by `admin_can`). Unknown names are dropped and dupes collapsed (request order preserved);
/// an empty/missing/non-array `privileges` clears all. Mirrors the Worker's set-privileges.
async fn admin_set_privileges(State(st): State<AppState>, headers: HeaderMap, Path(username): Path<String>, raw: Bytes) -> Response {
    if let Some(e) = require_master(&headers, &st) {
        return e;
    }
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return json_err(StatusCode::BAD_REQUEST, "bad request");
    };
    // Keep only the known privileges, in request order, first-occurrence deduped — the
    // Rust form of `[...new Set(body.privileges.filter((p) => ADMIN_PRIVS.includes(p)))]`.
    let mut privs: Vec<String> = Vec::new();
    if let Some(arr) = body.get("privileges").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                if matches!(s, "clear_logs" | "clear_builds" | "reset_limits" | "edit_limits" | "kill_switch" | "manage_users" | "edit_notice") && !privs.iter().any(|p| p == s) {
                    privs.push(s.to_string());
                }
            }
        }
    }
    let u = username.to_lowercase();
    let stored = serde_json::to_string(&privs).unwrap_or_else(|_| "[]".to_string());
    let conn = st.db.lock();
    let changed = conn
        .execute("UPDATE admins SET privileges=?1 WHERE username=?2", rusqlite::params![stored, u])
        .unwrap_or(0);
    if changed == 0 {
        drop(conn);
        return json_err(StatusCode::NOT_FOUND, "unknown user");
    }
    log_event(&conn, "admin_privileges", None, None, None, &format!("{u}: [{}]", privs.join(",")), None);
    drop(conn);
    Json(json!({ "ok": true, "username": u, "privileges": privs })).into_response()
}

/// Invite enrollment (no session — the invitee isn't an admin yet): fetch the TOTP secret.
async fn admin_get_invite(State(st): State<AppState>, Path(token): Path<String>) -> Response {
    let row = {
        let conn = st.db.lock();
        conn.query_row(
            "SELECT username, totp_secret, invite_expires, pw_hash FROM admins WHERE invite_token=?1",
            [&token],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<String>>(3)?)),
        )
        .optional().ok().flatten()
    };
    let Some((username, secret, invite_expires, pw_hash)) = row else {
        return json_err(StatusCode::NOT_FOUND, "invalid or already-used invite");
    };
    if pw_hash.is_some() {
        return json_err(StatusCode::NOT_FOUND, "invalid or already-used invite");
    }
    if invite_expires.unwrap_or(0) <= now() {
        return json_err(StatusCode::GONE, "this invite has expired");
    }
    // The enrollee needs the plaintext seed once, to scan into their authenticator; this
    // is the enrollment bootstrap and it is gated by the one-time invite token.
    let Some(secret) = open_totp(&st.cfg, &secret) else {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, "server key unavailable, ask the master admin");
    };
    let otpauth = invite_otpauth(&username, &secret);
    Json(json!({ "username": username, "secret": secret, "otpauth": otpauth })).into_response()
}

#[derive(Deserialize)]
struct AcceptReq {
    #[serde(default)]
    token: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    totp: String,
}

/// Invite enrollment: set the password (after verifying the TOTP) and clear the invite.
async fn admin_accept_invite(State(st): State<AppState>, Json(body): Json<AcceptReq>) -> Response {
    let row = {
        let conn = st.db.lock();
        conn.query_row(
            "SELECT username, totp_secret, invite_expires, pw_hash, last_totp_step FROM admins WHERE invite_token=?1",
            [&body.token],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, Option<i64>>(4)?)),
        )
        .optional().ok().flatten()
    };
    let Some((username, totp_secret, invite_expires, pw_hash, _last_totp_step)) = row else {
        return json_err(StatusCode::NOT_FOUND, "invalid or already-used invite");
    };
    if pw_hash.is_some() {
        return json_err(StatusCode::NOT_FOUND, "invalid or already-used invite");
    }
    if invite_expires.unwrap_or(0) <= now() {
        return json_err(StatusCode::GONE, "this invite has expired");
    }
    if body.password.chars().count() < 10 {
        return json_err(StatusCode::BAD_REQUEST, "password must be at least 10 characters");
    }
    // Validate the 2FA code, but do NOT consume the step here — enrollment isn't a login, and
    // advancing it would reject the user's immediate first login with the same code. Single-use
    // anti-replay applies from the first login onward (login advances the step).
    let Some(totp_secret) = open_totp(&st.cfg, &totp_secret) else {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, "server key unavailable, ask the master admin");
    };
    if totp_step(&totp_secret, body.totp.trim()).is_none() {
        return json_err(StatusCode::UNAUTHORIZED, "that 2FA code doesn't match — re-scan and try the next code");
    }
    let hash = hash_password(&body.password);
    let conn = st.db.lock();
    conn.execute(
        "UPDATE admins SET pw_hash=?2, invite_token=NULL, invite_expires=NULL WHERE username=?1",
        rusqlite::params![username, hash],
    ).ok();
    log_event(&conn, "admin_user_enrolled", None, None, None, &format!("{username} enrolled"), None);
    drop(conn);
    Json(json!({ "ok": true, "username": username })).into_response()
}

// ---- query helpers --------------------------------------------------------

/// Find an existing build for this exact (defconfig, commit, options) that's worth
/// reusing: in flight (queued/running, not being cancelled) or done within the
/// retention window. Options are part of the key: an image built without NetConsole
/// is not the image a NetConsole request wants.
fn find_existing(conn: &Connection, defconfig: &str, commit: &str, options: &str, done_cutoff: i64, cfg: &Config) -> Option<(String, String, Option<String>)> {
    conn.query_row(
        "SELECT id, state, cancel_requested FROM builds
         WHERE defconfig=?1 AND commit_sha=?2 AND COALESCE(options,'')=?3
           AND (state IN ('queued','running') OR (state='done' AND finished_ts > ?4))
           AND NOT (state='running' AND cancel_requested=1)
         ORDER BY created_ts DESC LIMIT 1",
        rusqlite::params![defconfig, commit, options, done_cutoff],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)),
    )
    .optional().ok().flatten()
    .map(|(id, state, cancel_req)| {
        let dstate = if state == "running" && cancel_req != 0 { "cancelling".to_string() } else { state };
        let dl = if dstate == "done" { Some(asset_url(cfg, &id)) } else { None };
        (id, dstate, dl)
    })
}

fn latest_user_build(conn: &Connection, cfg: &Config, uid: &str, now_ts: i64) -> Option<serde_json::Value> {
    let (id, defconfig, real_state, created_ts, dispatched_ts, finished_ts, cancel_req, options) = conn
        .query_row(
            "SELECT id, defconfig, state, created_ts, dispatched_ts, finished_ts, cancel_requested, COALESCE(options,'') FROM builds WHERE uid=?1 ORDER BY created_ts DESC LIMIT 1",
            [uid],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, Option<i64>>(4)?, r.get::<_, Option<i64>>(5)?, r.get::<_, i64>(6)?, r.get::<_, String>(7)?)),
        )
        .optional().ok().flatten()?;
    let state = if real_state == "running" && cancel_req != 0 { "cancelling".to_string() } else { real_state };
    let position: i64 = if state == "queued" {
        conn.query_row("SELECT count(*) FROM builds WHERE state='queued' AND created_ts <= ?1", [created_ts], |r| r.get(0)).unwrap_or(1)
    } else {
        0
    };
    let elapsed = match state.as_str() {
        "running" | "cancelling" => dispatched_ts.map(|d| now_ts - d).unwrap_or(0),
        "queued" => now_ts - created_ts,
        _ => match (finished_ts, dispatched_ts) {
            (Some(f), Some(d)) => f - d,
            _ => 0,
        },
    };
    Some(json!({
        "build_id": id,
        "defconfig": defconfig,
        "options": options,
        "state": state,
        "position": position,
        "elapsed_secs": elapsed,
        "download_url": if state == "done" { Some(asset_url(cfg, &id)) } else { None },
    }))
}

fn query_recent_builds(conn: &Connection, limit: i64) -> Vec<serde_json::Value> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, defconfig, state, created_ts, dispatched_ts, finished_ts, run_id, cancel_requested, uid, ip_bucket, ip_full, outcome, ref, country, COALESCE(options,'') FROM builds ORDER BY created_ts DESC LIMIT ?1",
    ) else {
        return vec![];
    };
    let it = stmt.query_map([limit], |r| {
        let real_state: String = r.get(2)?;
        let cancel_req: i64 = r.get(7)?;
        let state = if real_state == "running" && cancel_req != 0 { "cancelling".to_string() } else { real_state };
        let ip_bucket: String = r.get(9)?;
        let ip_full: Option<String> = r.get(10)?;
        // Full client IP when stored, falling back to the bucket (older rows have no ip_full).
        let ip = ip_full.filter(|s| !s.is_empty()).unwrap_or_else(|| ip_bucket.clone());
        Ok(json!({
            "build_id": r.get::<_, String>(0)?,
            "defconfig": r.get::<_, String>(1)?,
            "state": state,
            "outcome": r.get::<_, Option<String>>(11)?,
            "ref": r.get::<_, Option<String>>(12)?,
            "created_ts": r.get::<_, i64>(3)?,
            "dispatched_ts": r.get::<_, Option<i64>>(4)?,
            "finished_ts": r.get::<_, Option<i64>>(5)?,
            "run_id": r.get::<_, Option<i64>>(6)?,
            "uid": r.get::<_, String>(8)?,
            "ip": ip,
            "ip_bucket": ip_bucket,
            "country": r.get::<_, Option<String>>(13)?,
            "options": r.get::<_, String>(14)?,
        }))
    });
    match it {
        Ok(rows) => rows.filter_map(|x| x.ok()).collect(),
        Err(_) => vec![],
    }
}

fn query_recent_events(conn: &Connection, limit: i64) -> Vec<serde_json::Value> {
    let Ok(mut stmt) = conn.prepare("SELECT ts, kind, build_id, detail, uid, ip_bucket, ip_full, country FROM events ORDER BY id DESC LIMIT ?1") else {
        return vec![];
    };
    let it = stmt.query_map([limit], |r| {
        let ip_bucket: Option<String> = r.get(5)?;
        let ip_full: Option<String> = r.get(6)?;
        let ip = ip_full.filter(|s| !s.is_empty()).or_else(|| ip_bucket.clone());
        Ok(json!({
            "ts": r.get::<_, i64>(0)?,
            "kind": r.get::<_, String>(1)?,
            "build_id": r.get::<_, Option<String>>(2)?,
            "detail": r.get::<_, String>(3)?,
            "uid": r.get::<_, Option<String>>(4)?,
            "ip": ip,
            "ip_bucket": ip_bucket,
            "country": r.get::<_, Option<String>>(7)?,
        }))
    });
    match it {
        Ok(rows) => rows.filter_map(|x| x.ok()).collect(),
        Err(_) => vec![],
    }
}

fn query_admin_users(conn: &Connection) -> Vec<serde_json::Value> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT username, pw_hash, invite_expires, disabled, created_ts, last_login, privileges, invite_token FROM admins ORDER BY created_ts DESC",
    ) else {
        return vec![];
    };
    let now_ts = now();
    let it = stmt.query_map([], |r| {
        let username: String = r.get(0)?;
        let pw_hash: Option<String> = r.get(1)?;
        let invite_expires: Option<i64> = r.get(2)?;
        let disabled: i64 = r.get(3)?;
        let created_ts: i64 = r.get(4)?;
        let last_login: Option<i64> = r.get(5)?;
        let privileges_raw: Option<String> = r.get(6)?;
        let invite_token: Option<String> = r.get(7)?;
        // The granted privilege set as a JSON array of strings (empty on NULL/parse error).
        let privileges: Vec<String> = privileges_raw
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .unwrap_or_default();
        let state = if disabled != 0 {
            "disabled"
        } else if pw_hash.is_some() {
            "active"
        } else if invite_expires.unwrap_or(0) > now_ts {
            "invited"
        } else {
            "invite-expired"
        };
        let mut obj = json!({
            "username": username,
            "state": state,
            "created_ts": created_ts,
            "last_login": last_login,
            "privileges": privileges,
        });
        // For a pending invite, return the token + expiry so the master can recover the link.
        if state == "invited" {
            if let Some(m) = obj.as_object_mut() {
                m.insert("invite_token".into(), json!(invite_token));
                m.insert("invite_expires".into(), json!(invite_expires));
            }
        }
        Ok(obj)
    });
    match it {
        Ok(rows) => rows.filter_map(|x| x.ok()).collect(),
        Err(_) => vec![],
    }
}

// ---- scheduler ------------------------------------------------------------

// Public reads (no auth) so a builder-repo-scoped token needs no thingino access.

/// Which of the firmware repo's branches the builder offers. Chosen in the admin panel
/// from the repo's real branch list and kept as ONE settings row, {enabled, default}, so
/// reading it costs a single row. Mirrors the Worker's `refConfig` exactly, including the
/// row's name and JSON shape: the two brokers share a database schema.
///
/// The trio below is the fallback for a broker that has never been configured, or whose row
/// is missing/unparseable/empty, so a fresh deploy behaves as it did before this was
/// configurable.
const REF_FALLBACK: [&str; 3] = ["master", "ciao", "stable"];
const MAX_REFS: usize = 20;

#[derive(Clone, Debug)]
struct RefConfig {
    enabled: Vec<String>,
    default_ref: String,
}
impl RefConfig {
    fn fallback() -> Self {
        Self {
            enabled: REF_FALLBACK.iter().map(|s| (*s).to_string()).collect(),
            default_ref: REF_FALLBACK[0].to_string(),
        }
    }
    /// The requested branch if it is enabled, else the configured default. Anything not
    /// enabled (including empty/missing) is coerced, so only an offered ref ever reaches
    /// the GitHub API — no arbitrary-ref injection.
    fn norm(&self, req: &str) -> String {
        if self.enabled.iter().any(|r| r == req) { req.to_string() } else { self.default_ref.clone() }
    }
}

/// A branch name we are willing to put in a URL and a CI command line. Git's own refname
/// rules, tightened: must start alphanumeric (so it can never be read as an option), then
/// letters, digits, dot, underscore, dash or slash, with none of git's illegal sequences
/// and a length cap. Accepts exactly what the Worker's `validRefName` accepts — the charset
/// is ASCII-only, so the byte-length cap here and its UTF-16 one agree on everything that
/// gets past the charset check, and reject everything that does not.
///
/// Membership in `enabled` is the real gate; this is the shape check for the places
/// membership cannot be checked (see `dispatch_build`) and the filter that keeps a hostile
/// settings row inert.
fn valid_ref_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
        && !s.contains("..")
        && !s.contains("@{")
        && !s.contains("//")
        && !s.ends_with('.')
        && !s.ends_with('/')
        && !s.ends_with(".lock")
        && !s.contains(".lock/")
}

/// Read the branch config. An empty result means the row said nothing usable, so the
/// built-in set stands: "no branches at all" is never a state a visitor should land in —
/// turning the builder off is the kill switch's job.
fn ref_config(conn: &Connection) -> RefConfig {
    let Some(raw) = get_setting(conn, "branches") else { return RefConfig::fallback() };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else { return RefConfig::fallback() };
    let mut enabled: Vec<String> = Vec::new();
    for name in v["enabled"].as_array().unwrap_or(&Vec::new()).iter().filter_map(|e| e.as_str()) {
        if valid_ref_name(name) && !enabled.iter().any(|r| r == name) {
            enabled.push(name.to_string());
        }
    }
    enabled.truncate(MAX_REFS);
    if enabled.is_empty() {
        return RefConfig::fallback();
    }
    let want = v["default"].as_str().unwrap_or("");
    let default_ref = if enabled.iter().any(|r| r == want) { want.to_string() } else { enabled[0].clone() };
    RefConfig { enabled, default_ref }
}

/// The firmware repo's real branch list, for the admin picker and for validating a save.
/// Cached ~5 min in settings like the commit and defconfig lookups, so opening the panel
/// over and over costs one GitHub call rather than one per open. Deliberately a single
/// page: 100 bounds the parse, and a repo with more branches than that has bigger problems
/// than this picker. A failed fetch falls back to the last-good list rather than to "no
/// branches", which would otherwise read as "every branch you have enabled is gone".
async fn repo_branches(st: &AppState) -> Vec<String> {
    let (cached, ts) = {
        let conn = st.db.lock();
        (
            get_setting(&conn, "gh_branches"),
            get_setting(&conn, "gh_branches_ts").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0),
        )
    };
    let last = || -> Vec<String> {
        cached.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default()
    };
    if cached.is_some() && now() - ts < THINGINO_CACHE_SECS {
        return last();
    }
    let url = format!("https://api.github.com/repos/{}/branches?per_page=100", st.cfg.thingino_repo);
    let Ok(resp) = gh(st.http.get(&url).bearer_auth(github_token(st).await)).send().await else {
        return last();
    };
    let Ok(v) = resp.json::<serde_json::Value>().await else { return last() };
    let mut list: Vec<String> = v
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|e| e["name"].as_str())
                .filter(|n| valid_ref_name(n))
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    list.sort();
    list.dedup();
    if list.is_empty() {
        return last();
    }
    {
        let conn = st.db.lock();
        set_setting(&conn, "gh_branches", &serde_json::to_string(&list).unwrap_or_default());
        set_setting(&conn, "gh_branches_ts", &now().to_string());
    }
    list
}

/// Latest commit sha on a (validated) branch of the thingino repo.
async fn fetch_commit(st: &AppState, git_ref: &str) -> Option<String> {
    let url = format!("https://api.github.com/repos/{}/commits/{}", st.cfg.thingino_repo, git_ref);
    match gh(st.http.get(&url).bearer_auth(github_token(st).await)).send().await {
        Ok(r) => r.json::<serde_json::Value>().await.ok().and_then(|v| v["sha"].as_str().map(|s| s.to_string())),
        Err(_) => None,
    }
}

fn valid_board(n: &str) -> bool {
    // board tokens are lowercase/digit/underscore, plus '+' for the eth+<wifi> combos.
    !n.is_empty() && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '+')
}

/// Dir names (board folders) under configs/<subdir> at a commit.
async fn fetch_camera_dir(st: &AppState, commit: &str, subdir: &str) -> Option<Vec<String>> {
    let url = format!("https://api.github.com/repos/{}/contents/configs/{}?ref={}", st.cfg.thingino_repo, subdir, commit);
    let v: serde_json::Value = gh(st.http.get(&url).bearer_auth(github_token(st).await)).send().await.ok()?.json().await.ok()?;
    let list: Vec<String> = v
        .as_array()?
        .iter()
        .filter(|e| e["type"].as_str() == Some("dir"))
        .filter_map(|e| e["name"].as_str())
        .filter(|n| valid_board(n))
        .map(|s| s.to_string())
        .collect();
    Some(list)
}

/// Buildable boards = configs/cameras (stable) + configs/cameras-exp (experimental).
/// The workflow detects which group a board is in and passes GROUP= accordingly.
async fn fetch_defconfigs(st: &AppState, commit: &str) -> Option<Vec<String>> {
    let mut names = fetch_camera_dir(st, commit, "cameras").await?;
    if let Some(exp) = fetch_camera_dir(st, commit, "cameras-exp").await {
        names.extend(exp);
    }
    names.sort();
    names.dedup();
    if names.is_empty() {
        None
    } else {
        Some(names)
    }
}

/// Resolve thingino's pinned commit + the defconfig list at that commit for the chosen
/// branch, cached per-branch (~5 min TTL). `req_ref` is coerced to an enabled branch first,
/// so only an offered ref hits the GitHub API. The list is re-fetched only when that
/// branch's commit moves; on any failure the last-good per-branch cache (seeded from
/// defconfigs.json on first miss) is kept.
async fn resolve_thingino(st: &AppState, req_ref: &str) -> Thingino {
    let rc = { let conn = st.db.lock(); ref_config(&conn) };
    resolve_thingino_ref(st, &rc.norm(req_ref)).await
}

/// The body of the above, for a caller that has already coerced the ref against a branch
/// config it holds — so a stats poll reads that config once instead of twice.
async fn resolve_thingino_ref(st: &AppState, git_ref: &str) -> Thingino {
    // Fast path: a fresh cached entry for this branch.
    {
        let map = st.thingino.lock();
        if let Some(t) = map.get(git_ref) {
            if t.commit.is_some() && now() - t.fetched_at < THINGINO_CACHE_SECS {
                return t.clone();
            }
        }
    }
    let commit = fetch_commit(st, git_ref).await;
    let need_list = {
        let map = st.thingino.lock();
        let list_commit = map.get(git_ref).and_then(|t| t.list_commit.clone());
        match (&commit, &list_commit) {
            (Some(c), Some(lc)) => c != lc,
            (Some(_), None) => true,
            (None, _) => false,
        }
    };
    let fetched = match (&commit, need_list) {
        (Some(c), true) => fetch_defconfigs(st, c).await.map(|l| (l, c.clone())),
        _ => None,
    };
    let mut map = st.thingino.lock();
    // Seed a brand-new branch entry from the baked fallback list so a first miss still
    // returns something usable; existing entries keep their last-good values.
    let t = map.entry(git_ref.to_string()).or_insert_with(|| Thingino {
        commit: None,
        list: st.fallback_list.clone(),
        set: st.fallback_set.clone(),
        list_commit: None,
        fetched_at: 0,
    });
    if let Some(c) = commit {
        t.commit = Some(c);
        t.fetched_at = now();
    }
    if let Some((list, lc)) = fetched {
        t.set = Arc::new(list.iter().cloned().collect());
        t.list = Arc::new(list);
        t.list_commit = Some(lc);
        tracing::info!("defconfigs refreshed for {}: {} boards @ {}", git_ref, t.list.len(), t.list_commit.as_deref().unwrap_or("?"));
    }
    t.clone()
}

async fn scheduler_loop(st: AppState) {
    let mut tick = tokio::time::interval(Duration::from_secs(10));
    loop {
        tick.tick().await;
        // Isolate each step in its own task: a panic surfaces as a logged JoinError
        // instead of permanently killing the scheduler for the rest of the process.
        let st2 = st.clone();
        match tokio::spawn(async move { scheduler_step(&st2).await }).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!("scheduler step error: {e}"),
            Err(e) => tracing::error!("scheduler step panicked: {e}"),
        }
    }
}

struct RunRow {
    run_id: i64,
    name: String,
    status: String,
    conclusion: Option<String>,
}

/// (id, run_id, dispatched_ts, cancel_requested)
type RunningBuild = (String, Option<i64>, i64, bool);
/// (id, defconfig, commit_sha, ref, options)
type QueuedBuild = (String, String, Option<String>, Option<String>, String);

async fn scheduler_step(st: &AppState) -> anyhow::Result<()> {
    let now_ts = now();
    // Keep the branch caches warm (picks up new boards per branch). This used to warm every
    // branch, which was safe while there were exactly three of them; the list is
    // admin-editable now, so it warms the default (where most visitors land) plus one other
    // per tick, rotated by the clock so no cursor has to be stored. A ref left cold just
    // means the next request for it refreshes it itself, which is already what happens
    // whenever its TTL lapses. Mirrors the Worker's cron.
    let rc = { let conn = st.db.lock(); ref_config(&conn) };
    let others: Vec<&String> = rc.enabled.iter().filter(|r| **r != rc.default_ref).collect();
    let _ = resolve_thingino_ref(st, &rc.default_ref).await;
    if !others.is_empty() {
        let pick = ((now_ts / 60).rem_euclid(others.len() as i64)) as usize;
        let _ = resolve_thingino_ref(st, others[pick]).await;
    }
    let lim = { let conn = st.db.lock(); effective_limits(&conn, &st.cfg) };

    // 1) Snapshot running builds + the next queued builds to dispatch.
    let (running, to_dispatch): (Vec<RunningBuild>, Vec<QueuedBuild>) = {
        let conn = st.db.lock();
        let running: Vec<RunningBuild> = {
            let mut stmt = conn.prepare("SELECT id, run_id, dispatched_ts, cancel_requested FROM builds WHERE state='running'")?;
            let rows = stmt
                .query_map([], |r| {
                    let id: String = r.get(0)?;
                    let run_id: Option<i64> = r.get(1)?;
                    let disp: Option<i64> = r.get(2)?;
                    let can: i64 = r.get(3)?;
                    Ok((id, run_id, disp.unwrap_or(now_ts), can != 0))
                })?
                .filter_map(|x| x.ok())
                .collect();
            rows
        };
        let slots = (lim.max_concurrent - running.len() as i64).max(0);
        let to_dispatch: Vec<QueuedBuild> = if slots > 0 {
            let mut q = conn.prepare("SELECT id, defconfig, commit_sha, ref, COALESCE(options,'') FROM builds WHERE state='queued' ORDER BY created_ts ASC LIMIT ?1")?;
            let rows = q
                .query_map([slots], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, String>(4)?)))?
                .filter_map(|x| x.ok())
                .collect::<Vec<_>>();
            rows
        } else {
            vec![]
        };
        (running, to_dispatch)
    };

    // 2) One Actions runs listing per tick covers correlation + status.
    let runs = if running.is_empty() { vec![] } else { fetch_runs(st).await.unwrap_or_default() };

    // 3) Reconcile each running build.
    for (id, run_id_opt, dispatched_ts, cancel_req) in &running {
        let matched = runs
            .iter()
            .find(|r| run_id_opt.map(|rid| rid == r.run_id).unwrap_or(false) || r.name.contains(id.as_str()));

        if *cancel_req {
            // Stay in 'cancelling' until the run actually stops; only then finalize.
            match matched {
                Some(r) if r.status == "completed" => {
                    let _ = delete_run(st, r.run_id).await; // wipe the cancelled run + its logs now, not at retention
                    let conn = st.db.lock();
                    conn.execute("UPDATE builds SET state='cancelled', outcome='cancelled', finished_ts=?2, run_id=NULL WHERE id=?1", rusqlite::params![id, now_ts]).ok();
                    log_event(&conn, "cancelled", Some(id), None, None, "run stopped + deleted", None);
                }
                Some(r) => {
                    let _ = cancel_run(st, r.run_id).await; // run still active — (re)request cancellation
                    // Backstop: force-finish if it won't stop within the build timeout, so it
                    // can't pin a concurrency slot indefinitely.
                    if now_ts - dispatched_ts > lim.build_timeout {
                        let _ = delete_run(st, r.run_id).await;
                        let conn = st.db.lock();
                        conn.execute("UPDATE builds SET state='cancelled', outcome='cancelled', finished_ts=?2, run_id=NULL WHERE id=?1", rusqlite::params![id, now_ts]).ok();
                        log_event(&conn, "cancelled", Some(id), None, None, "force-cancelled at timeout", None);
                    }
                }
                None => {
                    let conn = st.db.lock();
                    conn.execute("UPDATE builds SET state='cancelled', outcome='cancelled', finished_ts=?2 WHERE id=?1", rusqlite::params![id, now_ts]).ok();
                    log_event(&conn, "cancelled", Some(id), None, None, "cancelled (run not found)", None);
                }
            }
            continue;
        }

        match matched {
            Some(r) => {
                if run_id_opt.is_none() {
                    let conn = st.db.lock();
                    conn.execute("UPDATE builds SET run_id=?2 WHERE id=?1", rusqlite::params![id, r.run_id]).ok();
                }
                if r.status == "completed" {
                    let new_state = match r.conclusion.as_deref() {
                        Some("success") => "done",
                        Some("cancelled") => "cancelled",
                        _ => "failed",
                    };
                    let conn = st.db.lock();
                    // Guard on state='running' so overlapping ticks can't double-apply the
                    // transition (double-counting total_done + duplicating GitHub cleanup).
                    let changed = conn.execute("UPDATE builds SET state=?2, outcome=?2, finished_ts=?3 WHERE id=?1 AND state='running'", rusqlite::params![id, new_state, now_ts]).unwrap_or(0);
                    if changed == 1 {
                        // All-time count of successful builds (in settings; survives the reaper +
                        // clear-logs + clear-builds, which only touch builds/events).
                        if new_state == "done" {
                            conn.execute("INSERT INTO settings(key,value) VALUES('total_done','1') ON CONFLICT(key) DO UPDATE SET value=CAST(value AS INTEGER)+1", []).ok();
                        }
                        log_event(&conn, new_state, Some(id), None, None, &format!("run {} {}", r.run_id, r.conclusion.as_deref().unwrap_or("?")), None);
                    }
                } else if now_ts - dispatched_ts > lim.build_timeout {
                    // Run is still listed but hasn't completed within the timeout: cancel it and
                    // fail the build (don't hold the DB lock across the async cancel_run).
                    let _ = cancel_run(st, r.run_id).await;
                    let conn = st.db.lock();
                    conn.execute("UPDATE builds SET state='failed', outcome='failed', finished_ts=?2 WHERE id=?1", rusqlite::params![id, now_ts]).ok();
                    log_event(&conn, "failed", Some(id), None, None, "timed out (run still running)", None);
                }
            }
            None => {
                if now_ts - dispatched_ts > lim.build_timeout {
                    let conn = st.db.lock();
                    conn.execute("UPDATE builds SET state='failed', outcome='failed', finished_ts=?2 WHERE id=?1", rusqlite::params![id, now_ts]).ok();
                    log_event(&conn, "failed", Some(id), None, None, "timed out / run not found", None);
                }
            }
        }
    }

    // 4) Dispatch from the queue into free slots.
    for (id, defconfig, commit, git_ref, options) in &to_dispatch {
        let still_queued: bool = {
            let conn = st.db.lock();
            conn.query_row("SELECT 1 FROM builds WHERE id=?1 AND state='queued'", [id], |_| Ok(())).optional().ok().flatten().is_some()
        };
        if !still_queued {
            continue;
        }
        match dispatch_build(st, id, defconfig, commit.as_deref(), git_ref.as_deref(), options).await {
            Ok(()) => {
                let conn = st.db.lock();
                conn.execute("UPDATE builds SET state='running', dispatched_ts=?2 WHERE id=?1", rusqlite::params![id, now()]).ok();
                log_event(&conn, "dispatched", Some(id), None, None, defconfig, None);
            }
            Err(e) => {
                let conn = st.db.lock();
                conn.execute("UPDATE builds SET attempts=attempts+1 WHERE id=?1", [id]).ok();
                let attempts: i64 = conn.query_row("SELECT attempts FROM builds WHERE id=?1", [id], |r| r.get(0)).unwrap_or(0);
                if attempts >= 3 {
                    conn.execute("UPDATE builds SET state='failed', outcome='failed', finished_ts=?2 WHERE id=?1", rusqlite::params![id, now()]).ok();
                    log_event(&conn, "failed", Some(id), None, None, "dispatch failed 3x", None);
                }
                tracing::warn!("dispatch failed for {id} (attempt {attempts}): {e}");
            }
        }
    }

    // 5) Reap finished builds past their retention window.
    let reap: Vec<(String, String, Option<i64>, i64)> = {
        let conn = st.db.lock();
        let mut stmt = conn.prepare("SELECT id, state, run_id, finished_ts FROM builds WHERE state IN ('done','failed','cancelled') AND finished_ts IS NOT NULL")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, i64>(3)?)))?
            .filter_map(|x| x.ok())
            .collect::<Vec<_>>();
        rows
    };
    for (id, state, run_id, finished_ts) in reap {
        let age = now_ts - finished_ts;
        // A failed build holds its Actions run (and so its logs) for the longer window, so an
        // admin can still open the run from the panel and see what broke. done and cancelled
        // reap on the short one: a cancelled build's run was already deleted by the cancel path.
        let expired = if state == "failed" { age > lim.failed_retention } else { age > lim.retention };
        if !expired {
            continue;
        }
        // Only mark expired once GitHub cleanup actually succeeded, so a transient
        // failure is retried next tick instead of orphaning the asset/run.
        let asset_ok = if state == "done" { delete_release_assets(st, &id).await.is_ok() } else { true };
        let run_ok = match run_id {
            Some(rid) => delete_run(st, rid).await.is_ok(),
            None => true,
        };
        if asset_ok && run_ok {
            let conn = st.db.lock();
            conn.execute("UPDATE builds SET state='expired' WHERE id=?1", [&id]).ok();
            log_event(&conn, "expired", Some(&id), None, None, &format!("reaped {state}: asset+run removed"), None);
        } else {
            tracing::warn!("reap of {id} incomplete (asset_ok={asset_ok} run_ok={run_ok}); will retry");
        }
    }

    // 6) Prune to keep the DB bounded: long-expired build rows + old audit events.
    {
        let conn = st.db.lock();
        let _ = conn.execute("DELETE FROM builds WHERE state='expired' AND finished_ts < ?1", [now_ts - EXPIRED_BUILD_TTL_SECS]);
        let _ = conn.execute("DELETE FROM events WHERE ts < ?1", [now_ts - EVENT_TTL_SECS]);
    }

    Ok(())
}

/// Newest 50 dispatch runs. Failed runs linger here for FAILED_RETENTION_SECS, so the
/// list can in principle overflow, but do NOT raise this to 100: each run object is ~13 KB
/// of JSON we mostly discard. The Worker twin shares this ceiling and parses it against a
/// 10 ms CPU budget, so the two stay identical rather than diverging on page size.
/// Overflow needs ~34 failures inside one 8h window.
async fn fetch_runs(st: &AppState) -> anyhow::Result<Vec<RunRow>> {
    let url = format!(
        "https://api.github.com/repos/{}/actions/runs?per_page=50&event=repository_dispatch",
        st.cfg.github_repo
    );
    let v: serde_json::Value = gh(st.http.get(&url).bearer_auth(github_token(st).await)).send().await?.json().await?;
    let mut out = vec![];
    if let Some(arr) = v["workflow_runs"].as_array() {
        for r in arr {
            out.push(RunRow {
                run_id: r["id"].as_i64().unwrap_or(0),
                name: r["name"].as_str().or_else(|| r["display_title"].as_str()).unwrap_or("").to_string(),
                status: r["status"].as_str().unwrap_or("").to_string(),
                conclusion: r["conclusion"].as_str().map(|s| s.to_string()),
            });
        }
    }
    Ok(out)
}

/// Current GitHub token: a minted + cached App installation token (App mode),
/// else the static GITHUB_TOKEN.
async fn github_token(st: &AppState) -> String {
    if st.cfg.app_mode {
        {
            let c = st.installation_token.lock();
            if let Some(t) = &c.0 {
                if now() < c.1 {
                    return t.clone();
                }
            }
        }
        match mint_installation_token(st).await {
            Ok((tok, exp)) => {
                *st.installation_token.lock() = (Some(tok.clone()), exp);
                return tok;
            }
            Err(e) => tracing::error!("GitHub App token mint failed: {e}"),
        }
    }
    st.cfg.github_token.clone().unwrap_or_default()
}

/// Mint a ~1h GitHub App installation token (RS256 JWT → installation access token).
async fn mint_installation_token(st: &AppState) -> anyhow::Result<(String, i64)> {
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
    let app_id = st.cfg.github_app_id.as_deref().ok_or_else(|| anyhow::anyhow!("no app id"))?;
    let inst = st.cfg.github_app_installation_id.as_deref().ok_or_else(|| anyhow::anyhow!("no installation id"))?;
    let pem = st.cfg.github_app_key.as_deref().ok_or_else(|| anyhow::anyhow!("no app key"))?;

    #[derive(serde::Serialize)]
    struct Claims {
        iat: i64,
        exp: i64,
        iss: String,
    }
    let nowt = now();
    let claims = Claims { iat: nowt - 60, exp: nowt + 540, iss: app_id.to_string() };
    let jwt = encode(&Header::new(Algorithm::RS256), &claims, &EncodingKey::from_rsa_pem(pem)?)?;

    let url = format!("https://api.github.com/app/installations/{inst}/access_tokens");
    let resp = gh(st.http.post(&url).bearer_auth(&jwt)).send().await?;
    if !resp.status().is_success() {
        let code = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("installation token {code}: {body}");
    }
    let v: serde_json::Value = resp.json().await?;
    let token = v["token"].as_str().ok_or_else(|| anyhow::anyhow!("no token in response"))?.to_string();
    Ok((token, nowt + TOKEN_REFRESH_SECS)) // ~1h tokens; refresh before expiry
}

/// Latest published release tag (e.g. "v1.2.0"), cached ~10 min; None if no release yet.
async fn check_latest_release(st: &AppState) -> Option<String> {
    {
        let c = st.latest_release.lock();
        if now() - c.1 < RELEASE_CACHE_SECS {
            return c.0.clone();
        }
    }
    let url = format!("https://api.github.com/repos/{}/releases/latest", st.cfg.github_repo);
    let tag = match gh(st.http.get(&url).bearer_auth(github_token(st).await)).send().await {
        Ok(r) if r.status().is_success() => {
            r.json::<serde_json::Value>().await.ok().and_then(|v| v["tag_name"].as_str().map(str::to_string))
        }
        _ => None,
    };
    *st.latest_release.lock() = (tag.clone(), now());
    tag
}

async fn dispatch_build(st: &AppState, build_id: &str, defconfig: &str, commit: Option<&str>, git_ref: Option<&str>, options: &str) -> anyhow::Result<()> {
    let url = format!("https://api.github.com/repos/{}/dispatches", st.cfg.github_repo);
    let mut cp = serde_json::Map::new();
    cp.insert("build_id".into(), json!(build_id));
    cp.insert("defconfig".into(), json!(defconfig));
    // Canonical option ids + the config lines they expand to, comma-joined so the
    // workflow can inject them into a local.fragment without any JSON parsing. Only
    // allowlisted ids are ever here (normalized at request time), and the workflow
    // re-validates both strings' shapes before touching a file.
    if !options.is_empty() {
        cp.insert("options".into(), json!(options));
        cp.insert("option_defs".into(), json!(build_option_defs(options)));
    }
    if let Some(c) = commit {
        cp.insert("commit".into(), json!(c));
    }
    // Branch name rides along so CI can pick the matching upstream ccache channel and name
    // the build branch; the workflow re-validates its shape before it reaches a command line.
    //
    // Shape-checked here, NOT re-checked against the enabled set. A queued build carries the
    // branch it was created for, and an admin who removes that branch between queue and
    // dispatch must not silently turn it into a build of a different one: the commit is
    // already pinned, so coercing the name would only mislabel what CI actually builds.
    let cp_ref = git_ref.filter(|r| valid_ref_name(r)).unwrap_or(REF_FALLBACK[0]);
    cp.insert("ref".into(), json!(cp_ref));
    let payload = json!({ "event_type": "web-build", "client_payload": cp });
    let resp = gh(st.http.post(&url).bearer_auth(github_token(st).await)).json(&payload).send().await?;
    if resp.status().is_success() {
        Ok(())
    } else {
        let code = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("dispatch {code}: {body}")
    }
}

async fn cancel_run(st: &AppState, run_id: i64) -> anyhow::Result<()> {
    let url = format!("https://api.github.com/repos/{}/actions/runs/{}/cancel", st.cfg.github_repo, run_id);
    let _ = gh(st.http.post(&url).bearer_auth(github_token(st).await)).send().await;
    Ok(())
}

async fn delete_run(st: &AppState, run_id: i64) -> anyhow::Result<()> {
    let url = format!("https://api.github.com/repos/{}/actions/runs/{}", st.cfg.github_repo, run_id);
    let resp = gh(st.http.delete(&url).bearer_auth(github_token(st).await)).send().await?;
    // 204 on success; 404 = already gone — both are fine.
    if resp.status().is_success() || resp.status() == reqwest::StatusCode::NOT_FOUND {
        Ok(())
    } else {
        anyhow::bail!("delete run {run_id}: {}", resp.status())
    }
}

async fn delete_release_assets(st: &AppState, build_id: &str) -> anyhow::Result<()> {
    let url = format!("https://api.github.com/repos/{}/releases/tags/{}", st.cfg.github_repo, st.cfg.rolling_tag);
    let resp = gh(st.http.get(&url).bearer_auth(github_token(st).await)).send().await?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(()); // no rolling release yet → nothing to delete
    }
    let v: serde_json::Value = resp.error_for_status()?.json().await?;
    let targets = [format!("{build_id}.bin"), format!("{build_id}.bin.sha256sum")];
    let mut all_ok = true;
    if let Some(assets) = v["assets"].as_array() {
        for a in assets {
            if let (Some(name), Some(aid)) = (a["name"].as_str(), a["id"].as_i64()) {
                if targets.iter().any(|t| t == name) {
                    let durl = format!("https://api.github.com/repos/{}/releases/assets/{}", st.cfg.github_repo, aid);
                    let ok = match gh(st.http.delete(&durl).bearer_auth(github_token(st).await)).send().await {
                        Ok(r) => r.status().is_success() || r.status() == reqwest::StatusCode::NOT_FOUND,
                        Err(_) => false,
                    };
                    all_ok &= ok;
                }
            }
        }
    }
    if all_ok {
        Ok(())
    } else {
        anyhow::bail!("some asset deletes failed for {build_id}")
    }
}

#[cfg(test)]
mod pbkdf2_tests {
    use super::*;
    // A hash written before the work-factor raise (100k) must still verify after it, or
    // every existing admin is locked out. verify_password reads the count from the hash,
    // so this must hold regardless of the current PBKDF2_ITERS.
    #[test]
    fn old_hashes_still_verify_and_upgrade() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        // Forge a 100k-iteration hash for "hunter2hunter2" exactly as the old code would.
        let salt = [7u8; 16];
        let old = format!("100000.{}.{}", STANDARD.encode(salt),
            STANDARD.encode(pbkdf2_sha256(b"hunter2hunter2", &salt, 100_000)));
        assert!(verify_password("hunter2hunter2", &old), "old 100k hash must still verify");
        assert!(!verify_password("wrong-password", &old), "wrong password must fail");
        assert_eq!(hash_iters(&old), 100_000);
        assert!(hash_iters(&old) < PBKDF2_ITERS, "old hash is below current -> would upgrade");

        // A freshly written hash carries the current count and verifies.
        let fresh = hash_password("hunter2hunter2");
        assert_eq!(hash_iters(&fresh), PBKDF2_ITERS, "new hash uses the raised count");
        assert!(verify_password("hunter2hunter2", &fresh));
        assert!(hash_iters(&fresh) >= PBKDF2_ITERS, "fresh hash needs no upgrade");

        // The timing dummy must carry the current count too (enumeration guard).
        assert_eq!(hash_iters(DUMMY_PW_HASH), PBKDF2_ITERS, "dummy must track PBKDF2_ITERS");
        assert!(!verify_password("anything", DUMMY_PW_HASH), "dummy never matches");
    }
}

#[cfg(test)]
mod branch_tests {
    use super::*;

    /// The exact case list the Worker's validRefName is checked against, so the two
    /// implementations are known to accept and reject the same names. A branch either
    /// backend would take but the other would not is a build that succeeds on one and
    /// 400s on the other, from the same admin click.
    #[test]
    fn ref_name_matches_the_worker() {
        for s in [
            "master", "ciao", "stable", "unstable", "piuma", "figata",
            "piuma-fixed-partitions", "feature/secureboop", "fix/shell-injection-send2",
            "v1.2.3", "a",
        ] {
            assert!(valid_ref_name(s), "should accept {s:?}");
        }
        for s in [
            "", "-rf", "--upload-pack=x", "/master", "master/", "a..b", "ref@{0}", "a//b",
            "master.lock", "feature/x.lock", "with space", "semi;rm -rf /", "$(id)",
            "back\\slash", "tab\there", "über", "master.",
        ] {
            assert!(!valid_ref_name(s), "should reject {s:?}");
        }
        assert!(valid_ref_name(&"x".repeat(100)));
        assert!(!valid_ref_name(&"x".repeat(101)));
    }

    fn cfg_from(row: Option<&str>) -> RefConfig {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT)", []).unwrap();
        if let Some(v) = row {
            set_setting(&conn, "branches", v);
        }
        ref_config(&conn)
    }

    /// Same table the Worker's refConfig is checked against.
    #[test]
    fn config_falls_back_and_normalises_like_the_worker() {
        let fb: Vec<String> = REF_FALLBACK.iter().map(|s| (*s).to_string()).collect();
        for (name, row) in [
            ("unset row", None),
            ("empty string", Some("")),
            ("garbage json", Some("{not json")),
            ("empty enabled", Some(r#"{"enabled":[],"default":"x"}"#)),
            ("all-invalid", Some(r#"{"enabled":["-rf","a b"],"default":"-rf"}"#)),
        ] {
            let rc = cfg_from(row);
            assert_eq!(rc.enabled, fb, "{name} should fall back");
            assert_eq!(rc.default_ref, "master", "{name} default");
        }

        let rc = cfg_from(Some(r#"{"enabled":["master","unstable"],"default":"unstable"}"#));
        assert_eq!(rc.enabled, ["master", "unstable"]);
        assert_eq!(rc.default_ref, "unstable");

        // A default outside the enabled set, or missing entirely, becomes the first entry.
        assert_eq!(cfg_from(Some(r#"{"enabled":["piuma","master"],"default":"ciao"}"#)).default_ref, "piuma");
        assert_eq!(cfg_from(Some(r#"{"enabled":["stable","master"]}"#)).default_ref, "stable");

        // Unusable names are dropped, duplicates collapse, order is preserved.
        let rc = cfg_from(Some(r#"{"enabled":["master","a b","feature/x","master"],"default":"master"}"#));
        assert_eq!(rc.enabled, ["master", "feature/x"]);

        // Over the cap, trimmed rather than refused.
        let many: Vec<String> = (0..30).map(|i| format!("b{i}")).collect();
        let rc = cfg_from(Some(&json!({ "enabled": many, "default": "b0" }).to_string()));
        assert_eq!(rc.enabled.len(), MAX_REFS);

        // norm(): an enabled ref survives, anything else becomes the default.
        let rc = RefConfig { enabled: vec!["master".into(), "piuma".into()], default_ref: "piuma".into() };
        assert_eq!(rc.norm("master"), "master");
        assert_eq!(rc.norm("piuma"), "piuma");
        for req in ["ciao", "", "../etc"] {
            assert_eq!(rc.norm(req), "piuma", "{req:?} should coerce to the default");
        }
    }
}

#[cfg(test)]
mod geoip_tests {
    use super::*;
    // Real-database check of the maxminddb API usage, run only when GEOIP_TEST_DB points
    // at MaxMind's published test fixture (GeoIP2-Country-Test.mmdb), whose documented
    // content maps 81.2.69.0/24 to GB. Guards the 0.24 -> 0.27 lookup/decode migration.
    #[test]
    fn country_lookup_against_fixture() {
        let Some(path) = std::env::var("GEOIP_TEST_DB").ok().filter(|s| !s.is_empty()) else { return };
        let reader = maxminddb::Reader::open_readfile(&path).expect("open test mmdb");
        assert_eq!(mmdb_country(&reader, "81.2.69.142".parse().unwrap()).as_deref(), Some("GB"));
        // An address the fixture does not cover resolves to None, not an error.
        assert_eq!(mmdb_country(&reader, "10.0.0.1".parse().unwrap()), None);
    }
}

#[cfg(test)]
mod totp_seal_tests {
    use super::*;
    fn cfg_with_key(key: Option<Vec<u8>>) -> Config {
        Config {
            github_token: None,
            github_app_id: None,
            github_app_installation_id: None,
            github_app_key: None,
            app_mode: false,
            github_repo: "x/y".into(),
            thingino_repo: "x/y".into(),
            rolling_tag: "t".into(),
            per_user_hourly: 2, per_ip_hourly: 3, global_hourly: 20,
            max_concurrent: 6, max_queue: 50,
            retention_secs: 1800, failed_retention_secs: 28800, build_timeout_secs: 5400,
            ip_header: None, admin_token: None, admin_totp_secret: None,
            totp_enc_key: key, update_marker: None,
        }
    }
    #[test]
    fn seal_open_round_trip_and_failure_modes() {
        let key = vec![9u8; 32];
        let cfg = cfg_with_key(Some(key.clone()));
        let nokey = cfg_with_key(None);
        let secret = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP";

        let sealed = seal_totp(&cfg, secret);
        assert!(sealed.starts_with("enc1."), "sealed format");
        assert_ne!(sealed, secret);
        assert_eq!(open_totp(&cfg, &sealed).as_deref(), Some(secret), "round trip");
        assert_ne!(seal_totp(&cfg, secret), sealed, "fresh iv per seal");

        // fail closed
        let wrong = cfg_with_key(Some(vec![7u8; 32]));
        assert_eq!(open_totp(&wrong, &sealed), None, "wrong key");
        assert_eq!(open_totp(&nokey, &sealed), None, "sealed without key");
        let tampered = format!("{}AAAA", &sealed[..sealed.len() - 4]);
        assert_eq!(open_totp(&cfg, &tampered), None, "tamper detected");

        // legacy plaintext passes through either way; empty is None
        assert_eq!(open_totp(&cfg, secret).as_deref(), Some(secret));
        assert_eq!(open_totp(&nokey, secret).as_deref(), Some(secret));
        assert_eq!(seal_totp(&nokey, secret), secret, "no key -> plaintext write");
        assert_eq!(open_totp(&cfg, ""), None);
    }
    // Cross-backend parity: a row the Worker sealed must open here with the same key.
    // (Format is enc1.<ivB64>.<ctB64>, AES-256-GCM; this fixture was produced by the
    // Worker-side test harness with key bytes all-9.)
    #[test]
    fn opens_worker_sealed_fixture() {
        let cfg = cfg_with_key(Some(vec![9u8; 32]));
        let fixture = std::env::var("WORKER_SEALED_FIXTURE").unwrap_or_default();
        if fixture.is_empty() { return; } // provided by the shell test driver
        assert_eq!(open_totp(&cfg, &fixture).as_deref(), Some("JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP"));
    }
}

#[cfg(test)]
mod build_option_tests {
    use super::*;

    #[test]
    fn normalize_sorts_dedupes_and_rejects_unknown() {
        assert_eq!(normalize_options(&[]).unwrap(), "");
        assert_eq!(normalize_options(&["netconsole".into()]).unwrap(), "netconsole");
        // canonical form is order-independent and deduped, so (defconfig, commit,
        // options) dedup hits regardless of what the client sent.
        assert_eq!(normalize_options(&["netconsole".into(), "netconsole".into()]).unwrap(), "netconsole");
        // empty ids (a trailing comma in a hand-written link) are ignored
        assert_eq!(normalize_options(&["netconsole".into(), "".into()]).unwrap(), "netconsole");
        // anything not on the allowlist is refused outright, with nothing echoed into
        // the error beyond the id itself (which the caller returns as a 400 body).
        assert!(normalize_options(&["BR2_SOMETHING_ELSE=y".into()]).is_err());
        assert!(normalize_options(&["netconsole; rm -rf /".into()]).is_err());
        assert!(normalize_options(&["NetConsole".into()]).is_err(), "ids are case-sensitive");
    }

    #[test]
    fn defs_expand_only_allowlisted_lines() {
        assert_eq!(build_option_defs(""), "");
        assert_eq!(build_option_defs("netconsole"), "BR2_PACKAGE_THINGINO_UBOOT_NETCONSOLE=y");
        // unknown ids contribute nothing (dispatch only ever passes normalized input)
        assert_eq!(build_option_defs("netconsole,nope"), "BR2_PACKAGE_THINGINO_UBOOT_NETCONSOLE=y");
    }

    /// The shared catalog (build-options.json) is data anyone can edit, so hold every
    /// entry to the shapes the rest of the pipeline relies on: ids as the UI's OPT_RE
    /// and the workflow's options check accept them, def lines as the workflow's
    /// `odef_re` (^BR2_[A-Z0-9_]+=[A-Za-z0-9._/+"]+$) accepts them, English text present.
    #[test]
    fn build_options_catalog_is_well_formed() {
        assert!(!BUILD_OPTIONS.is_empty());
        let mut seen = HashSet::new();
        for o in BUILD_OPTIONS.iter() {
            assert!(seen.insert(o.id.as_str()), "duplicate id: {}", o.id);
            assert!(
                !o.id.is_empty() && o.id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'),
                "bad id: {}",
                o.id
            );
            assert!(!o.defs.is_empty(), "{}: no defs", o.id);
            for line in &o.defs {
                let (sym, val) = line.split_once('=').unwrap_or_else(|| panic!("bad def line: {line}"));
                let sym_ok = sym
                    .strip_prefix("BR2_")
                    .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'));
                let val_ok = !val.is_empty() && val.bytes().all(|b| b.is_ascii_alphanumeric() || b"._/+\"".contains(&b));
                assert!(sym_ok && val_ok, "def line outside the workflow's accepted shape: {line}");
            }
            assert!(o.label.contains_key("en"), "{}: no English label", o.id);
            for (field, m) in [("desc", &o.desc), ("warn", &o.warn)] {
                assert!(m.is_empty() || m.contains_key("en"), "{}: {field} has translations but no English", o.id);
            }
        }
    }

    #[test]
    fn option_text_falls_back_lang_then_english() {
        let f: BTreeMap<String, String> = [("en", "Eng"), ("sk", "SK"), ("de", "DE")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(build_option_text(&f, "sk", "id"), "SK");
        assert_eq!(build_option_text(&f, "de", "id"), "DE");
        assert_eq!(build_option_text(&f, "ja", "id"), "Eng", "untranslated falls back to English");
        assert_eq!(build_option_text(&BTreeMap::new(), "sk", "id"), "id", "no fields at all -> fallback");
    }

    #[test]
    fn accept_lang_takes_the_highest_q_primary_tag() {
        let mut h = HeaderMap::new();
        h.insert(header::ACCEPT_LANGUAGE, "sk-SK,cs;q=0.8,en;q=0.5".parse().unwrap());
        assert_eq!(accept_lang(&h), "sk");
        let mut h = HeaderMap::new();
        h.insert(header::ACCEPT_LANGUAGE, "en-US".parse().unwrap());
        assert_eq!(accept_lang(&h), "en");
        // q=0 tags never send; '*' is not a language.
        let mut h = HeaderMap::new();
        h.insert(header::ACCEPT_LANGUAGE, "*;q=1.0,de;q=0.0,fr;q=0.7".parse().unwrap());
        assert_eq!(accept_lang(&h), "fr");
        // whitespace around the parameter separator must not lose the q-value or the tag
        let mut h = HeaderMap::new();
        h.insert(header::ACCEPT_LANGUAGE, "en;q=0.5, de ; q=0.8,fr; q=0.7".parse().unwrap());
        assert_eq!(accept_lang(&h), "de");
        let mut h = HeaderMap::new();
        h.insert(header::ACCEPT_LANGUAGE, "de; q=0.8, en;q=0.9".parse().unwrap());
        assert_eq!(accept_lang(&h), "en");
        let h = HeaderMap::new();
        assert_eq!(accept_lang(&h), "");
    }
}
