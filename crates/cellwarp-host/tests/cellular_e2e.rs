//! End-to-end Phase 1 integration test: mTLS QUIC datagram transport + 16-bit
//! input ring buffer & transmitter + simulated cellular loss/jitter/reordering
//! proxy + mid-stream QUIC socket migration + host history deduplication.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use cellwarp_host::serve_session;
use cellwarp_host::uinput::MockVirtualGamepad;
use cellwarp_protocol::input::{buttons, AntiDeadzoneConfig, InputState};
use cellwarp_protocol::wire::DatagramType;
use cellwarp_transport::{CertFingerprint, ClientEndpoint, DeviceIdentity, HostEndpoint};
use tokio::net::UdpSocket;
use tokio::sync::Mutex;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

fn set_of(fp: CertFingerprint) -> HashSet<CertFingerprint> {
    let mut s = HashSet::new();
    s.insert(fp);
    s
}

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// Spawns an unprivileged async UDP impairment proxy between client and host
/// that simulates cellular jitter, ~5% packet loss plus deterministic 1/2/3-packet
/// drop bursts on uplink input datagrams, and transparently follows client port
/// changes during QUIC Connection Migration.
async fn spawn_cellular_proxy(host_addr: SocketAddr) -> SocketAddr {
    let client_facing = Arc::new(UdpSocket::bind(loopback(0)).await.unwrap());
    let host_facing = Arc::new(UdpSocket::bind(loopback(0)).await.unwrap());
    let proxy_addr = client_facing.local_addr().unwrap();

    let latest_client_addr: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));

    // Uplink: client -> host (with jitter + deterministic bursts + ~5% loss on UplinkInput).
    let cf_up = client_facing.clone();
    let hf_up = host_facing.clone();
    let client_addr_up = latest_client_addr.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut rng = XorShift64(0xCAFE_BABE_1234_5678);
        let mut pkt_idx = 0u64;
        let mut consecutive_drops = 0u8;

        while let Ok((len, src)) = cf_up.recv_from(&mut buf).await {
            *client_addr_up.lock().await = Some(src);
            pkt_idx += 1;

            // Only drop/reorder post-handshake short-header packets carrying application data;
            // specifically drop bursts inside the streaming phase after handshake settles.
            let is_short_header = (buf[0] & 0x80) == 0;
            let forced_drop = matches!(
                pkt_idx,
                40 | 55 | 56 | 80 | 81 | 82 | 120 | 121
            );
            let random_drop = pkt_idx > 25 && rng.next_u64().is_multiple_of(20);

            if is_short_header && (forced_drop || random_drop) && consecutive_drops < 3 {
                consecutive_drops += 1;
                continue;
            }
            if is_short_header {
                consecutive_drops = 0;
            }

            let jitter_ms = if is_short_header {
                (rng.next_u64() % 12) + 2
            } else {
                2
            };
            let payload = buf[..len].to_vec();
            let hf_send = hf_up.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(jitter_ms)).await;
                let _ = hf_send.send_to(&payload, host_addr).await;
            });
        }
    });

    // Downlink: host -> client (with mild cellular delay/jitter).
    let cf_down = client_facing;
    let hf_down = host_facing;
    let client_addr_down = latest_client_addr;
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut rng = XorShift64(0xDEAD_BEEF_9988_7766);
        while let Ok((len, _)) = hf_down.recv_from(&mut buf).await {
            let Some(dst) = *client_addr_down.lock().await else {
                continue;
            };
            let jitter_ms = (rng.next_u64() % 8) + 2;
            let payload = buf[..len].to_vec();
            let cf_send = cf_down.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(jitter_ms)).await;
                let _ = cf_send.send_to(&payload, dst).await;
            });
        }
    });

    proxy_addr
}

