//! Web management UI (see `docs/web-ui-plan.md`): HTTPS on `--web-bind`,
//! password login, Home / Applications / PIN / Configuration / Logs.
//!
//! Access rules, in order: the client address must be loopback or inside a
//! `--web-allow` network; every `/api/*` call except `/api/login` needs a
//! session cookie; every non-GET call needs the `X-CellWarp: 1` header (a
//! cross-site form cannot set it), on top of `SameSite=Strict` cookies.

pub mod apps_edit;
pub mod auth;
pub mod hostenv;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use cellwarp_protocol::control::{AppRunState, AppStatus};
use serde_json::{json, Value};
use tracing::{info, warn};

use crate::apps::CatalogSource;
use crate::logbuf::LogRing;
use crate::pairing_host::PairingRegistry;
use crate::session_mgr::SessionManager;
use auth::{Auth, Cidr, LoginOutcome};

const INDEX_HTML: &str = include_str!("ui/index.html");

/// Web UI settings.
pub struct WebConfig {
    pub bind: SocketAddr,
    pub allow: Vec<Cidr>,
    pub data_dir: PathBuf,
    pub apps_path: PathBuf,
    pub host_env: PathBuf,
}

pub struct WebState {
    sessions: Arc<SessionManager>,
    pairing: Arc<PairingRegistry>,
    catalog: Arc<CatalogSource>,
    apps_path: PathBuf,
    host_env: PathBuf,
    logs: LogRing,
    auth: Auth,
    nexus_pre_launch: PathBuf,
}

/// Serve the web UI until the task is dropped.
pub async fn serve(
    cfg: WebConfig,
    sessions: Arc<SessionManager>,
    pairing: Arc<PairingRegistry>,
    catalog: Arc<CatalogSource>,
    logs: LogRing,
) -> Result<()> {
    let (cert_pem, key_pem, fingerprint) = auth::ensure_web_cert(&cfg.data_dir)?;
    if let Some(note) = auth::ensure_password(&cfg.data_dir)? {
        warn!(
            file = %note.display(),
            "web UI password generated on first run; read it from this file, or set your own with `cellwarp-host web-password`"
        );
    }
    let cert = rustls::pki_types::CertificateDer::from(pem::parse(&cert_pem)?.into_contents());
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        pem::parse(&key_pem)?.into_contents(),
    ));
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .context("web TLS config")?;
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let tls = axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(tls));

    let nexus_pre_launch = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/close-desktop-nexus.sh");
    let nexus_pre_launch = std::fs::canonicalize(&nexus_pre_launch).unwrap_or(nexus_pre_launch);
    let state = Arc::new(WebState {
        sessions,
        pairing,
        catalog,
        apps_path: cfg.apps_path,
        host_env: cfg.host_env,
        logs,
        auth: Auth::new(&cfg.data_dir, cfg.allow.clone()),
        nexus_pre_launch,
    });

    info!(
        url = %format!("https://{}", cfg.bind),
        allow = ?cfg.allow,
        cert_sha256 = %fingerprint,
        "web UI listening (self-signed certificate: compare this fingerprint when the browser warns)"
    );
    axum_server::bind_rustls(cfg.bind, tls)
        .serve(router(state).into_make_service_with_connect_info::<SocketAddr>())
        .await
        .context("web UI server")?;
    Ok(())
}

