//! Host runner for the `#![no_std]` `helios-mcu` crate.
//!
//! Loads the real HeliOS Svelte 5 static UI (`ui/build`, preferring `.gz` precompressed twins)
//! into `StaticUiBundle` and serves it alongside the `#![no_std]` `/v1/*` API + WebSocket + SSE
//! over a minimal `std::net::TcpListener` (no `axum`, no `tokio`, no `orion-node`, no `lemnosd`).

#[cfg(feature = "std")]
fn main() -> std::io::Result<()> {
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use helios_mcu::{
        api::{MJPEG_HEADERS, RouteOutcome, SSE_HEADERS, handle_request, parse_http_request, write_live_ws_tick_json, write_sse_heartbeat, write_static_asset_headers},
        engine::{McuEngine, PipelineLatency, TagObservation},
        node::{McuNode, McuPeripheral, NodeIdentity, PeripheralKind, SystemMetrics},
        ui::{ContentEncoding, StaticUiBundle, UiAsset, content_type_for_path},
        ws,
    };

    let bind = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:5808".to_string());
    let ui_dir = std::env::args().nth(2).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../../ui/build"));

    // Load real HeliOS Svelte 5 UI static files (preferring `.gz` twins, matching Flash bundle).
    let mut owned_assets: Vec<(String, &'static str, ContentEncoding, bool, Vec<u8>)> = Vec::new();
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, &'static str, ContentEncoding, bool, Vec<u8>)>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
                continue;
            }
            let Some(rel) = path.strip_prefix(root).ok().and_then(|p| p.to_str()) else {
                continue;
            };
            if rel.ends_with(".gz") || rel.ends_with(".br") {
                continue;
            }
            let url_path = format!("/{}", rel.replace('\\', "/"));
            let ctype = content_type_for_path(&url_path);
            let immutable = url_path.contains("/_app/immutable/");
            let gz_path = PathBuf::from(format!("{}.gz", path.display()));
            if let Ok(bytes) = std::fs::read(&gz_path) {
                out.push((url_path.clone(), ctype, ContentEncoding::Gzip, immutable, bytes));
            }
            if let Ok(bytes) = std::fs::read(&path) {
                out.push((url_path, ctype, ContentEncoding::Identity, immutable, bytes));
            }
        }
    }
    walk(&ui_dir, &ui_dir, &mut owned_assets);
    let gz_total: usize = owned_assets.iter().filter(|a| a.2 == ContentEncoding::Gzip).map(|a| a.4.len()).sum();
    println!("[helios-mcu] loaded {} asset entries from {} (gzip-only Flash footprint = {} bytes / {} KiB)", owned_assets.len(), ui_dir.display(), gz_total, gz_total / 1024);

    let leaked: &'static [(String, &'static str, ContentEncoding, bool, Vec<u8>)] = Box::leak(owned_assets.into_boxed_slice());
    let ui_slice: &'static [UiAsset<'static>] = Box::leak(
        leaked.iter().map(|(p, ct, enc, imm, body)| UiAsset { path: p.as_str(), content_type: ct, encoding: *enc, immutable: *imm, body: body.as_slice() }).collect::<Vec<_>>().into_boxed_slice(),
    );
    let ui_bundle = StaticUiBundle::new(ui_slice);

    let mut node = McuNode::new(NodeIdentity::new("mcu-p4-01", "helios-mcu-p4", "esp32-p4-vision", "5CF7193675", "riscv32imafc"));
    node.metrics = SystemMetrics {
        at_ms: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64),
        uptime_s: 120,
        core_permille: [680, 420],
        core_count: 2,
        sram_total_bytes: 512 * 1024,
        sram_used_bytes: 265 * 1024,
        psram_total_bytes: 32 * 1024 * 1024,
        psram_used_bytes: 8 * 1024 * 1024,
        temp_c_x10: Some(665),
        orion_peers_ready: 4,
        orion_revision: 1,
    };
    node.register_peripheral(McuPeripheral::new("touch0", "Touch Controller", "gt911", PeripheralKind::Touch, true));
    node.register_peripheral(McuPeripheral::new("eth0", "100M PoE Ethernet PHY", "ip101", PeripheralKind::NetworkPhy, true));
    node.push_log(node.metrics.at_ms, "info", "helios-mcu", "HeliOS #![no_std] MCU runtime online");

    let mut engine = McuEngine::new("capture_device_mcu_csi0", "MCU MIPI-CSI Camera", 1280, 720, "mcu-apriltag-16h5", "AprilTag 16h5 (MCU no_std)", "apriltag_16h5");
    engine.publish_tick(
        node.metrics.at_ms * 1_000_000,
        PipelineLatency {
            fps_x10: 515,
            det_avg_us: 1450,
            det_p50_us: 1380,
            det_p90_us: 1720,
            det_p99_us: 2100,
            det_max_us: 2400,
            loop_avg_us: 19_400,
            isp_us: 6800,
            ticks_processed: 1000,
            ticks_failed: 0,
        },
        &[TagObservation { id: 3, hamming: 0, rotation: 0, corners_x10: [(370, 180), (570, 150), (590, 350), (390, 390)], translation_mm: Some((-120, 40, 1200)), quat_x1000: Some((1000, 0, 0, 0)) }],
    );

    let shared = Arc::new(Mutex::new((node, engine)));
    let listener = TcpListener::bind(&bind)?;
    println!("[helios-mcu] serving real HeliOS UI + #![no_std] /v1 API on http://{bind}/");

    fn serve_conn(mut stream: TcpStream, shared: Arc<Mutex<(McuNode, McuEngine)>>, ui: StaticUiBundle<'static>) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut rx = [0u8; 4096];
        let Ok(n) = stream.read(&mut rx) else { return };
        if n == 0 {
            return;
        }
        let Some(req) = parse_http_request(&rx[..n]) else { return };
        let mut out = [0u8; 16384];
        let outcome = {
            let mut guard = shared.lock().expect("state");
            let (ref node, ref mut engine) = *guard;
            handle_request(&req, node, engine, ui, &mut out)
        };
        match outcome {
            RouteOutcome::Response(len) => {
                let _ = stream.write_all(&out[..len]);
            }
            RouteOutcome::StaticAsset { asset, head_only } => {
                let hdr_len = write_static_asset_headers(asset, &mut out);
                let _ = stream.write_all(&out[..hdr_len]);
                if !head_only {
                    let _ = stream.write_all(asset.body);
                }
            }
            RouteOutcome::MjpegStream => {
                let _ = stream.write_all(MJPEG_HEADERS);
            }
            RouteOutcome::SseEvents => {
                if stream.write_all(SSE_HEADERS).is_err() {
                    return;
                }
                loop {
                    let len = {
                        let guard = shared.lock().expect("state");
                        write_sse_heartbeat(&guard.0, &guard.1, &mut out)
                    };
                    if stream.write_all(&out[..len]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            RouteOutcome::WebSocketPreview { upgrade_len } => {
                let _ = stream.write_all(&out[..upgrade_len]);
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    if let Some(flen) = ws::write_server_frame(0xA, &[], &mut out)
                        && stream.write_all(&out[..flen]).is_err()
                    {
                        break;
                    }
                }
            }
            RouteOutcome::WebSocketLive { upgrade_len } => {
                if stream.write_all(&out[..upgrade_len]).is_err() {
                    return;
                }
                let mut payload = [0u8; 4096];
                loop {
                    let plen = {
                        let guard = shared.lock().expect("state");
                        write_live_ws_tick_json(&guard.1, &mut payload)
                    };
                    if let Some(flen) = ws::write_server_frame(0x1, &payload[..plen], &mut out)
                        && stream.write_all(&out[..flen]).is_err()
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
    }

    for conn in listener.incoming().flatten() {
        let state = Arc::clone(&shared);
        std::thread::spawn(move || serve_conn(conn, state, ui_bundle));
    }
    Ok(())
}

#[cfg(not(feature = "std"))]
fn main() {}
