//! Phase 7 host daemon behaviour over real loopback QUIC:
//!
//! * PIN pairing (SPAKE2) through the pending-request registry, wrong-PIN
//!   rejection, and unpaired devices being refused a session;
//! * persistent sessions: the app keeps running across a disconnect, a
//!   reconnect resumes it, a newer connection supersedes an older one, and
//!   `EndSession` tears everything down.
//!
//! The accept loop mirrors `cellwarp-host`'s `main.rs`.

#![cfg(target_os = "linux")]

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cellwarp_client::{ClientError, ClientSession, ClientSessionConfig};
use cellwarp_host::apps::AppCatalog;
use cellwarp_host::capture::CaptureMode;
use cellwarp_host::pairing_host::PairingRegistry;
use cellwarp_host::session_mgr::{SessionManager, SessionManagerConfig};
use cellwarp_host::trust_store::TrustStore;
use cellwarp_host::uinput::MockVirtualGamepad;
use cellwarp_host::{serve_bound_session, HeadlessVideoConfig, HostVideoOptions, SessionBinding};
use cellwarp_protocol::control::{AppRunState, VirtualOutputMode, CLOSE_SUPERSEDED};
use cellwarp_protocol::input::AntiDeadzoneConfig;
use cellwarp_transport::{CellwarpConnection, CertFingerprint, ClientEndpoint, ClientTrust, DeviceIdentity, HostEndpoint};

fn loopback() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
}

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "cw-{tag}-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos() ^ u128::from(line!())
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

async fn hello(ctrl: &mut cellwarp_transport::ControlChannel) {
    ClientSession::new(ClientSessionConfig::default())
        .handshake(ctrl)
        .await
        .unwrap();
}

/// The daemon's accept loop (see `main.rs`).
async fn run_host(
    endpoint: HostEndpoint,
    trust: Arc<ClientTrust>,
    pairing: Arc<PairingRegistry>,
    sessions: Arc<SessionManager>,
) {
    while let Ok(Some(conn)) = endpoint.accept_connection().await {
        let fp = conn.peer_fingerprint().unwrap();
        if !trust.is_trusted(&fp) {
            tokio::spawn(pairing.clone().handle_unpaired(conn));
            continue;
        }
        let sessions = sessions.clone();
        tokio::spawn(async move { serve_managed(conn, sessions).await });
    }
}

async fn serve_managed(conn: CellwarpConnection, sessions: Arc<SessionManager>) {
    let quic = conn.connection().clone();
    let mgr = sessions.clone();
    let lease = tokio::task::spawn_blocking(move || mgr.attach(&quic)).await.unwrap().unwrap();
    let epoch = lease.epoch;
    let _ = serve_bound_session(
        conn,
        AntiDeadzoneConfig::default(),
        lease.gamepad,
        sessions.video_opts().cloned(),
        SessionBinding {
            live: lease.live,
            resumed: lease.resumed,
            manager: Some(sessions.clone()),
            linger_secs: sessions.linger_secs(),
            epoch,
        },
    )
    .await;
    tokio::task::spawn_blocking(move || sessions.detach(epoch)).await.unwrap();
}

struct Client {
    endpoint: ClientEndpoint,
    identity: DeviceIdentity,
}

impl Client {
    fn new(trusted_host: Option<CertFingerprint>) -> Self {
        let identity = DeviceIdentity::generate_ed25519("phone").unwrap();
        let (set, any) = match trusted_host {
            Some(fp) => (HashSet::from([fp]), false),
            None => (HashSet::new(), true),
        };
        let endpoint = ClientEndpoint::bind(loopback(), &identity, set, any).unwrap();
        Self { endpoint, identity }
    }

    async fn connect(&self, host: SocketAddr) -> CellwarpConnection {
        self.endpoint.connect(host, "cellwarp-host").await.unwrap()
    }
}