fn router(state: Arc<WebState>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/me", get(me))
        .route("/api/status", get(status))
        .route("/api/session/stop-app", post(stop_app))
        .route("/api/session/end", post(end_session))
        .route("/api/apps", get(list_apps).post(add_app))
        .route("/api/apps/{id}", put(update_app).delete(delete_app))
        .route("/api/apps/{id}/launch", post(launch_app))
        .route("/api/apps/{id}/cover", get(get_cover).put(put_cover))
        .route("/api/import/steam", get(steam_list).post(steam_import))
        .route("/api/pairing", get(pairing_list))
        .route("/api/pairing/enabled", put(pairing_enabled))
        .route("/api/pairing/{id}/accept", post(pairing_accept))
        .route("/api/pairing/{id}/reject", post(pairing_reject))
        .route("/api/devices", get(devices))
        .route("/api/devices/{fp}", delete(unpair))
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/restart", post(restart))
        .route("/api/logs", get(logs))
        .layer(DefaultBodyLimit::max(5 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

// ------------------------------------------------------------------ plumbing

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self(StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}

type ApiResult = Result<Json<Value>, ApiError>;

fn err(code: StatusCode, msg: impl Into<String>) -> ApiError {
    ApiError(code, msg.into())
}

fn session_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|kv| kv.trim().strip_prefix("cw_session=").map(str::to_string))
}

async fn guard(
    State(st): State<Arc<WebState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    if !st.auth.ip_allowed(addr.ip()) {
        return (StatusCode::FORBIDDEN, "not allowed from this network").into_response();
    }
    let path = req.uri().path().to_string();
    let is_api = path.starts_with("/api/");
    if req.method() != Method::GET
        && req.headers().get("x-cellwarp").and_then(|v| v.to_str().ok()) != Some("1")
    {
        return err(StatusCode::FORBIDDEN, "missing X-CellWarp header").into_response();
    }
    if is_api && path != "/api/login" {
        let ok = session_token(req.headers()).is_some_and(|t| st.auth.check(&t));
        if !ok {
            return err(StatusCode::UNAUTHORIZED, "log in first").into_response();
        }
    }
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; img-src 'self' blob: data:; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; frame-ancestors 'none'",
        ),
    );
    if is_api && !h.contains_key(header::CACHE_CONTROL) {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    resp
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

fn app_json(st: &WebState, a: &AppStatus) -> Value {
    let name = st.catalog.current().get(&a.app_id).map(|d| d.name.clone()).unwrap_or_default();
    json!({
        "app_id": a.app_id,
        "name": name,
        "state": match a.state {
            AppRunState::Idle => "idle",
            AppRunState::Running => "running",
            AppRunState::Exited => "exited",
            AppRunState::Failed => "failed",
        },
        "pid": a.pid,
        "exit_code": a.exit_code,
        "message": a.message,
    })
}

fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname").map(|h| h.trim().to_string()).unwrap_or_default()
}

// ------------------------------------------------------------------ handlers

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

#[derive(serde::Deserialize)]
struct LoginBody {
    password: String,
}