#[tokio::test]
async fn e2e_preserves_16bit_micro_adjustments_under_loss_jitter_and_migration() {
    let host_id = DeviceIdentity::generate_ed25519("cellwarp-host").unwrap();
    let client_id = DeviceIdentity::generate_ed25519("cellwarp-client").unwrap();

    let host = HostEndpoint::bind(
        loopback(0),
        &host_id,
        set_of(client_id.fingerprint),
        false,
    )
    .unwrap();
    let proxy_addr = spawn_cellular_proxy(host.local_addr()).await;

    let client = ClientEndpoint::bind(
        loopback(0),
        &client_id,
        set_of(host_id.fingerprint),
        false,
    )
    .unwrap();

    let host_task = tokio::spawn(async move {
        let conn = host.accept_connection().await.unwrap().unwrap();
        let rx = serve_session(conn, AntiDeadzoneConfig::default(), MockVirtualGamepad::new())
            .await
            .unwrap();
        host.close();
        rx
    });

    let conn = client.connect(proxy_addr, "cellwarp-host").await.unwrap();
    let (quic_conn, mut ctrl) = conn.split();

    let mut session = cellwarp_client::ClientSession::new(cellwarp_client::ClientSessionConfig {
        poll_rate_hz: 1000,
        uplink_rate_hz: 250,
        client_name: "e2e-test-client".to_string(),
        ring_capacity: 1024,
    });

    let hello = session.handshake(&mut ctrl).await.unwrap();
    assert_eq!(hello.negotiated_input_rate_hz, 250);

    // Generate 200 sequential 16-bit snapshots with 1-LSB right-stick increments
    // and an ultra-fast 1-tick SOUTH button press+release tap at index 49..=50.
    let mut expected_states = Vec::with_capacity(200);
    for i in 0..200u32 {
        let state = InputState {
            buttons: if i == 49 { buttons::SOUTH } else { 0 },
            lt: (i % 256) as u8,
            rt: ((i * 3) % 256) as u8,
            lx: -16_000 + (i as i16) * 100,
            ly: 16_000 - (i as i16) * 80,
            rx: 1_000 + (i as i16), // 1-LSB micro-adjustment every tick
            ry: -(i as i16),
        };
        expected_states.push(state);
    }

    for (idx, &state) in expected_states.iter().enumerate() {
        let ts_us = (idx as u32) * 4_000;
        session.record_local_sample(ts_us, state);
        let seq = session
            .send_uplink_tick(&quic_conn, ts_us)
            .unwrap()
            .expect("ring buffer has sample");
        assert_eq!(seq, (idx as u32) + 1);

        // Trigger QUIC Connection Migration midway through the stream.
        if idx == 100 {
            let _new_addr = client.migrate_to_new_socket(loopback(0)).unwrap();
        }

        tokio::time::sleep(Duration::from_millis(4)).await;
    }

    // Allow final in-flight datagrams and delayed jitter packets to settle.
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Also verify ring buffer recorded all samples and can query by ack_input_seq.
    {
        let ring = session.ring_buffer();
        let guard = ring.lock().unwrap();
        let s50 = guard.get_by_uplink_seq(50).unwrap();
        assert_eq!(s50.state.buttons, buttons::SOUTH);
        assert_eq!(guard.samples_since_ack(195).len(), 5);
    }

    let stats = cellwarp_client::ClientSession::request_stats(&mut ctrl)
        .await
        .unwrap();
    assert_eq!(DatagramType::UplinkInput as u8, 0x01);

    quic_conn.close(0u32.into(), b"test complete");
    let receiver = host_task.await.unwrap();
    client.close();

    let gp = receiver.gamepad();
    assert_eq!(
        stats.unrecoverable_gaps, 0,
        "unexpected unrecoverable gaps: {stats:?}"
    );
    assert!(
        stats.recovered_from_history > 0,
        "expected history recovery to trigger under cellular loss: {stats:?}"
    );
    assert_eq!(stats.applied_snapshots, 200);
    assert_eq!(gp.syn_report_count, 200);
    assert_eq!(gp.frames, expected_states);
}
