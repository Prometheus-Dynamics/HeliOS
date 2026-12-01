//! Proper `#![no_std]` HeliOS MCU runtime (`helios-mcu`).
//!
//! Unifies the bare-metal MCU counterparts of `orion-node`, `lemnosd`, `helios-engine`,
//! `helios-api`, and the static HeliOS Svelte 5 UI bundle into one zero-allocation crate
//! that runs directly on ESP32-P4 and other embedded targets without Linux, `std`, or `tokio`.

#![no_std]

#[cfg(any(test, feature = "std"))]
extern crate std;

pub mod api;
#[cfg(any(feature = "bundled-ui-core", feature = "bundled-ui-full"))]
pub mod bundled_ui {
    include!(concat!(env!("OUT_DIR"), "/bundled_ui.rs"));
}
pub mod engine;
pub mod graph;
pub mod json;
pub mod node;
pub mod tcp;
pub mod tunnel;
pub mod ui;
pub mod ws;

#[cfg(test)]
mod tests {
    use super::*;
    use api::{RouteOutcome, handle_request, parse_http_request, write_live_ws_tick_json, write_static_asset_headers};
    use engine::{CameraControlPatch, LoopLatency, McuEngine, PipelineLatency, TagObservation};
    use node::{McuNode, McuPeripheral, NodeIdentity, PeripheralKind, SystemMetrics};
    use ui::{ContentEncoding, StaticUiBundle, UiAsset};

    fn sample_stack() -> (McuNode, McuEngine) {
        let mut node = McuNode::new(NodeIdentity::new("mcu-node-01", "helios-mcu-01", "vision-mcu", "5CF7193675", "riscv32imafc"));
        node.metrics = SystemMetrics {
            at_ms: 1_795_794_500_000,
            uptime_s: 3600,
            core_permille: [620, 380],
            core_count: 2,
            sram_total_bytes: 512 * 1024,
            sram_used_bytes: 265 * 1024,
            psram_total_bytes: 32 * 1024 * 1024,
            psram_used_bytes: 8 * 1024 * 1024,
            temp_c_x10: Some(645),
            orion_peers_ready: 4,
            orion_revision: 12,
        };
        node.register_peripheral(McuPeripheral::new("imu0", "6-Axis IMU", "qmi8658", PeripheralKind::Imu, true));
        node.register_peripheral(McuPeripheral::new("touch0", "Touchscreen", "gt911", PeripheralKind::Touch, true));
        node.push_log(1_795_794_500_000, "info", "helios-mcu", "CSI 720p online");

        let mut engine = McuEngine::new("capture_device_mcu_csi0", "CSI Camera 0", 1280, 720, "mcu-apriltag-16h5", "AprilTag 16h5 (MCU)", "apriltag_16h5");
        engine.publish_tick(
            1_795_794_500_123_456_789,
            PipelineLatency {
                fps_x10: 515,
                det_avg_us: 1450,
                det_p50_us: 1380,
                det_p90_us: 1720,
                det_p99_us: 2100,
                det_max_us: 2400,
                loop_avg_us: 19_400,
                isp_us: 6800,
                ticks_processed: 42_000,
                ticks_failed: 0,
            },
            &[TagObservation {
                id: 3,
                hamming: 0,
                rotation: 0,
                corners_x10: [(370, 180), (570, 150), (590, 350), (390, 390)],
                translation_mm: Some((-125, 42, 1340)),
                quat_x1000: Some((1000, 0, 0, 0)),
            }],
        );
        engine.set_loop_latency(LoopLatency { avg_us: 19_400, p50_us: 18_900, p90_us: 22_100, p99_us: 25_800, max_us: 28_500 });
        (node, engine)
    }