async fn login(
    State(st): State<Arc<WebState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<LoginBody>,
) -> Response {
    let st2 = st.clone();
    let ip = addr.ip();
    let outcome = tokio::task::spawn_blocking(move || st2.auth.login(ip, &body.password)).await;
    match outcome {
        Ok(LoginOutcome::Ok(token)) => {
            info!(%ip, "web UI login");
            let cookie = format!("cw_session={token}; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=2592000");
            ([(header::SET_COOKIE, cookie)], Json(json!({ "ok": true }))).into_response()
        }
        Ok(LoginOutcome::Wrong) => {
            warn!(%ip, "web UI login failed");
            err(StatusCode::UNAUTHORIZED, "Wrong password.").into_response()
        }
        Ok(LoginOutcome::Throttled) => {
            err(StatusCode::TOO_MANY_REQUESTS, "Too many attempts. Wait five minutes.").into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn logout(State(st): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    if let Some(t) = session_token(&headers) {
        st.auth.logout(&t);
    }
    (
        [(header::SET_COOKIE, "cw_session=; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=0")],
        Json(json!({ "ok": true })),
    )
        .into_response()
}

async fn me() -> ApiResult {
    Ok(Json(json!({ "host": hostname(), "version": env!("CARGO_PKG_VERSION") })))
}

async fn status(State(st): State<Arc<WebState>>) -> ApiResult {
    let s = st.sessions.clone();
    let ms = blocking(move || s.status()).await?;
    Ok(Json(json!({
        "session": {
            "active": ms.active,
            "attached": ms.attached,
            "peer": ms.peer.map(|p| p.to_string()),
            "detached_for_s": ms.detached_for.map(|d| d.as_secs()),
            "uptime_s": ms.uptime.map(|d| d.as_secs()),
            "linger_s": st.sessions.linger_secs(),
        },
        "app": app_json(&st, &ms.app),
        "stats": ms.stats,
        "pending": st.pairing.list().len(),
    })))
}

async fn stop_app(State(st): State<Arc<WebState>>) -> ApiResult {
    let s = st.sessions.clone();
    match blocking(move || s.stop_app()).await? {
        Some(a) => Ok(Json(json!({ "app": app_json(&st, &a) }))),
        None => Err(err(StatusCode::CONFLICT, "There is no session.")),
    }
}

async fn end_session(State(st): State<Arc<WebState>>) -> ApiResult {
    let s = st.sessions.clone();
    blocking(move || {
        s.close_attached(cellwarp_protocol::control::CLOSE_SESSION_ENDED, b"session ended from the web UI");
        s.end_session();
    })
    .await?;
    Ok(Json(json!({ "ok": true })))
}

async fn list_apps(State(st): State<Arc<WebState>>) -> ApiResult {
    let cat = st.catalog.current();
    let s = st.sessions.clone();
    let running = blocking(move || s.status().app).await?;
    let apps: Vec<Value> = cat
        .apps()
        .iter()
        .map(|a| {
            json!({
                "id": a.id,
                "name": a.name,
                "command": a.command,
                "pre_launch": a.pre_launch,
                "cwd": a.cwd,
                "cover_etag": cat.cover(&a.id).map(|c| format!("{:x}", c.etag)),
                "running": running.state == AppRunState::Running && running.app_id == a.id,
            })
        })
        .collect();
    Ok(Json(json!({ "apps": apps, "file": st.apps_path.display().to_string() })))
}

async fn add_app(State(st): State<Arc<WebState>>, Json(f): Json<apps_edit::AppFields>) -> ApiResult {
    let id = apps_edit::add(&st.apps_path, &f)?;
    Ok(Json(json!({ "id": id })))
}

async fn update_app(
    State(st): State<Arc<WebState>>,
    Path(id): Path<String>,
    Json(f): Json<apps_edit::AppFields>,
) -> ApiResult {
    apps_edit::update(&st.apps_path, &id, &f)?;
    Ok(Json(json!({ "ok": true })))
}

async fn delete_app(State(st): State<Arc<WebState>>, Path(id): Path<String>) -> ApiResult {
    apps_edit::delete(&st.apps_path, &id)?;
    Ok(Json(json!({ "ok": true })))
}

async fn launch_app(State(st): State<Arc<WebState>>, Path(id): Path<String>) -> ApiResult {
    let s = st.sessions.clone();
    match blocking(move || s.launch_app(&id)).await? {
        None => Err(err(
            StatusCode::CONFLICT,
            "No device is connected, so there is no session to start it in.",
        )),
        Some(a) if a.state == AppRunState::Failed => Err(err(StatusCode::CONFLICT, a.message)),
        Some(a) => Ok(Json(json!({ "app": app_json(&st, &a) }))),
    }
}

async fn get_cover(State(st): State<Arc<WebState>>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    let cat = st.catalog.current();
    let Some(cover) = cat.cover(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let etag = format!("\"{:x}\"", cover.etag);
    if headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some(etag.as_str()) {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    let ct = match cover.format {
        cellwarp_protocol::control::ImageFormat::Png => "image/png",
        cellwarp_protocol::control::ImageFormat::Webp => "image/webp",
        _ => "image/jpeg",
    };
    (
        [
            (header::CONTENT_TYPE, ct.to_string()),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, "private, no-cache".to_string()),
        ],
        cover.bytes.as_ref().clone(),
    )
        .into_response()
}

async fn put_cover(State(st): State<Arc<WebState>>, Path(id): Path<String>, body: Bytes) -> ApiResult {
    apps_edit::set_cover(&st.apps_path, &id, &body)?;
    Ok(Json(json!({ "ok": true })))
}

async fn steam_list(State(st): State<Arc<WebState>>) -> ApiResult {
    let cat = st.catalog.current();
    let list = blocking(move || apps_edit::steam_shortcuts(&cat)).await??;
    Ok(Json(json!({ "shortcuts": list })))
}

#[derive(serde::Deserialize)]
struct ImportBody {
    names: Vec<String>,
}

async fn steam_import(State(st): State<Arc<WebState>>, Json(body): Json<ImportBody>) -> ApiResult {
    let cat = st.catalog.current();
    let path = st.apps_path.clone();
    let pre = st.nexus_pre_launch.clone();
    let n = blocking(move || apps_edit::import(&path, &cat, &body.names, &pre)).await??;
    Ok(Json(json!({ "imported": n })))
}

async fn pairing_list(State(st): State<Arc<WebState>>) -> ApiResult {
    let pending: Vec<Value> = st
        .pairing
        .list()
        .into_iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.client_name,
                "peer": p.peer.ip().to_string(),
                "age_s": p.age.as_secs(),
                "fingerprint": p.fingerprint.to_string(),
            })
        })
        .collect();
    Ok(Json(json!({ "enabled": st.pairing.store().trust().allow_unpaired(), "pending": pending })))
}

