//! Local Unix-socket simulator for `helios-mcu`'s `HMCU` v1 USB-UART tunnel, serving the real
//! bundled HeliOS Svelte 5 UI (`bundled-ui-full`) for end-to-end interoperability testing with
//! `atlas-next esp ui-proxy --unix <path> --bind 127.0.0.1:<port>`.

use std::{
    env,
    io::{Read, Write},
    os::unix::net::UnixListener,
    path::Path,
    time::{Duration, Instant},
};

use helios_mcu::{
    bundled_ui::BUNDLED_UI,
    engine::{McuEngine, PipelineLatency, TagObservation},
    node::{McuNode, McuPeripheral, NodeIdentity, PeripheralKind, SystemMetrics},
    tunnel::TunnelServer,
};

fn main() {
    let sock_path = env::args().nth(1).unwrap_or_else(|| "/tmp/hmcu-interop-sim.sock".to_string());
    if Path::new(&sock_path).exists() {
        let _ = std::fs::remove_file(&sock_path);
    }
    let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
    eprintln!("[hmcu_unix_sim] listening on {sock_path} (UI assets={} bytes={})", BUNDLED_UI.len(), helios_mcu::bundled_ui::BUNDLED_UI_BYTES);

    let mut node = McuNode::new(NodeIdentity::new("esp32-p4-01", "esp32-p4-vision", "esp32-p4", "5CF7193675", "riscv32imafc"));
    node.metrics = SystemMetrics {
        at_ms: 1_795_840_000_000,
        uptime_s: 120,
        core_permille: [450, 320],
        core_count: 2,
        sram_total_bytes: 512 * 1024,
        sram_used_bytes: 240 * 1024,
        psram_total_bytes: 32 * 1024 * 1024,
        psram_used_bytes: 6 * 1024 * 1024,
        temp_c_x10: Some(590),
        orion_peers_ready: 4,
        orion_revision: 1,
    };
    node.register_peripheral(McuPeripheral::new("cam0", "OV5647 MIPI-CSI", "ov5647", PeripheralKind::Camera, true));
    node.register_peripheral(McuPeripheral::new("disp0", "10.1\" MIPI-DSI", "jd9365", PeripheralKind::Display, true));
    node.push_log(1_795_840_000_000, "info", "helios-mcu", "1280x960 inline HW ISP + Eidos online");

    let mut engine = McuEngine::new("capture_device_mcu_csi0", "OV5647 MIPI-CSI", 1280, 960, "mcu-apriltag-16h5", "AprilTag 16h5 (On-Chip)", "apriltag_16h5");
    engine.publish_tick(
        1_795_840_000_000_000_000,
        PipelineLatency {
            fps_x10: 360,
            det_avg_us: 6200,
            det_p50_us: 6150,
            det_p90_us: 6600,
            det_p99_us: 6900,
            det_max_us: 7100,
            loop_avg_us: 27_400,
            isp_us: 100,
            ticks_processed: 12_345,
            ticks_failed: 0,
        },
        &[
            TagObservation {
                id: 3,
                hamming: 0,
                rotation: 0,
                corners_x10: [(3200, 2400), (4200, 2400), (4200, 3400), (3200, 3400)],
                translation_mm: Some((-120, 45, 1340)),
                quat_x1000: Some((1000, 0, 0, 0)),
            },
            TagObservation {
                id: 5,
                hamming: 0,
                rotation: 0,
                corners_x10: [(6400, 2400), (7400, 2400), (7400, 3400), (6400, 3400)],
                translation_mm: Some((140, -30, 1410)),
                quat_x1000: Some((998, 20, -40, 10)),
            },
        ],
    );

    let mut srv: TunnelServer<16, 4096> = TunnelServer::new();
    let mut scratch = vec![0u8; 32_768];
    let mut rx_buf = [0u8; 4096];

    for conn in listener.incoming() {
        let Ok(mut stream) = conn else { continue };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
        let mut last_tick = Instant::now();
        let mut tx_err = false;
        loop {
            match stream.read(&mut rx_buf) {
                Ok(0) => break,
                Ok(n) => {
                    srv.feed_bytes(&rx_buf[..n], &node, &mut engine, BUNDLED_UI, &mut scratch, &mut |wire| {
                        if stream.write_all(wire).is_err() {
                            tx_err = true;
                        }
                    });
                    if tx_err {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(_) => break,
            }
            if last_tick.elapsed() >= Duration::from_millis(200) {
                last_tick = Instant::now();
                srv.push_live_tick(&engine, &mut scratch, &mut |wire| {
                    if stream.write_all(wire).is_err() {
                        tx_err = true;
                    }
                });
                if tx_err {
                    break;
                }
            }
        }
    }
}