fn host_setup(
    data_dir: &Path,
    video_opts: Option<HostVideoOptions>,
    apps: AppCatalog,
) -> (HostEndpoint, Arc<ClientTrust>, Arc<PairingRegistry>, Arc<SessionManager>, CertFingerprint) {
    let host_id = DeviceIdentity::generate_ed25519("host").unwrap();
    let trust = Arc::new(ClientTrust::new(HashSet::new(), true, false));
    let store = Arc::new(TrustStore::load(&data_dir.join("paired_clients.toml"), trust.clone()).unwrap());
    let pairing = PairingRegistry::new(host_id.fingerprint, store);
    pairing.set_desktop_notifications(false);
    let sessions = SessionManager::new(SessionManagerConfig {
        video_opts,
        apps: cellwarp_host::apps::CatalogSource::fixed(apps),
        default_app: None,
        linger: Some(Duration::from_secs(60)),
        make_gamepad: Arc::new(|| Ok(Box::new(MockVirtualGamepad::new()))),
    });
    let endpoint = HostEndpoint::bind_with_trust(loopback(), &host_id, trust.clone()).unwrap();
    (endpoint, trust, pairing, sessions, host_id.fingerprint)
}

async fn wait_pending(pairing: &PairingRegistry) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(p) = pairing.list().first() {
            return p.id;
        }
        assert!(Instant::now() < deadline, "pairing request never showed up");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pin_pairing_persists_trust_and_unpaired_devices_get_no_session() {
    let dir = temp_dir("pair");
    let (endpoint, trust, pairing, sessions, host_fp) = host_setup(&dir, None, AppCatalog::empty());
    let host_addr = endpoint.local_addr();
    tokio::spawn(run_host(endpoint, trust.clone(), pairing.clone(), sessions));

    // An unpaired device asking for a session is refused with NotPaired.
    let stranger = Client::new(None);
    let (_q, mut ctrl) = stranger.connect(host_addr).await.split();
    let err = ClientSession::new(ClientSessionConfig::default())
        .handshake(&mut ctrl)
        .await
        .unwrap_err();
    assert!(matches!(err, ClientError::NotPaired(_)), "got {err:?}");

    // Wrong PIN: both ends fail, nothing is trusted.
    let phone = Client::new(None);
    let conn = phone.connect(host_addr).await;
    let seen_host = conn.peer_fingerprint().unwrap();
    assert_eq!(seen_host, host_fp);
    let (_q, mut ctrl) = conn.split();
    let phone_fp = phone.identity.fingerprint;
    let client_task = tokio::spawn(async move {
        ClientSession::pair(&mut ctrl, "Test Phone", "123456", phone_fp, seen_host).await
    });
    let id = wait_pending(&pairing).await;
    assert_eq!(pairing.list()[0].client_name, "Test Phone");
    assert!(pairing.accept(id, "654321").await.is_err());
    assert!(client_task.await.unwrap().is_err());
    assert!(!trust.is_trusted(&phone_fp));

    // Correct PIN pairs and persists.
    let conn = phone.connect(host_addr).await;
    let (_q, mut ctrl) = conn.split();
    let client_task = tokio::spawn(async move {
        ClientSession::pair(&mut ctrl, "Test Phone", "246 810", phone_fp, seen_host).await
    });
    let id = wait_pending(&pairing).await;
    assert_eq!(pairing.accept(id, "246810").await.unwrap(), "Test Phone");
    client_task.await.unwrap().expect("client side of pairing");
    assert!(trust.is_trusted(&phone_fp));
    assert!(std::fs::read_to_string(dir.join("paired_clients.toml"))
        .unwrap()
        .contains(&phone_fp.to_string()));

    // Rejection path.
    let other = Client::new(None);
    let (_q, mut ctrl) = other.connect(host_addr).await.split();
    let other_fp = other.identity.fingerprint;
    let t = tokio::spawn(async move { ClientSession::pair(&mut ctrl, "Other", "111111", other_fp, host_fp).await });
    let id = wait_pending(&pairing).await;
    assert!(pairing.reject(id));
    assert!(t.await.unwrap().is_err());

    // The paired phone now gets a real session, pinning the host it learned.
    let pinned = Client {
        endpoint: ClientEndpoint::bind(loopback(), &phone.identity, HashSet::from([host_fp]), false).unwrap(),
        identity: phone.identity.clone(),
    };
    let (_q, mut ctrl) = pinned.connect(host_addr).await.split();
    let hello = ClientSession::new(ClientSessionConfig::default())
        .handshake(&mut ctrl)
        .await
        .unwrap();
    assert_eq!(hello.protocol_version, cellwarp_protocol::wire::PROTOCOL_VERSION);
    let info = ClientSession::query_session(&mut ctrl).await.unwrap();
    assert!(!info.resumed);
    assert!(!info.can_launch_apps);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_session_survives_disconnect_resumes_supersedes_and_ends() {
    if !Path::new("/dev/dri/renderD128").exists() || std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        eprintln!("skipping: needs /dev/dri/renderD128 and XDG_RUNTIME_DIR");
        return;
    }
    let dir = temp_dir("resume");
    let opts = HostVideoOptions {
        capture_mode: CaptureMode::HeadlessCompositor,
        headless: Some(HeadlessVideoConfig {
            mode: VirtualOutputMode {
                width: 640,
                height: 360,
                refresh_mhz: 60_000,
                overscan_pct: 0,
            },
            enable_xwayland: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let apps = AppCatalog::parse(
        "[[app]]\nid = \"sleeper\"\nname = \"Sleeper\"\ncommand = \"sh -c 'sleep 120 & wait'\"\n\
         [[app]]\nid = \"other\"\nname = \"Other\"\ncommand = \"sleep 120\"\n",
    )
    .unwrap();
    let (endpoint, trust, pairing, sessions, host_fp) = host_setup(&dir, Some(opts), apps);
    let host_addr = endpoint.local_addr();
    let phone_id = DeviceIdentity::generate_ed25519("phone").unwrap();
    trust.insert(phone_id.fingerprint);
    tokio::spawn(run_host(endpoint, trust, pairing, sessions.clone()));

    let mk = || ClientEndpoint::bind(loopback(), &phone_id, HashSet::from([host_fp]), false).unwrap();

    // First connection: fresh session, launch an app.
    let ep_a = mk();
    let (quic_a, mut ctrl_a) = ep_a.connect(host_addr, "cellwarp-host").await.unwrap().split();
    hello(&mut ctrl_a).await;
    let info = ClientSession::query_session(&mut ctrl_a).await.unwrap();
    assert!(!info.resumed && info.can_launch_apps);
    assert_eq!(info.linger_secs, 60);
    let apps = ClientSession::list_apps(&mut ctrl_a).await.unwrap();
    assert_eq!(apps.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["sleeper", "other"]);
    let st = ClientSession::launch_app(&mut ctrl_a, "sleeper").await.unwrap();
    assert_eq!(st.state, AppRunState::Running, "{st:?}");
    let pid = st.pid;
    let refused = ClientSession::launch_app(&mut ctrl_a, "other").await.unwrap();
    assert_eq!(refused.state, AppRunState::Failed);
    assert!(refused.message.contains("stop it first"), "{refused:?}");
    let unknown = ClientSession::launch_app(&mut ctrl_a, "nope").await.unwrap();
    assert_eq!(unknown.state, AppRunState::Failed);

    // Disconnect: the session lingers with the app still running.
    quic_a.close(0u32.into(), b"phone went into a tunnel");
    let deadline = Instant::now() + Duration::from_secs(5);
    while sessions.status().attached {
        assert!(Instant::now() < deadline, "host never noticed the disconnect");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let st = sessions.status();
    assert!(st.active, "session must linger after disconnect");
    assert_eq!(st.app.state, AppRunState::Running);
    assert_eq!(st.app.pid, pid);

    // Reconnect resumes the same app.
    let ep_b = mk();
    let (quic_b, mut ctrl_b) = ep_b.connect(host_addr, "cellwarp-host").await.unwrap().split();
    hello(&mut ctrl_b).await;
    let info = ClientSession::query_session(&mut ctrl_b).await.unwrap();
    assert!(info.resumed, "{info:?}");
    assert_eq!(info.app.app_id, "sleeper");
    assert_eq!(info.app.pid, pid);

    // A newer connection supersedes the attached one.
    let ep_c = mk();
    let (_quic_c, mut ctrl_c) = ep_c.connect(host_addr, "cellwarp-host").await.unwrap().split();
    hello(&mut ctrl_c).await;
    let reason = tokio::time::timeout(Duration::from_secs(5), quic_b.closed()).await.unwrap();
    match reason {
        quinn::ConnectionError::ApplicationClosed(app) => {
            assert_eq!(app.error_code.into_inner(), u64::from(CLOSE_SUPERSEDED));
        }
        other => panic!("expected superseded close, got {other:?}"),
    }
    assert!(ClientSession::query_session(&mut ctrl_c).await.unwrap().resumed);

    // Stopping the app keeps the session; ending the session removes it.
    let st = ClientSession::stop_app(&mut ctrl_c).await.unwrap();
    assert_eq!(st.state, AppRunState::Exited, "{st:?}");
    assert!(sessions.status().active);
    ClientSession::end_session(&mut ctrl_c).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while sessions.status().active {
        assert!(Instant::now() < deadline, "session should end");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The wrapper's backgrounded `sleep` died with the process group.
    let alive = std::process::Command::new("pgrep")
        .args(["-f", "^sleep 120$"])
        .output()
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);
    assert!(!alive, "app process group should be gone");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn app_list_carries_cover_etag_and_cover_downloads_intact() {
    let dir = temp_dir("cover");
    std::fs::create_dir_all(dir.join("covers")).unwrap();
    // ~230 KB pseudo-JPEG: spans many control-frame chunks.
    let mut cover = vec![0xFF, 0xD8, 0xFF, 0xE0];
    cover.extend((0..230_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8));
    std::fs::write(dir.join("covers/game.jpg"), &cover).unwrap();
    std::fs::write(
        dir.join("apps.toml"),
        "[[app]]\nid = \"game\"\nname = \"Game\"\ncommand = \"true\"\ncover = \"covers/game.jpg\"\n\
         [[app]]\nid = \"bare\"\nname = \"Bare\"\ncommand = \"true\"\n",
    )
    .unwrap();
    let catalog = AppCatalog::load(&dir.join("apps.toml")).unwrap();
    let (endpoint, trust, pairing, sessions, host_fp) = host_setup(&dir, None, catalog);
    let host_addr = endpoint.local_addr();
    let phone = DeviceIdentity::generate_ed25519("phone").unwrap();
    trust.insert(phone.fingerprint);
    tokio::spawn(run_host(endpoint, trust, pairing, sessions));

    let ep = ClientEndpoint::bind(loopback(), &phone, HashSet::from([host_fp]), false).unwrap();
    let (_q, mut ctrl) = ep.connect(host_addr, "cellwarp-host").await.unwrap().split();
    hello(&mut ctrl).await;
    let apps = ClientSession::list_apps(&mut ctrl).await.unwrap();
    assert_eq!(apps.len(), 2);
    assert_ne!(apps[0].cover_etag, 0);
    assert_eq!(apps[1].cover_etag, 0);

    let (fmt, etag, bytes) = ClientSession::fetch_app_cover(&mut ctrl, "game")
        .await
        .unwrap()
        .expect("cover");
    assert_eq!(fmt, cellwarp_protocol::control::ImageFormat::Jpeg);
    assert_eq!(etag, apps[0].cover_etag);
    assert_eq!(bytes, cover, "cover must arrive byte-identical");
    assert!(ClientSession::fetch_app_cover(&mut ctrl, "bare").await.unwrap().is_none());
    assert!(ClientSession::fetch_app_cover(&mut ctrl, "nope").await.unwrap().is_none());
    // The control channel is still in sync afterwards.
    assert!(!ClientSession::query_session(&mut ctrl).await.unwrap().resumed);
    std::fs::remove_dir_all(&dir).ok();
}