#[derive(serde::Deserialize)]
struct EnabledBody {
    enabled: bool,
}

async fn pairing_enabled(State(st): State<Arc<WebState>>, Json(b): Json<EnabledBody>) -> ApiResult {
    st.pairing.store().trust().set_allow_unpaired(b.enabled);
    if st.host_env.exists() {
        let mut up = BTreeMap::new();
        up.insert("pairing".to_string(), if b.enabled { "on" } else { "off" }.to_string());
        hostenv::write(&st.host_env, &up)?;
    }
    Ok(Json(json!({ "enabled": b.enabled })))
}

#[derive(serde::Deserialize)]
struct PinBody {
    pin: String,
}

async fn pairing_accept(State(st): State<Arc<WebState>>, Path(id): Path<u32>, Json(b): Json<PinBody>) -> ApiResult {
    match st.pairing.accept(id, &b.pin).await {
        Ok(name) => Ok(Json(json!({ "name": name }))),
        Err(e) => Err(err(StatusCode::BAD_REQUEST, e)),
    }
}

async fn pairing_reject(State(st): State<Arc<WebState>>, Path(id): Path<u32>) -> ApiResult {
    if st.pairing.reject(id) {
        Ok(Json(json!({ "ok": true })))
    } else {
        Err(err(StatusCode::NOT_FOUND, "That request is gone."))
    }
}

async fn devices(State(st): State<Arc<WebState>>) -> ApiResult {
    let store = st.pairing.store();
    let list: Vec<Value> = store
        .list()
        .into_iter()
        .map(|c| {
            json!({
                "fingerprint": c.fingerprint,
                "name": c.name,
                "paired_at": c.paired_at,
                "last_seen": store.last_seen(&c.fingerprint),
            })
        })
        .collect();
    Ok(Json(json!({ "devices": list })))
}

async fn unpair(State(st): State<Arc<WebState>>, Path(fp): Path<String>) -> ApiResult {
    let removed = st.pairing.store().remove(&fp)?;
    warn!(name = %removed.name, "device unpaired from the web UI");
    Ok(Json(json!({ "name": removed.name })))
}

fn under_systemd() -> bool {
    std::env::var_os("INVOCATION_ID").is_some()
}

async fn get_config(State(st): State<Arc<WebState>>) -> ApiResult {
    Ok(Json(json!({
        "values": hostenv::read(&st.host_env),
        "file": st.host_env.display().to_string(),
        "managed": st.host_env.exists(),
        "systemd": under_systemd(),
    })))
}

async fn put_config(State(st): State<Arc<WebState>>, Json(values): Json<BTreeMap<String, String>>) -> ApiResult {
    hostenv::write(&st.host_env, &values)?;
    if let Some(p) = values.get("pairing") {
        st.pairing.store().trust().set_allow_unpaired(p == "on");
    }
    Ok(Json(json!({ "ok": true, "restart_required": true })))
}

async fn restart() -> ApiResult {
    if !under_systemd() {
        return Err(err(
            StatusCode::CONFLICT,
            "CellWarp is not running as the systemd service, so restart it yourself.",
        ));
    }
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(400));
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "restart", "cellwarp-host"])
            .spawn();
    });
    Ok(Json(json!({ "ok": true })))
}

#[derive(serde::Deserialize)]
struct LogQuery {
    level: Option<String>,
    limit: Option<usize>,
}

async fn logs(State(st): State<Arc<WebState>>, Query(q): Query<LogQuery>) -> ApiResult {
    let level = q.level.filter(|l| l != "ALL");
    let lines = st.logs.lines(level.as_deref(), q.limit.unwrap_or(500).min(2_000));
    Ok(Json(json!({ "lines": lines })))
}