    #[test]
    fn websocket_accept_matches_rfc6455_vector() {
        // RFC 6455 Section 1.3 canonical test vector
        let accept = ws::compute_accept_key("dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(&accept, b"s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");

        let mut frame = [0u8; 64];
        let n = ws::write_spv1_preview_frame(7, 123_456_789, 1280, 720, b"\xFF\xD8\xFF\xD9", &mut frame).expect("spv1");
        assert_eq!(n, 2 + 32 + 4);
        assert_eq!(frame[0], 0x82);
        assert_eq!(frame[1], 36);
        assert_eq!(&frame[2..6], b"SPV1");
        assert_eq!(u16::from_le_bytes([frame[6], frame[7]]), 32);
        assert_eq!(u64::from_le_bytes(frame[10..18].try_into().unwrap()), 7);
        assert_eq!(u16::from_le_bytes([frame[26], frame[27]]), 1280);
        assert_eq!(u16::from_le_bytes([frame[28], frame[29]]), 720);
        assert_eq!(u32::from_le_bytes(frame[30..34].try_into().unwrap()), 4);
    }

    #[test]
    fn rest_endpoints_and_patch_controls_work_without_alloc() {
        let (node, mut engine) = sample_stack();
        let mut out = [0u8; 8192];

        // GET /v1/health
        let req = parse_http_request(b"GET /v1/health HTTP/1.1\r\nHost: mcu\r\n\r\n").expect("req");
        let RouteOutcome::Response(n) = handle_request(&req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("expected response");
        };
        let resp = core::str::from_utf8(&out[..n]).expect("utf8");
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(resp.contains("\"service\":\"helios-api\""));
        assert!(resp.contains("\"runtime\":\"no_std\""));

        // GET /v1/metrics — strictly AVG/P50/P90/P99/MAX, no `min`!
        let req = parse_http_request(b"GET /v1/metrics HTTP/1.1\r\nHost: mcu\r\n\r\n").expect("req");
        let RouteOutcome::Response(n) = handle_request(&req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("expected response");
        };
        let resp = core::str::from_utf8(&out[..n]).expect("utf8");
        assert!(resp.contains("\"det_avg_us\":1450"));
        assert!(resp.contains("\"det_p99_us\":2100"));
        assert!(resp.contains("\"det_max_us\":2400"));
        assert!(resp.contains("\"loop_avg_us\":19400"));
        assert!(resp.contains("\"loop_p50_us\":18900"));
        assert!(resp.contains("\"loop_p90_us\":22100"));
        assert!(resp.contains("\"loop_p99_us\":25800"));
        assert!(resp.contains("\"loop_max_us\":28500"));
        assert!(!resp.contains("det_min_us"));
        assert!(!resp.contains("loop_min_us"));
        assert!(resp.contains("\"at_ms\":1795794500000"));

        // PATCH /v1/cameras/.../settings
        let patch_req =
            parse_http_request(b"PATCH /v1/cameras/capture_device_mcu_csi0/settings HTTP/1.1\r\nContent-Type: application/json\r\n\r\n{\"ae_enable\":false,\"exposure_time_us\":8000,\"gain\":6.5}")
                .expect("patch");
        let RouteOutcome::Response(n) = handle_request(&patch_req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("expected response");
        };
        let resp = core::str::from_utf8(&out[..n]).expect("utf8");
        assert!(resp.contains("\"exposure_us\":8000"));
        assert!(resp.contains("\"ae_state\":\"manual\""));
        assert_eq!(engine.take_pending_control_patch(), Some(CameraControlPatch { ae_enable: Some(false), exposure_us: Some(8000), gain_q8: Some(1664), target_fps: None }));

        // Live WebSocket upgrade + tick JSON
        let ws_req = parse_http_request(b"GET /v1/live/ws HTTP/1.1\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").expect("ws");
        let RouteOutcome::WebSocketLive { upgrade_len } = handle_request(&ws_req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("expected ws upgrade");
        };
        let upg = core::str::from_utf8(&out[..upgrade_len]).expect("utf8");
        assert!(upg.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));

        let tick_len = write_live_ws_tick_json(&engine, &mut out);
        let tick = core::str::from_utf8(&out[..tick_len]).expect("utf8");
        assert!(tick.contains("\"frame_ts_ns\":1795794500123456789"));
        assert!(tick.contains("\"id\":3"));
        assert!(tick.contains("\"x\":-0.125"));
    }

    #[test]
    fn static_ui_bundle_serves_gzip_and_spa_fallback() {
        const ASSETS: &[UiAsset<'static>] = &[
            UiAsset { path: "/index.html", content_type: "text/html; charset=utf-8", encoding: ContentEncoding::Gzip, immutable: false, body: b"fake-gz-html" },
            UiAsset { path: "/_app/immutable/app.js", content_type: "text/javascript; charset=utf-8", encoding: ContentEncoding::Gzip, immutable: true, body: b"fake-gz-js" },
        ];
        let ui = StaticUiBundle::new(ASSETS);
        let (node, mut engine) = sample_stack();
        let mut out = [0u8; 1024];

        let req = parse_http_request(b"GET /pipelines/mcu-apriltag-16h5 HTTP/1.1\r\nAccept-Encoding: gzip, br\r\n\r\n").expect("req");
        let RouteOutcome::StaticAsset { asset, head_only } = handle_request(&req, &node, &mut engine, ui, &mut out) else {
            panic!("expected spa fallback");
        };
        assert!(!head_only);
        assert_eq!(asset.path, "/index.html");
        let n = write_static_asset_headers(asset, &mut out);
        let hdrs = core::str::from_utf8(&out[..n]).expect("utf8");
        assert!(hdrs.contains("Content-Encoding: gzip"));
        assert!(hdrs.contains("Cache-Control: no-cache"));

        // Traversal is rejected
        assert!(ui.resolve("/../etc/passwd", "gzip").is_none());
        assert!(ui.resolve("/v1/health", "gzip").is_none());
    }

    #[test]
    fn hmcu_tunnel_handles_http_chunked_assets_websockets_and_noisy_uart() {
        use std::vec::Vec;
        use tunnel::{FRAME_HEADER_LEN, FRAME_TRAILER_LEN, FrameDecoder, KIND_CLOSE, KIND_DATA, KIND_OPEN, KIND_PING, KIND_PONG, MAX_FRAME_PAYLOAD, TunnelServer, crc16_ccitt, encode_frame};

        // Canonical CRC-16/CCITT-FALSE check vector ("123456789" -> 0x29B1) + bitwise oracle parity
        assert_eq!(crc16_ccitt(b""), 0xFFFF);
        assert_eq!(crc16_ccitt(b"123456789"), 0x29B1);
        let bitwise_crc16 = |data: &[u8]| -> u16 {
            let mut crc: u16 = 0xFFFF;
            for &b in data {
                crc ^= u16::from(b) << 8;
                for _ in 0..8 {
                    crc = if (crc & 0x8000) != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
                }
            }
            crc
        };
        for b in 0u8..=255 {
            assert_eq!(crc16_ccitt(&[b]), bitwise_crc16(&[b]));
        }
        let pattern: Vec<u8> = (0..4096usize).map(|i| ((i.wrapping_mul(73) ^ (i >> 3)) & 0xFF) as u8).collect();
        assert_eq!(crc16_ccitt(&pattern), bitwise_crc16(&pattern));

        // Golden wire vector for PING(stream=0, payload=b"hi"):
        let mut wire = [0u8; 64];
        let n = encode_frame(KIND_PING, 0, 0, b"hi", &mut wire).expect("ping");
        assert_eq!(n, FRAME_HEADER_LEN + 2 + FRAME_TRAILER_LEN);
        assert_eq!(&wire[0..4], b"HMCU");
        assert_eq!(wire[4], KIND_PING);
        assert_eq!(wire[5], 0);
        assert_eq!(u16::from_le_bytes([wire[6], wire[7]]), 0);
        assert_eq!(u16::from_le_bytes([wire[8], wire[9]]), 2);
        assert_eq!(&wire[10..12], b"hi");

        // Large static UI asset (> 2 chunks) to verify zero-copy Flash chunking
        static BIG_JS: [u8; 2500] = [b'J'; 2500];
        static ASSETS: &[UiAsset<'static>] =
            &[UiAsset { path: "/_app/immutable/app.js", content_type: "text/javascript; charset=utf-8", encoding: ContentEncoding::Gzip, immutable: true, body: &BIG_JS }];
        let ui = StaticUiBundle::new(ASSETS);
        let (node, mut engine) = sample_stack();
        let mut srv: TunnelServer<4, 1024> = TunnelServer::new();
        let mut scratch = [0u8; 16_384];

        // Interleave ASCII log noise + fake BTC4 bytes + bad-CRC HMCU frame before a valid PING + HTTP GET
        let mut rx = Vec::new();
        rx.extend_from_slice(b"[P4] fps=36.0 det=6.2ms\r\n\xB7\xC4\x00\x01garbage");
        let mut bad = [0u8; 32];
        let bn = encode_frame(KIND_PING, 0, 0, b"bad", &mut bad).unwrap();
        bad[bn - 1] ^= 0xFF; // corrupt CRC
        rx.extend_from_slice(&bad[..bn]);
        rx.extend_from_slice(&wire[..n]);

        let mut f = [0u8; 256];
        let open_n = encode_frame(KIND_OPEN, 0, 7, &[], &mut f).unwrap();
        rx.extend_from_slice(&f[..open_n]);
        let req_bytes = b"GET /_app/immutable/app.js HTTP/1.1\r\nAccept-Encoding: gzip\r\n\r\n";
        let data_n = encode_frame(KIND_DATA, 0, 7, req_bytes, &mut f).unwrap();
        rx.extend_from_slice(&f[..data_n]);

        let mut tx = Vec::new();
        srv.feed_bytes(&rx, &node, &mut engine, ui, &mut scratch, &mut |chunk| tx.extend_from_slice(chunk));

        assert_eq!(srv.crc_errors(), 1);
        assert_eq!(srv.pings_replied, 1);
        assert_eq!(srv.requests_served, 1);

        // Decode MCU TX wire bytes back into logical streams
        let mut dec = FrameDecoder::new();
        let mut got_pong = false;
        let mut stream7 = Vec::new();
        let mut stream7_closed = false;
        let mut data_frames = 0usize;
        for &b in &tx {
            if let Some(fv) = dec.push_byte(b) {
                match fv.kind {
                    KIND_PONG => {
                        assert_eq!(fv.payload, b"hi");
                        got_pong = true;
                    }
                    KIND_DATA if fv.stream_id == 7 => {
                        assert!(fv.payload.len() <= MAX_FRAME_PAYLOAD);
                        data_frames += 1;
                        stream7.extend_from_slice(fv.payload);
                    }
                    KIND_CLOSE if fv.stream_id == 7 => {
                        stream7_closed = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(got_pong);
        assert!(stream7_closed);
        assert!(data_frames >= 4); // headers + 3 body chunks (1024 + 1024 + 452)
        let sep = stream7.windows(4).position(|w| w == b"\r\n\r\n").expect("http headers");
        let hdr = core::str::from_utf8(&stream7[..sep]).unwrap();
        assert!(hdr.contains("Content-Length: 2500"));
        assert!(hdr.contains("Content-Encoding: gzip"));
        assert_eq!(&stream7[sep + 4..], &BIG_JS);

        // Open /v1/live/ws on stream 9 and /v1/cameras/.../preview/ws on stream 10
        let mut ws_rx = Vec::new();
        let ws_live = b"GET /v1/live/ws HTTP/1.1\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
        let n1 = encode_frame(KIND_DATA, 0, 9, ws_live, &mut f).unwrap();
        ws_rx.extend_from_slice(&f[..n1]);
        let ws_prev = b"GET /v1/cameras/capture_device_mcu_csi0/preview/ws HTTP/1.1\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
        let n2 = encode_frame(KIND_DATA, 0, 10, ws_prev, &mut f).unwrap();
        ws_rx.extend_from_slice(&f[..n2]);

        let mut ws_tx = Vec::new();
        srv.feed_bytes(&ws_rx, &node, &mut engine, ui, &mut scratch, &mut |c| ws_tx.extend_from_slice(c));
        assert_eq!(srv.active_streaming_clients(), 2);

        // Push a live tick & a preview JPEG frame
        srv.push_live_tick(&engine, &mut scratch, &mut |c| ws_tx.extend_from_slice(c));
        srv.push_preview_jpeg(42, 999_000, 256, 192, b"\xFF\xD8\xFF\xD9", &mut scratch, &mut |c| ws_tx.extend_from_slice(c));

        let mut s9 = Vec::new();
        let mut s10 = Vec::new();
        for &b in &ws_tx {
            if let Some(fv) = dec.push_byte(b) {
                if fv.kind == KIND_DATA && fv.stream_id == 9 {
                    s9.extend_from_slice(fv.payload);
                } else if fv.kind == KIND_DATA && fv.stream_id == 10 {
                    s10.extend_from_slice(fv.payload);
                }
            }
        }
        assert!(s9.windows(32).any(|w| w == b"HTTP/1.1 101 Switching Protocols"));
        assert!(s9.windows(16).any(|w| w == b"\"detections\":[{\""));
        assert!(s10.windows(32).any(|w| w == b"HTTP/1.1 101 Switching Protocols"));
        assert!(s10.windows(4).any(|w| w == b"SPV1"));
    }

    #[test]
    fn dense_64_tags_fit_in_mcu_engine_without_truncation() {
        let (node, mut engine) = sample_stack();
        let mut dets = [TagObservation::default(); 64];
        for (i, d) in dets.iter_mut().enumerate() {
            d.id = i as u32;
            d.corners_x10 = [(100 + i as i32 * 10, 100), (200 + i as i32 * 10, 100), (200 + i as i32 * 10, 200), (100 + i as i32 * 10, 200)];
        }
        engine.publish_tick(1_795_794_500_999_000_000, engine.latency, &dets);
        assert_eq!(engine.detections().len(), 64);

        let mut out = [0u8; 16_384];
        let req = parse_http_request(b"GET /v1/outputs HTTP/1.1\r\nHost: mcu\r\n\r\n").unwrap();
        let RouteOutcome::Response(n) = handle_request(&req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("expected outputs response");
        };
        let resp = core::str::from_utf8(&out[..n]).unwrap();
        assert!(resp.contains("\"id\":63"));
    }

    #[test]
    fn writable_calibration_and_pipeline_reconfig_queue_on_chip_updates() {
        let (node, mut engine) = sample_stack();
        let mut out = [0u8; 8192];

        // PUT /v1/cameras/{id}/calibration
        let cal_req = parse_http_request(
            b"PUT /v1/cameras/capture_device_mcu_csi0/calibration HTTP/1.1\r\nContent-Type: application/json\r\n\r\n{\"width\":1280,\"height\":960,\"fx\":1230.5,\"fy\":1231.0,\"cx\":640.0,\"cy\":480.0}",
        )
        .unwrap();
        let RouteOutcome::Response(n) = handle_request(&cal_req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("expected calibration response");
        };
        let resp = core::str::from_utf8(&out[..n]).unwrap();
        assert!(resp.contains("\"fx\":1230.5"));
        assert!(engine.take_calibration_dirty());
        assert!(!engine.take_calibration_dirty());
        assert_eq!(engine.calibration.width, 1280);
        assert_eq!(engine.calibration.height, 960);

        // PATCH /v1/pipelines/{id}
        let pipe_req =
            parse_http_request(b"PATCH /v1/pipelines/mcu-apriltag-16h5 HTTP/1.1\r\nContent-Type: application/json\r\n\r\n{\"dictionary\":\"apriltag_36h11\",\"tag_size_m\":0.165,\"enabled\":true}")
                .unwrap();
        let RouteOutcome::Response(n) = handle_request(&pipe_req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("expected pipeline response");
        };
        let resp = core::str::from_utf8(&out[..n]).unwrap();
        assert!(resp.contains("\"dictionary\":\"apriltag_36h11\""));
        assert!(resp.contains("\"status\":\"calibrated\""));
        assert!(resp.contains("\"outputs\":[\"detections\",\"poses\"]"));
        let patch = engine.take_pending_pipeline_patch().expect("pipeline patch");
        assert_eq!(patch.tag_size_mm, Some(165));
        assert_eq!(patch.dictionary.unwrap().as_str(), "apriltag_36h11");
    }

    #[cfg(any(feature = "bundled-ui-core", feature = "bundled-ui-full"))]
    #[test]
    fn bundled_real_svelte_ui_serves_over_hmcu_tunnel() {
        use std::vec::Vec;
        use tunnel::{FrameDecoder, KIND_DATA, KIND_OPEN, TunnelServer, encode_frame};

        assert!(!bundled_ui::BUNDLED_UI.is_empty());
        const { assert!(bundled_ui::BUNDLED_UI_BYTES > 100_000) };
        let index = bundled_ui::BUNDLED_UI.resolve("/", "gzip").expect("real /index.html");
        assert_eq!(index.path, "/index.html");
        assert_eq!(index.encoding, ContentEncoding::Gzip);
        // RFC 1952 gzip magic
        assert_eq!(&index.body[..2], &[0x1f, 0x8b]);

        let (node, mut engine) = sample_stack();
        let mut srv: TunnelServer<4, 1024> = TunnelServer::new();
        let mut scratch = [0u8; 8192];
        let mut wire = [0u8; 256];
        let mut rx = Vec::new();
        let n0 = encode_frame(KIND_OPEN, 0, 1, &[], &mut wire).unwrap();
        rx.extend_from_slice(&wire[..n0]);
        let req = b"GET / HTTP/1.1\r\nAccept-Encoding: gzip\r\n\r\n";
        let n1 = encode_frame(KIND_DATA, 0, 1, req, &mut wire).unwrap();
        rx.extend_from_slice(&wire[..n1]);

        let mut tx = Vec::new();
        srv.feed_bytes(&rx, &node, &mut engine, bundled_ui::BUNDLED_UI, &mut scratch, &mut |c| tx.extend_from_slice(c));
        let mut dec = FrameDecoder::new();
        let mut resp = Vec::new();
        for &b in &tx {
            if let Some(fv) = dec.push_byte(b)
                && fv.kind == KIND_DATA
                && fv.stream_id == 1
            {
                resp.extend_from_slice(fv.payload);
            }
        }
        let sep = resp.windows(4).position(|w| w == b"\r\n\r\n").expect("headers");
        assert_eq!(&resp[sep + 4..], index.body);
    }

    #[test]
    fn tcp_http_conn_serves_fragmented_http_static_and_websockets() {
        use std::vec::Vec;
        use tcp::{TcpConnMode, TcpHttpConn};

        static ASSETS: &[UiAsset<'static>] = &[UiAsset { path: "/index.html", content_type: "text/html; charset=utf-8", encoding: ContentEncoding::Gzip, immutable: false, body: b"\x1f\x8bBODY" }];
        let ui = StaticUiBundle::new(ASSETS);
        let (node, mut engine) = sample_stack();
        let mut conn: TcpHttpConn<1024> = TcpHttpConn::new();
        let mut scratch = [0u8; 8192];
        let mut out = Vec::new();

        // Split HTTP GET across two TCP segments
        assert_eq!(conn.feed_rx(b"GET / HTTP/1.1\r\n", &node, &mut engine, ui, &mut scratch, &mut |b| out.extend_from_slice(b)), TcpConnMode::HttpRx);
        assert!(out.is_empty());
        assert_eq!(conn.feed_rx(b"Accept-Encoding: gzip\r\n\r\n", &node, &mut engine, ui, &mut scratch, &mut |b| out.extend_from_slice(b)), TcpConnMode::Closed);
        let sep = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        assert_eq!(&out[sep + 4..], b"\x1f\x8bBODY");

        // Reuse connection slot for /v1/live/ws
        conn.reset();
        out.clear();
        let ws_req = b"GET /v1/live/ws HTTP/1.1\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
        assert_eq!(conn.feed_rx(ws_req, &node, &mut engine, ui, &mut scratch, &mut |b| out.extend_from_slice(b)), TcpConnMode::WsLive);
        assert!(out.windows(32).any(|w| w == b"HTTP/1.1 101 Switching Protocols"));
        assert!(out.windows(16).any(|w| w == b"\"detections\":[{\""));

        // Reuse for /v1/cameras/.../preview/ws and push SPV1 JPEG frame
        conn.reset();
        out.clear();
        let prev_req = b"GET /v1/cameras/capture_device_mcu_csi0/preview/ws HTTP/1.1\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
        assert_eq!(conn.feed_rx(prev_req, &node, &mut engine, ui, &mut scratch, &mut |b| out.extend_from_slice(b)), TcpConnMode::WsPreview);
        out.clear();
        conn.push_preview_jpeg(9, 123_456, 320, 240, b"\xFF\xD8\xFF\xD9", &mut scratch, &mut |b| out.extend_from_slice(b));
        assert!(out.windows(4).any(|w| w == b"SPV1"));
    }

    #[test]
    fn camera_fault_fails_loud_across_health_cameras_pipelines_and_ws() {
        use engine::CameraFault;
        let (node, mut engine) = sample_stack();
        let mut out = [0u8; 8192];

        engine.report_fault(CameraFault::CsiTimeout, "csi=250ms isp_int=0x10000006");

        let health_req = parse_http_request(b"GET /v1/health HTTP/1.1\r\nHost: mcu\r\n\r\n").unwrap();
        let RouteOutcome::Response(n) = handle_request(&health_req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("health");
        };
        let health = core::str::from_utf8(&out[..n]).unwrap();
        assert!(health.contains("\"status\":\"degraded\""));
        assert!(health.contains("\"fault\":\"csi_timeout\""));
        assert!(health.contains("isp_int=0x10000006"));

        let cam_req = parse_http_request(b"GET /v1/cameras HTTP/1.1\r\nHost: mcu\r\n\r\n").unwrap();
        let RouteOutcome::Response(n) = handle_request(&cam_req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("cameras");
        };
        let cams = core::str::from_utf8(&out[..n]).unwrap();
        assert!(cams.contains("\"health\":\"error\""));
        assert!(cams.contains("\"frame_flow\":\"stalled\""));
        assert!(cams.contains("\"blocking\":\"frames\""));
        assert!(cams.contains("\"last_error\":\"csi=250ms isp_int=0x10000006\""));

        let ws_len = write_live_ws_tick_json(&engine, &mut out);
        let ws_txt = core::str::from_utf8(&out[..ws_len]).unwrap();
        assert!(ws_txt.contains("\"fault\":\"csi_timeout\""));

        // Next healthy frame clears the fault automatically
        engine.publish_tick(1_795_794_501_000_000_000, engine.latency, &[]);
        let RouteOutcome::Response(n) = handle_request(&health_req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("health");
        };
        let health_ok = core::str::from_utf8(&out[..n]).unwrap();
        assert!(health_ok.contains("\"status\":\"ok\""));
        assert!(!health_ok.contains("\"fault\""));
    }

    #[test]
    fn hmcu_tunnel_paces_large_static_assets_within_per_tick_budget() {
        use std::vec::Vec;
        use tunnel::{FrameDecoder, KIND_CLOSE, KIND_DATA, KIND_OPEN, TunnelServer, encode_frame};

        static LARGE_JS: [u8; 10_000] = [b'X'; 10_000];
        static ASSETS: &[UiAsset<'static>] =
            &[UiAsset { path: "/_app/immutable/bundle.js", content_type: "text/javascript; charset=utf-8", encoding: ContentEncoding::Gzip, immutable: true, body: &LARGE_JS }];
        let ui = StaticUiBundle::new(ASSETS);
        let (node, mut engine) = sample_stack();
        let mut srv: TunnelServer<4, 1024> = TunnelServer::new();
        srv.set_static_tx_budget(2048);
        let mut scratch = [0u8; 4096];

        let mut rx = Vec::new();
        let mut f = [0u8; 256];
        let n = encode_frame(KIND_OPEN, 0, 11, &[], &mut f).unwrap();
        rx.extend_from_slice(&f[..n]);
        let req = b"GET /_app/immutable/bundle.js HTTP/1.1\r\nAccept-Encoding: gzip\r\n\r\n";
        let n = encode_frame(KIND_DATA, 0, 11, req, &mut f).unwrap();
        rx.extend_from_slice(&f[..n]);

        let mut wire = Vec::new();
        srv.feed_bytes(&rx, &node, &mut engine, ui, &mut scratch, &mut |b| wire.extend_from_slice(b));
        assert!(srv.has_pending_static_tx());

        let mut ticks = 0usize;
        while srv.has_pending_static_tx() {
            let sent = srv.pump_static_assets(ui, &mut |b| wire.extend_from_slice(b));
            assert!(sent > 0 && sent <= 2048);
            ticks += 1;
            assert!(ticks <= 8);
        }
        assert_eq!(ticks, 4);

        let mut dec = FrameDecoder::new();
        let mut resp = Vec::new();
        let mut closed = false;
        for &b in &wire {
            if let Some(fv) = dec.push_byte(b) {
                assert_eq!(fv.stream_id, 11);
                if fv.kind == KIND_DATA {
                    resp.extend_from_slice(fv.payload);
                } else if fv.kind == KIND_CLOSE {
                    closed = true;
                }
            }
        }
        assert!(closed);
        let split = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        assert_eq!(&resp[split + 4..], &LARGE_JS[..]);
    }

    #[test]
    fn dynamic_graph_catalog_templates_crud_plan_rollback_and_hot_swap() {
        use graph::{SearchMode, VisionWorkload};

        let (node, mut engine) = sample_stack();
        let mut out = [0u8; 8192];

        // 1. GET /v1/catalog fits cleanly under 8 KiB and exposes real MCU nodes
        let req = parse_http_request(b"GET /v1/catalog HTTP/1.1\r\nHost: mcu\r\n\r\n").unwrap();
        let RouteOutcome::Response(n) = handle_request(&req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("catalog");
        };
        assert!(n < 8192, "catalog must fit in 8 KiB MCU buffer (got {n})");
        let cat = core::str::from_utf8(&out[..n]).unwrap();
        assert!(cat.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(cat.contains("\"format\":\"helios.node-catalog\""));
        assert!(cat.contains("\"eidos:detectors.apriltag_tracked\""));
        assert!(cat.contains("\"styx:color.mask_blobs\""));
        assert!(cat.contains("\"styx:overlay.ar_cube_3d\""));

        // 2. GET /v1/pipelines/templates fits cleanly under 8 KiB
        let req = parse_http_request(b"GET /v1/pipelines/templates HTTP/1.1\r\nHost: mcu\r\n\r\n").unwrap();
        let RouteOutcome::Response(n) = handle_request(&req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("templates");
        };
        assert!(n < 8192, "templates must fit in 8 KiB MCU buffer (got {n})");
        let tpl = core::str::from_utf8(&out[..n]).unwrap();
        assert!(tpl.contains("\"mcu-apriltag-ar-3d\""));
        assert!(tpl.contains("\"mcu-color-blobs\""));
        assert!(tpl.contains("\"format\":\"daedalus.graph\""));

        // 3. POST /v1/pipelines with a custom Daedalus DAG (Color Blobs + HUD) hot-swaps ActiveGraphPlan!
        let create_body = concat!(
            "{\"id\":\"custom-blobs\",\"name\":\"Live Orange Blobs\",\"enabled\":true,\"search_mode\":\"full\",",
            "\"graph\":{\"format\":\"daedalus.graph\",\"schema_version\":1,\"requires\":[],\"graph\":{",
            "\"nodes\":[",
            "{\"id\":\"io.host_bridge\",\"label\":\"cam\",\"inputs\":[\"detections\"],\"outputs\":[\"frame\"],\"const_inputs\":[]},",
            "{\"id\":\"styx:color.mask_blobs\",\"label\":\"orange\",\"inputs\":[\"frame\"],\"outputs\":[\"detections\"],\"const_inputs\":[[\"hue_min\",{\"type\":\"Int\",\"value\":5}],[\"hue_max\",{\"type\":\"Int\",\"value\":28}],[\"sat_min\",{\"type\":\"Int\",\"value\":120}]]},",
            "{\"id\":\"styx:overlay.tag_hud\",\"label\":\"hud\",\"inputs\":[\"frame\",\"detections\"],\"outputs\":[\"frame\"],\"const_inputs\":[[\"enabled\",{\"type\":\"Bool\",\"value\":true}]]}",
            "],",
            "\"edges\":[",
            "{\"from\":{\"node\":0,\"port\":\"frame\"},\"to\":{\"node\":1,\"port\":\"frame\"}},",
            "{\"from\":{\"node\":1,\"port\":\"detections\"},\"to\":{\"node\":0,\"port\":\"detections\"}},",
            "{\"from\":{\"node\":0,\"port\":\"frame\"},\"to\":{\"node\":2,\"port\":\"frame\"}},",
            "{\"from\":{\"node\":1,\"port\":\"detections\"},\"to\":{\"node\":2,\"port\":\"detections\"}}",
            "]}}}"
        );
        let mut raw_req = std::vec::Vec::new();
        raw_req.extend_from_slice(b"POST /v1/pipelines HTTP/1.1\r\nHost: mcu\r\nContent-Length: ");
        raw_req.extend_from_slice(std::format!("{}\r\n\r\n", create_body.len()).as_bytes());
        raw_req.extend_from_slice(create_body.as_bytes());
        let req = parse_http_request(&raw_req).unwrap();
        let RouteOutcome::Response(n) = handle_request(&req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("create");
        };
        let resp = core::str::from_utf8(&out[..n]).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "resp={resp}");
        assert!(resp.contains("\"id\":\"custom-blobs\""));
        assert!(engine.take_graph_dirty());
        let plan = engine.active_graph_plan();
        assert_eq!(plan.workload, VisionWorkload::ColorBlobs);
        assert_eq!(plan.search_mode, SearchMode::Full);
        assert_eq!(plan.hue_min, 5);
        assert_eq!(plan.hue_max, 28);
        assert_eq!(plan.sat_min, 120);
        assert!(plan.overlay_hud);
        assert!(!plan.overlay_ar_cube);
        assert_eq!(plan.topo_len, 3);

        // 4. GET /v1/pipelines/custom-blobs/plan returns valid helios.engine.plan.v1
        let req = parse_http_request(b"GET /v1/pipelines/custom-blobs/plan HTTP/1.1\r\nHost: mcu\r\n\r\n").unwrap();
        let RouteOutcome::Response(n) = handle_request(&req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("plan");
        };
        let plan_json = core::str::from_utf8(&out[..n]).unwrap();
        assert!(plan_json.contains("\"format\":\"helios.engine.plan.v1\""));
        assert!(plan_json.contains("\"transport\":\"zero_copy_sram\""));

        // 5. PUT /v1/pipelines/custom-blobs switches it to ArUco 4x4 template -> rev 2, then rollback -> rev 1!
        let put_body = b"{\"template_id\":\"mcu-aruco-4x4\",\"tag_size_mm\":165}";
        let mut raw_req = std::vec::Vec::new();
        raw_req.extend_from_slice(b"PUT /v1/pipelines/custom-blobs HTTP/1.1\r\nHost: mcu\r\nContent-Length: ");
        raw_req.extend_from_slice(std::format!("{}\r\n\r\n", put_body.len()).as_bytes());
        raw_req.extend_from_slice(put_body);
        let req = parse_http_request(&raw_req).unwrap();
        let RouteOutcome::Response(n) = handle_request(&req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("put");
        };
        let resp = core::str::from_utf8(&out[..n]).unwrap();
        assert!(resp.contains("\"revision\":2"), "resp={resp}");
        assert!(engine.take_graph_dirty());
        assert_eq!(engine.active_graph_plan().workload, VisionWorkload::Aruco);
        assert_eq!(engine.active_graph_plan().tag_size_mm, 165);
        assert!(engine.active_graph_plan().solve_pose);
        assert!(engine.active_graph_plan().overlay_ar_cube);

        // Rollback to rev 1 (ColorBlobs)
        let req = parse_http_request(b"POST /v1/pipelines/custom-blobs/rollback HTTP/1.1\r\nHost: mcu\r\n\r\n").unwrap();
        let RouteOutcome::Response(n) = handle_request(&req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("rollback");
        };
        let resp = core::str::from_utf8(&out[..n]).unwrap();
        assert!(resp.contains("\"revision\":1"), "resp={resp}");
        assert_eq!(engine.active_graph_plan().workload, VisionWorkload::ColorBlobs);

        // 6. Reject cyclic DAG fail-closed with 400 Bad Request
        let bad_cycle = concat!(
            "{\"id\":\"bad\",\"graph\":{\"graph\":{\"nodes\":[",
            "{\"id\":\"styx:filter.sobel_edges\"},{\"id\":\"styx:overlay.tag_hud\"}],",
            "\"edges\":[{\"from\":{\"node\":0,\"port\":\"frame\"},\"to\":{\"node\":1,\"port\":\"frame\"}},",
            "{\"from\":{\"node\":1,\"port\":\"frame\"},\"to\":{\"node\":0,\"port\":\"frame\"}}]}}}"
        );
        let mut raw_req = std::vec::Vec::new();
        raw_req.extend_from_slice(b"POST /v1/pipelines HTTP/1.1\r\nHost: mcu\r\nContent-Length: ");
        raw_req.extend_from_slice(std::format!("{}\r\n\r\n", bad_cycle.len()).as_bytes());
        raw_req.extend_from_slice(bad_cycle.as_bytes());
        let req = parse_http_request(&raw_req).unwrap();
        let RouteOutcome::Response(n) = handle_request(&req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("cycle");
        };
        let resp = core::str::from_utf8(&out[..n]).unwrap();
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"), "resp={resp}");
        assert!(resp.contains("cycle"));

        // 7. DELETE /v1/pipelines/custom-blobs returns 204 No Content and falls back cleanly
        let req = parse_http_request(b"DELETE /v1/pipelines/custom-blobs HTTP/1.1\r\nHost: mcu\r\n\r\n").unwrap();
        let RouteOutcome::Response(n) = handle_request(&req, &node, &mut engine, StaticUiBundle::empty(), &mut out) else {
            panic!("delete");
        };
        let resp = core::str::from_utf8(&out[..n]).unwrap();
        assert!(resp.starts_with("HTTP/1.1 204 No Content\r\n"));
        assert_eq!(engine.pipelines.active().id.as_str(), "mcu-apriltag-16h5");
        assert!(engine.pipeline_enabled, "fallback pipeline must be re-enabled after deleting active pipeline");
        assert!(engine.active_graph_plan().enabled, "fallback ActiveGraphPlan must stay running");
    }

    #[test]
    fn frame_splitter_handles_multiplexed_bytes_corrupt_headers_and_stale_timeout() {
        let mut splitter = tunnel::FrameSplitter::<256>::new();
        assert!(splitter.is_empty());

        // Non-HMCU out-of-band bytes pass through as false.
        let mut oob = std::vec::Vec::new();
        for &b in b"QKF" {
            if !splitter.push_byte(b, 100) {
                oob.push(b);
            }
        }
        assert_eq!(&oob, b"QKF");
        assert!(!splitter.has_complete_frame());

        // Encode two valid HMCU frames whose payloads contain OOB trigger bytes ('Q', 'K', 'F').
        let mut f1 = [0u8; 64];
        let n1 = tunnel::encode_frame(tunnel::KIND_PING, 0, 1, b"QKF-one", &mut f1).unwrap();
        let mut f2 = [0u8; 64];
        let n2 = tunnel::encode_frame(tunnel::KIND_PING, 0, 2, b"QKF-two", &mut f2).unwrap();

        for &b in &f1[..n1] {
            let consumed = splitter.push_byte(b, 200);
            // First 3 magic bytes ('H','M','C') do not match yet, 4th ('U') and all payload/CRC bytes are consumed.
            let _ = consumed;
        }
        assert!(splitter.has_complete_frame());

        // Start a partial frame, then let it expire after 200 ms: first complete frame must remain intact.
        for &b in &f2[..8] {
            splitter.push_byte(b, 300);
        }
        splitter.expire_stale_partial(600_000, 200_000);
        assert!(splitter.has_complete_frame());

        // Push a corrupt header with oversized payload length (> MAX_FRAME_PAYLOAD): dropped immediately.
        let corrupt = [b'H', b'M', b'C', b'U', 1, 0, 0, 0, 0xFF, 0xFF];
        for &b in &corrupt {
            splitter.push_byte(b, 600_100);
        }
        // Push second valid frame.
        for &b in &f2[..n2] {
            splitter.push_byte(b, 600_200);
        }

        let mut out = [0u8; 64];
        assert_eq!(splitter.take_one_frame(&mut out), Some(n1));
        assert_eq!(&out[..n1], &f1[..n1]);
        assert_eq!(splitter.take_one_frame(&mut out), Some(n2));
        assert_eq!(&out[..n2], &f2[..n2]);
        assert_eq!(splitter.take_one_frame(&mut out), None);
        assert!(splitter.is_empty());
    }
}
