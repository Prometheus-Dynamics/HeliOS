//! `#![no_std]` zero-allocation HeliOS `/v1/*` HTTP/1.1 + WebSocket + MJPEG + Static Svelte UI router.
//!
//! Speaks the exact HTTP/JSON/WebSocket contract expected by the real HeliOS Svelte 5 web UI
//! (`ui/build`), backed directly by [`McuNode`] + [`McuEngine`] + [`StaticUiBundle`] with zero
//! Linux dependencies (`std`, `tokio`, `axum`, Unix sockets, or heap allocation).

use crate::{
    engine::{CameraCalibration, CameraControlPatch, McuEngine, PipelineConfigPatch},
    graph::{StoredPipeline, parse_binding_resource_id, parse_pipeline_spec, write_catalog_json, write_daedalus_graph_json, write_pipeline_plan_json, write_revisions_json, write_templates_json},
    json::{BufWriter, FixedStr},
    node::McuNode,
    ui::{StaticUiBundle, UiAsset},
    ws,
};

/// Parsed HTTP/1.1 request slice (zero copy, borrows directly from RX buffer).
#[derive(Clone, Copy, Debug)]
pub struct HttpRequest<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub accept_encoding: &'a str,
    pub ws_key: Option<&'a str>,
    pub body: &'a [u8],
}

/// Outcome of routing one HTTP request through [`handle_request`].
#[derive(Clone, Copy, Debug)]
pub enum RouteOutcome<'a> {
    /// Complete HTTP response (headers + body) already written into `out[..len]`.
    Response(usize),
    /// Static UI file from Flash: caller writes HTTP headers from `write_static_asset_headers`
    /// followed by `asset.body` (zero-copy direct from Flash!).
    StaticAsset { asset: &'a UiAsset<'a>, head_only: bool },
    /// Client requested `GET /v1/cameras/{id}/preview` MJPEG stream (caller writes
    /// `MJPEG_HEADERS` then loops writing `write_mjpeg_frame_header` + JPEG bytes).
    MjpegStream,
    /// Client requested `GET /v1/events` SSE stream (caller writes `SSE_HEADERS` and heartbeats).
    SseEvents,
    /// Client requested `GET /v1/live/ws` WebSocket upgrade: HTTP 101 response written into
    /// `out[..upgrade_len]`, then caller streams `ws::write_server_frame(0x1, ...)` ticks!
    WebSocketLive { upgrade_len: usize },
    /// Client requested `GET /v1/cameras/{id}/preview/ws` WebSocket upgrade: HTTP 101 response
    /// written into `out[..upgrade_len]`, then caller streams SPV1 binary JPEG frames (`0x2`).
    WebSocketPreview { upgrade_len: usize },
}

/// Standard HTTP response headers for `GET /v1/cameras/{id}/preview` MJPEG streams.
pub const MJPEG_HEADERS: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: multipart/x-mixed-replace; boundary=frame\r\n\
Cache-Control: no-store\r\n\
Connection: close\r\n\r\n";

/// Standard HTTP response headers for `GET /v1/events` Server-Sent Events streams.
pub const SSE_HEADERS: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: text/event-stream\r\n\
Cache-Control: no-cache\r\n\
Connection: keep-alive\r\n\r\n";

/// Parses an HTTP/1.1 request head + optional body out of `raw` with zero allocation.
pub fn parse_http_request(raw: &[u8]) -> Option<HttpRequest<'_>> {
    let head_end = find_subslice(raw, b"\r\n\r\n")?;
    let head = core::str::from_utf8(&raw[..head_end]).ok()?;
    let body = &raw[head_end + 4..];

    let mut lines = head.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_ascii_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let path = target.split('?').next().unwrap_or(target);

    let mut accept_encoding = "";
    let mut ws_key = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let n = name.trim();
            let v = value.trim();
            if n.eq_ignore_ascii_case("accept-encoding") {
                accept_encoding = v;
            } else if n.eq_ignore_ascii_case("sec-websocket-key") {
                ws_key = Some(v);
            }
        }
    }
    Some(HttpRequest { method, path, accept_encoding, ws_key, body })
}

/// Writes the HTTP/1.1 response headers for a [`UiAsset`] into `out`, returning header length.
/// Caller then streams `asset.body` straight from Flash (unless `head_only` is true).
pub fn write_static_asset_headers(asset: &UiAsset<'_>, out: &mut [u8]) -> usize {
    let mut w = BufWriter::new(out);
    w.push_bytes(b"HTTP/1.1 200 OK\r\nContent-Type: ");
    w.push_str(asset.content_type);
    w.push_bytes(b"\r\nContent-Length: ");
    w.push_u32(asset.body.len() as u32);
    w.push_bytes(b"\r\nVary: accept-encoding\r\n");
    if let Some(enc) = asset.encoding.header_value() {
        w.push_bytes(b"Content-Encoding: ");
        w.push_str(enc);
        w.push_bytes(b"\r\n");
    }
    if asset.immutable {
        w.push_bytes(b"Cache-Control: public, max-age=31536000, immutable\r\n");
    } else {
        w.push_bytes(b"Cache-Control: no-cache\r\n");
    }
    w.push_bytes(b"Connection: close\r\n\r\n");
    w.len()
}

/// Writes one multipart MJPEG part header for a JPEG frame of `jpeg_len` bytes.
pub fn write_mjpeg_part_header(jpeg_len: usize, out: &mut [u8]) -> usize {
    let mut w = BufWriter::new(out);
    w.push_bytes(b"--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ");
    w.push_u32(jpeg_len as u32);
    w.push_bytes(b"\r\n\r\n");
    w.len()
}

/// Routes a parsed HTTP request against `node`, `engine`, and `ui`, writing any API response
/// into `out` (and returning streaming/static outcomes for zero-copy streaming).
pub fn handle_request<'a>(req: &HttpRequest<'_>, node: &McuNode, engine: &mut McuEngine, ui: StaticUiBundle<'a>, out: &mut [u8]) -> RouteOutcome<'a> {
    let path = req.path;
    let is_get = req.method == "GET";
    let is_head = req.method == "HEAD";

    // Streaming endpoints first
    if is_get && path == "/v1/live/ws" {
        if let Some(key) = req.ws_key {
            let n = ws::write_upgrade_response(key, out);
            return RouteOutcome::WebSocketLive { upgrade_len: n };
        }
        return RouteOutcome::Response(write_json_error(400, "missing Sec-WebSocket-Key", out));
    }
    if is_get && (path == "/v1/events" || path == "/v1/logs/stream") {
        return RouteOutcome::SseEvents;
    }
    if is_get && path.starts_with("/v1/cameras/") && path.ends_with("/preview/ws") {
        if let Some(key) = req.ws_key {
            let n = ws::write_upgrade_response(key, out);
            return RouteOutcome::WebSocketPreview { upgrade_len: n };
        }
        return RouteOutcome::Response(write_json_error(400, "missing Sec-WebSocket-Key", out));
    }
    if is_get && path.starts_with("/v1/cameras/") && path.ends_with("/preview") {
        return RouteOutcome::MjpegStream;
    }

    // Core HeliOS `/v1/*` JSON REST API
    if path == "/v1" || path.starts_with("/v1/") {
        if is_get && path == "/v1/health" {
            return RouteOutcome::Response(write_json_ok(out, |w| {
                let status = if engine.fault.is_fault() { "degraded" } else { "ok" };
                w.push_str("{\"service\":\"helios-api\",\"status\":");
                w.push_json_str(status);
                w.push_str(",\"api_version\":\"v1\",\"version\":");
                w.push_json_str(node.identity.firmware_version.as_str());
                w.push_str(",\"runtime\":\"no_std\"");
                if let Some(code) = engine.fault.code() {
                    w.push_str(",\"fault\":");
                    w.push_json_str(code);
                    if let Some(msg) = engine.active_fault_message() {
                        w.push_str(",\"fault_detail\":");
                        w.push_json_str(msg);
                    }
                }
                w.push_byte(b'}');
            }));
        }
        if is_get && path == "/v1/auth/status" {
            return RouteOutcome::Response(write_json_ok(out, |w| {
                w.push_str("{\"mode\":\"open\",\"authenticated\":true,\"via\":\"open\"}");
            }));
        }
        if is_get && path == "/v1/device" {
            return RouteOutcome::Response(write_json_ok(out, |w| write_device_json(node, w)));
        }
        if is_get && path == "/v1/device/setup" {
            return RouteOutcome::Response(write_json_ok(out, |w| w.push_str("{\"onboarded\":true}")));
        }
        if is_get && path == "/v1/device/identities" {
            return RouteOutcome::Response(write_json_ok(out, |w| w.push_str("{}")));
        }
        if is_get && path == "/v1/device/nt4" {
            return RouteOutcome::Response(write_json_ok(out, |w| {
                w.push_str("{\"settings\":{\"enabled\":false,\"team\":null,\"server\":null,\"port\":5810,\"prefix\":\"/helios\",\"board\":\"\"},\"topics\":\"/helios/");
                w.push_str(node.identity.hostname.as_str());
                w.push_str("\",\"effective\":{\"team\":{\"value\":null,\"source\":\"none\"},\"nt4_server\":{\"value\":null,\"source\":\"none\"}},\"controller\":null,\"server\":null,\"connected\":false,\"engine_reporting\":false}");
            }));
        }
        if is_get && path == "/v1/identity" {
            return RouteOutcome::Response(write_json_ok(out, |w| write_identity_json(node, w)));
        }
        if is_get && path == "/v1/metrics" {
            return RouteOutcome::Response(write_json_ok(out, |w| write_metrics_json(node, engine, w)));
        }
        if is_get && path == "/v1/system/services" {
            return RouteOutcome::Response(write_json_ok(out, |w| write_services_json(node, engine, w)));
        }
        if is_get && path == "/v1/system/processes" {
            return RouteOutcome::Response(write_json_ok(out, |w| w.push_str("[]")));
        }
        if is_get && path == "/v1/peers" {
            return RouteOutcome::Response(write_json_ok(out, |w| {
                w.push_str("{\"security\":\"open\",\"cluster\":null,\"peers\":[]}");
            }));
        }
        if is_get && path == "/v1/plugins" {
            return RouteOutcome::Response(write_json_ok(out, |w| {
                w.push_str("{\"engine_running\":true,\"plugins\":[\"helios.mcu\",\"eidos.nostd\",\"styx.simd\"]}");
            }));
        }
        if is_get && (path == "/v1/resources" || path == "/v1/peripherals") {
            return RouteOutcome::Response(write_json_ok(out, |w| write_resources_json(node, engine, w)));
        }
        if is_get && path == "/v1/recordings" {
            return RouteOutcome::Response(write_json_ok(out, |w| {
                w.push_str("{\"active\":null,\"stored\":[],\"storage\":null,\"storage_error\":null,\"rings\":[]}");
            }));
        }
        if is_get && path == "/v1/logs" {
            return RouteOutcome::Response(write_json_ok(out, |w| write_logs_json(node, w)));
        }
        if is_get && path == "/v1/field-layouts" {
            return RouteOutcome::Response(write_json_ok(out, |w| {
                w.push_str("{\"layouts\":[{\"builtin\":true,\"format\":\"fmap\",\"id\":\"mcu-bench\",\"length_m\":4.0,\"name\":\"MCU Bench\",\"saved_at_ms\":0,\"selected\":true,\"tag_ids\":[3,5,6,7,8],\"tags\":5,\"width_m\":4.0}],\"selected\":\"mcu-bench\"}");
            }));
        }
        if is_get && path.starts_with("/v1/field-layouts/") {
            return RouteOutcome::Response(write_json_ok(out, |w| {
                w.push_str("{\"builtin\":true,\"format\":\"fmap\",\"id\":\"mcu-bench\",\"name\":\"MCU Bench\",\"length_m\":4.0,\"width_m\":4.0,\"known_tags\":[]}");
            }));
        }
        if is_get && path == "/v1/update/status" {
            return RouteOutcome::Response(write_json_ok(out, |w| {
                w.push_str("{\"phase\":\"idle\",\"stage\":\"idle\",\"progress_percent\":null,\"last_error\":null,\"updater_available\":false,\"slots\":{\"active\":\"a\",\"staged\":null,\"layout\":\"mcu\",\"default\":\"a\",\"previous\":null,\"trial\":null,\"free_bytes\":null,\"reserve_bytes\":null,\"installed\":[]},\"version_active\":");
                w.push_json_str(node.identity.firmware_version.as_str());
                w.push_str(",\"version_staged\":null,\"task\":null,\"reboot_waiting\":null}");
            }));
        }
        if is_get && path == "/v1/catalog" {
            return RouteOutcome::Response(write_json_ok(out, write_catalog_json));
        }
        if is_get && path == "/v1/cameras" {
            return RouteOutcome::Response(write_json_ok(out, |w| {
                w.push_byte(b'[');
                write_camera_json(node, engine, w);
                w.push_byte(b']');
            }));
        }
        if path.starts_with("/v1/cameras/") {
            if is_get && path.ends_with("/settings") {
                return RouteOutcome::Response(write_json_ok(out, |w| write_camera_settings_json(engine, w)));
            }
            if req.method == "PATCH" && path.ends_with("/settings") {
                let patch = parse_control_patch(req.body);
                engine.apply_control_patch(patch);
                return RouteOutcome::Response(write_json_ok(out, |w| write_camera_settings_json(engine, w)));
            }
            if is_get && path.ends_with("/calibration") {
                return RouteOutcome::Response(write_json_ok(out, |w| write_calibration_json(engine, w)));
            }
            if req.method == "PUT" && path.ends_with("/calibration") {
                let cal = parse_calibration_update(req.body, engine.calibration);
                engine.apply_calibration(cal);
                return RouteOutcome::Response(write_json_ok(out, |w| write_calibration_json(engine, w)));
            }
            if is_get && path.ends_with("/status") {
                return RouteOutcome::Response(write_json_ok(out, |w| write_camera_status_json(engine, w)));
            }
            if is_get {
                return RouteOutcome::Response(write_json_ok(out, |w| write_camera_json(node, engine, w)));
            }
        }
        if is_get && path == "/v1/pipelines/templates" {
            return RouteOutcome::Response(write_json_ok(out, write_templates_json));
        }
        if is_get && path == "/v1/pipelines" {
            return RouteOutcome::Response(write_json_ok(out, |w| {
                w.push_byte(b'[');
                for (i, p) in engine.pipelines.iter().enumerate() {
                    if i > 0 {
                        w.push_byte(b',');
                    }
                    write_stored_pipeline_json(node, engine, p, w);
                }
                w.push_byte(b']');
            }));
        }
        if req.method == "POST" && path == "/v1/pipelines" {
            let spec = parse_pipeline_spec(req.body);
            return match engine.create_pipeline(spec) {
                Ok(created) => RouteOutcome::Response(write_json_ok(out, |w| write_stored_pipeline_json(node, engine, &created, w))),
                Err(msg) => RouteOutcome::Response(write_json_error(400, msg, out)),
            };
        }
        if let Some(rest) = path.strip_prefix("/v1/pipelines/") {
            let (pid, tail) = match rest.find('/') {
                Some(i) => (&rest[..i], &rest[i..]),
                None => (rest, ""),
            };
            if is_get && tail == "/plan" {
                return match engine.pipelines.get(pid) {
                    Some(p) => RouteOutcome::Response(write_json_ok(out, |w| write_pipeline_plan_json(p, w))),
                    None => RouteOutcome::Response(write_json_error(404, "pipeline not found", out)),
                };
            }
            if is_get && tail == "/revisions" {
                return match engine.pipelines.get(pid) {
                    Some(p) => RouteOutcome::Response(write_json_ok(out, |w| write_revisions_json(p, w))),
                    None => RouteOutcome::Response(write_json_error(404, "pipeline not found", out)),
                };
            }
            if req.method == "POST" && (tail == "/start" || tail == "/restart") {
                return match engine.set_pipeline_running(pid, true) {
                    Ok(p) => RouteOutcome::Response(write_json_ok(out, |w| write_stored_pipeline_json(node, engine, &p, w))),
                    Err(msg) => RouteOutcome::Response(write_json_error(404, msg, out)),
                };
            }
            if req.method == "POST" && tail == "/stop" {
                return match engine.set_pipeline_running(pid, false) {
                    Ok(p) => RouteOutcome::Response(write_json_ok(out, |w| write_stored_pipeline_json(node, engine, &p, w))),
                    Err(msg) => RouteOutcome::Response(write_json_error(404, msg, out)),
                };
            }
            if req.method == "POST" && tail == "/rollback" {
                return match engine.rollback_pipeline(pid) {
                    Ok(p) => RouteOutcome::Response(write_json_ok(out, |w| write_stored_pipeline_json(node, engine, &p, w))),
                    Err(msg) => RouteOutcome::Response(write_json_error(400, msg, out)),
                };
            }
            if req.method == "PUT" && tail.starts_with("/bindings/") {
                let Some(res_id) = parse_binding_resource_id(req.body) else {
                    return RouteOutcome::Response(write_json_error(400, "missing resource_id in binding", out));
                };
                return match engine.bind_pipeline_camera(pid, res_id) {
                    Ok(p) => RouteOutcome::Response(write_json_ok(out, |w| write_stored_pipeline_json(node, engine, &p, w))),
                    Err(msg) => RouteOutcome::Response(write_json_error(404, msg, out)),
                };
            }
            if tail.is_empty() && (req.method == "PATCH" || req.method == "PUT") {
                let spec = parse_pipeline_spec(req.body);
                return match engine.update_pipeline(pid, spec) {
                    Ok(p) => RouteOutcome::Response(write_json_ok(out, |w| write_stored_pipeline_json(node, engine, &p, w))),
                    Err(msg) => {
                        let code = if msg == "pipeline not found" { 404 } else { 400 };
                        RouteOutcome::Response(write_json_error(code, msg, out))
                    }
                };
            }
            if tail.is_empty() && req.method == "DELETE" {
                return match engine.delete_pipeline(pid) {
                    Ok(()) => RouteOutcome::Response(write_no_content(out)),
                    Err(msg) => {
                        let code = if msg == "pipeline not found" { 404 } else { 400 };
                        RouteOutcome::Response(write_json_error(code, msg, out))
                    }
                };
            }
            if tail.is_empty() && is_get {
                return match engine.pipelines.get(pid) {
                    Some(p) => RouteOutcome::Response(write_json_ok(out, |w| write_stored_pipeline_json(node, engine, p, w))),
                    None => RouteOutcome::Response(write_json_error(404, "pipeline not found", out)),
                };
            }
        }
        if is_get && path == "/v1/outputs" {
            return RouteOutcome::Response(write_json_ok(out, |w| write_outputs_json(engine, w)));
        }
        if req.method == "POST" && path == "/v1/logs/client" {
            return RouteOutcome::Response(write_json_ok(out, |w| w.push_str("{\"accepted\":true}")));
        }
        return RouteOutcome::Response(write_json_error(404, "route not found on helios-mcu", out));
    }

    // Static HeliOS Svelte 5 UI assets from Flash (matching `helios-api::ui::fallback`).
    if (is_get || is_head)
        && let Some(asset) = ui.resolve(path, req.accept_encoding)
    {
        return RouteOutcome::StaticAsset { asset, head_only: is_head };
    }

    RouteOutcome::Response(write_json_error(404, "not found", out))
}

/// Writes one `/v1/live/ws` JSON text payload carrying the latest MCU pipeline detections
/// and frame timestamp into `out`, returning the byte length.
pub fn write_live_ws_tick_json(engine: &McuEngine, out: &mut [u8]) -> usize {
    let mut w = BufWriter::new(out);
    w.push_str("{\"pipeline\":");
    w.push_json_str(engine.pipeline_id.as_str());
    w.push_str(",\"frame_ts_ns\":");
    w.push_u64(engine.last_frame_ts_ns);
    if let Some(code) = engine.fault.code() {
        w.push_str(",\"fault\":");
        w.push_json_str(code);
        if let Some(msg) = engine.active_fault_message() {
            w.push_str(",\"fault_detail\":");
            w.push_json_str(msg);
        }
    }
    w.push_str(",\"outputs\":{\"detections\":");
    write_detections_value_json(engine, &mut w);
    w.push_str(",\"poses\":");
    write_poses_value_json(engine, &mut w);
    w.push_str("}}");
    w.len()
}

/// Writes one `/v1/events` SSE telemetry heartbeat frame into `out`.
pub fn write_sse_heartbeat(node: &McuNode, engine: &McuEngine, out: &mut [u8]) -> usize {
    let mut w = BufWriter::new(out);
    w.push_str("event: metrics\ndata: ");
    write_metrics_json(node, engine, &mut w);
    w.push_str("\n\n");
    w.len()
}

fn write_json_ok(out: &mut [u8], body_fn: impl FnOnce(&mut BufWriter<'_>)) -> usize {
    // Write body into a second pass or reserve header space? Use a small stack body buffer or
    // two-slice layout: compute body after fixed header placeholder? Even simpler & 100% safe:
    // HTTP/1.1 with `Connection: close` does not require Content-Length, OR we measure body first
    // by writing into the tail of `out`! Let's write with exact `Content-Length` using zero extra RAM:
    // reserve 128 bytes at front of `out` for headers, write body starting at `128`, then write
    // headers into `0..hdr_len` and shift body left by `128 - hdr_len`!
    const HDR_RESERVE: usize = 128;
    if out.len() <= HDR_RESERVE {
        return 0;
    }
    let body_len = {
        let mut bw = BufWriter::new(&mut out[HDR_RESERVE..]);
        body_fn(&mut bw);
        bw.len()
    };
    let mut hdr_buf = [0u8; HDR_RESERVE];
    let hdr_len = {
        let mut hw = BufWriter::new(&mut hdr_buf);
        hw.push_bytes(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: ");
        hw.push_u32(body_len as u32);
        hw.push_bytes(b"\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n");
        hw.len()
    };
    out[..hdr_len].copy_from_slice(&hdr_buf[..hdr_len]);
    out.copy_within(HDR_RESERVE..HDR_RESERVE + body_len, hdr_len);
    hdr_len + body_len
}

fn write_json_error(status: u16, msg: &str, out: &mut [u8]) -> usize {
    const HDR_RESERVE: usize = 128;
    if out.len() <= HDR_RESERVE {
        return 0;
    }
    let body_len = {
        let mut bw = BufWriter::new(&mut out[HDR_RESERVE..]);
        bw.push_str("{\"error\":");
        bw.push_json_str(msg);
        bw.push_byte(b'}');
        bw.len()
    };
    let reason = match status {
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Error",
    };
    let mut hdr_buf = [0u8; HDR_RESERVE];
    let hdr_len = {
        let mut hw = BufWriter::new(&mut hdr_buf);
        hw.push_bytes(b"HTTP/1.1 ");
        hw.push_u32(u32::from(status));
        hw.push_byte(b' ');
        hw.push_str(reason);
        hw.push_bytes(b"\r\nContent-Type: application/json\r\nContent-Length: ");
        hw.push_u32(body_len as u32);
        hw.push_bytes(b"\r\nConnection: close\r\n\r\n");
        hw.len()
    };
    out[..hdr_len].copy_from_slice(&hdr_buf[..hdr_len]);
    out.copy_within(HDR_RESERVE..HDR_RESERVE + body_len, hdr_len);
    hdr_len + body_len
}

fn write_no_content(out: &mut [u8]) -> usize {
    let mut w = BufWriter::new(out);
    w.push_bytes(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    w.len()
}

fn write_device_json(node: &McuNode, w: &mut BufWriter<'_>) {
    w.push_str("{\"node_id\":");
    w.push_json_str(node.identity.node_id.as_str());
    w.push_str(",\"hostname\":");
    w.push_json_str(node.identity.hostname.as_str());
    w.push_str(",\"model\":");
    w.push_json_str(node.identity.model.as_str());
    w.push_str(",\"serial\":");
    w.push_json_str(node.identity.serial.as_str());
    w.push_str(",\"architecture\":");
    w.push_json_str(node.identity.architecture.as_str());
    w.push_str(",\"os\":{\"name\":\"HeliOS MCU\",\"version\":");
    w.push_json_str(node.identity.firmware_version.as_str());
    w.push_str(",\"pretty_name\":\"HeliOS MCU (#![no_std])\",\"build_id\":null,\"kernel\":\"bare-metal\"},\"uptime_s\":");
    w.push_u32(node.metrics.uptime_s);
    w.push_str(",\"api_version\":\"v1\",\"api\":");
    w.push_json_str(node.identity.firmware_version.as_str());
    w.push_str(",\"orion\":{\"reachable\":true,\"desired_revision\":");
    w.push_u32(node.metrics.orion_revision);
    w.push_str(",\"observed_revision\":");
    w.push_u32(node.metrics.orion_revision);
    w.push_str(",\"peers_ready\":");
    w.push_u32(u32::from(node.metrics.orion_peers_ready));
    w.push_str(",\"peers_configured\":");
    w.push_u32(u32::from(node.metrics.orion_peers_ready));
    w.push_str(",\"message\":null},\"clock\":{\"offset_us\":0.0,\"source\":\"mcu-timer\",\"stratum\":null,\"synchronized\":true,\"timebase\":\"monotonic\"},\"profile\":\"owner\",\"host\":{\"kind\":\"mcu\",\"name\":\"HeliOS MCU\",\"release\":");
    w.push_json_str(node.identity.firmware_version.as_str());
    w.push_str("},\"features\":{\"console\":false,\"fan\":false,\"imu\":true,\"leds\":false,\"power\":false,\"reboot\":true,\"recovery_ladder\":false,\"safe_mode\":false,\"security\":false,\"slots\":true,\"updates\":false,\"usb_power\":false},\"reasons\":{}}");
}

fn write_identity_json(node: &McuNode, w: &mut BufWriter<'_>) {
    w.push_str("{\"contract\":1,\"device_package\":{\"commit\":null,\"version\":");
    w.push_json_str(node.identity.firmware_version.as_str());
    w.push_str("},\"helios\":{\"api_version\":\"v1\",\"auth\":{\"mode\":\"open\",\"status\":\"/v1/auth/status\"},\"endpoints\":{\"events\":\"/v1/events\",\"health\":\"/v1/health\",\"logs\":\"/v1/logs\",\"metrics\":\"/v1/metrics\",\"ota_apply\":\"/v1/update/apply\",\"ota_events\":\"/v1/update/events\",\"ota_status\":\"/v1/update/status\",\"ota_upload\":\"/v1/update/uploads\"},\"node_id\":");
    w.push_json_str(node.identity.node_id.as_str());
    w.push_str(",\"source\":\"helios-mcu\",\"version\":");
    w.push_json_str(node.identity.firmware_version.as_str());
    w.push_str("},\"hostname\":");
    w.push_json_str(node.identity.hostname.as_str());
    w.push_str(",\"macs\":{}}");
}

fn write_metrics_json(node: &McuNode, engine: &McuEngine, w: &mut BufWriter<'_>) {
    let m = &node.metrics;
    let cores = usize::from(m.core_count.clamp(1, 2));
    let mut sum_pm = 0u32;
    for &pm in &m.core_permille[..cores] {
        sum_pm += u32::from(pm);
    }
    let avg_pm = sum_pm / (cores as u32);
    let total_mem = m.sram_total_bytes.saturating_add(m.psram_total_bytes);
    let used_mem = m.sram_used_bytes.saturating_add(m.psram_used_bytes);
    let avail_mem = total_mem.saturating_sub(used_mem);

    w.push_str("{\"at_ms\":");
    w.push_u64(m.at_ms);
    w.push_str(",\"cpu\":");
    w.push_i32_millis(avg_pm as i32);
    w.push_str(",\"cpu_cores\":[");
    for (i, &pm) in m.core_permille[..cores].iter().enumerate() {
        if i > 0 {
            w.push_byte(b',');
        }
        w.push_i32_millis(i32::from(pm));
    }
    w.push_str("],\"load\":[");
    w.push_u32_tenths(avg_pm / 10);
    w.push_str(",0.0,0.0],\"memory_total_bytes\":");
    w.push_u32(total_mem);
    w.push_str(",\"memory_available_bytes\":");
    w.push_u32(avail_mem);
    w.push_str(",\"temperature_c\":");
    if let Some(t) = m.temp_c_x10 {
        w.push_i32_tenths(i32::from(t));
    } else {
        w.push_str("null");
    }
    w.push_str(",\"throttled\":false,\"disk\":null,\"uptime_s\":");
    w.push_u32(m.uptime_s);
    // Strictly report AVG / P50 / P90 / P99 / MAX (omitting `min`).
    w.push_str(",\"vision\":{\"fps\":");
    w.push_u32_tenths(engine.latency.fps_x10);
    w.push_str(",\"det_avg_us\":");
    w.push_u32(engine.latency.det_avg_us);
    w.push_str(",\"det_p50_us\":");
    w.push_u32(engine.latency.det_p50_us);
    w.push_str(",\"det_p90_us\":");
    w.push_u32(engine.latency.det_p90_us);
    w.push_str(",\"det_p99_us\":");
    w.push_u32(engine.latency.det_p99_us);
    w.push_str(",\"det_max_us\":");
    w.push_u32(engine.latency.det_max_us);
    let loop_avg = if engine.loop_latency.avg_us > 0 { engine.loop_latency.avg_us } else { engine.latency.loop_avg_us };
    w.push_str(",\"loop_avg_us\":");
    w.push_u32(loop_avg);
    if engine.loop_latency.max_us > 0 {
        w.push_str(",\"loop_p50_us\":");
        w.push_u32(engine.loop_latency.p50_us);
        w.push_str(",\"loop_p90_us\":");
        w.push_u32(engine.loop_latency.p90_us);
        w.push_str(",\"loop_p99_us\":");
        w.push_u32(engine.loop_latency.p99_us);
        w.push_str(",\"loop_max_us\":");
        w.push_u32(engine.loop_latency.max_us);
    }
    w.push_str(",\"isp_us\":");
    w.push_u32(engine.latency.isp_us);
    w.push_str("},\"metrics\":[{\"id\":\"cpu\",\"label\":\"CPU\",\"value\":");
    w.push_u32_tenths(avg_pm);
    w.push_str(",\"unit\":\"%\",\"warn\":80,\"crit\":95}]}");
}

fn write_services_json(node: &McuNode, engine: &McuEngine, w: &mut BufWriter<'_>) {
    let mem = node.metrics.sram_used_bytes;
    let eng_state = if engine.pipeline_enabled { "running" } else { "idle" };
    w.push_str("[{\"unit\":\"orion-mcu\",\"active_state\":\"active\",\"sub_state\":\"running\",\"main_pid\":1,\"memory_bytes\":");
    w.push_u32(mem);
    w.push_str(",\"restarts\":0},{\"unit\":\"lemnos-mcu\",\"active_state\":\"active\",\"sub_state\":\"running\",\"main_pid\":2,\"memory_bytes\":");
    w.push_u32(mem);
    w.push_str(",\"restarts\":0},{\"unit\":\"helios-mcu-engine\",\"active_state\":\"active\",\"sub_state\":");
    w.push_json_str(eng_state);
    w.push_str(",\"main_pid\":3,\"memory_bytes\":");
    w.push_u32(mem);
    w.push_str(",\"restarts\":0},{\"unit\":\"helios-mcu-api\",\"active_state\":\"active\",\"sub_state\":\"running\",\"main_pid\":4,\"memory_bytes\":");
    w.push_u32(mem);
    w.push_str(",\"restarts\":0}]");
}

fn write_resources_json(node: &McuNode, engine: &McuEngine, w: &mut BufWriter<'_>) {
    w.push_byte(b'[');
    // Primary camera resource
    w.push_str("{\"id\":");
    w.push_json_str(engine.camera_id.as_str());
    w.push_str(",\"type\":\"camera.device\",\"name\":");
    w.push_json_str(engine.camera_name.as_str());
    w.push_str(",\"kind\":\"capture_device\",\"provider\":\"provider.cameras.");
    w.push_str(node.identity.node_id.as_str());
    w.push_str("\",\"health\":\"healthy\",\"availability\":\"available\",\"ownership\":\"shared_read\",\"lease_state\":\"unleased\",\"leased_by\":[],\"workload\":null,\"capabilities\":[\"capture\",\"capture.configurable\"],\"labels\":{\"capture_role\":\"camera_stream\",\"styx.backend\":");
    w.push_json_str(engine.camera_backend.as_str());
    w.push_str("},\"endpoints\":[],\"action_result\":null,\"state\":null}");

    for p in node.peripherals() {
        w.push_str(",{\"id\":");
        w.push_json_str(p.id.as_str());
        w.push_str(",\"type\":");
        w.push_json_str(p.kind.resource_type());
        w.push_str(",\"name\":");
        w.push_json_str(p.name.as_str());
        w.push_str(",\"kind\":");
        w.push_json_str(p.kind.label_kind());
        w.push_str(",\"provider\":\"provider.lemnos.");
        w.push_str(node.identity.node_id.as_str());
        w.push_str("\",\"health\":");
        w.push_json_str(if p.healthy { "healthy" } else { "degraded" });
        w.push_str(",\"availability\":\"available\",\"ownership\":\"shared_read\",\"lease_state\":\"unleased\",\"leased_by\":[],\"workload\":null,\"capabilities\":[],\"labels\":{\"lemnos.driver\":");
        w.push_json_str(p.driver.as_str());
        w.push_str("},\"endpoints\":[],\"action_result\":null,\"state\":null}");
    }
    w.push_byte(b']');
}

fn write_logs_json(node: &McuNode, w: &mut BufWriter<'_>) {
    w.push_str("{\"lines\":[");
    let mut first = true;
    node.logs_ordered(|entry| {
        if !first {
            w.push_byte(b',');
        }
        first = false;
        w.push_str("{\"at_ms\":");
        w.push_u64(entry.at_ms);
        w.push_str(",\"level\":");
        w.push_json_str(entry.level);
        w.push_str(",\"unit\":");
        w.push_json_str(entry.unit);
        w.push_str(",\"message\":");
        w.push_json_str(entry.message.as_str());
        w.push_str(",\"pid\":1}");
    });
    w.push_str("]}");
}

fn write_camera_status_json(engine: &McuEngine, w: &mut BufWriter<'_>) {
    let fault_msg = engine.active_fault_message();
    let frames_state = if fault_msg.is_some() { "error" } else { "ok" };
    let frames_reason = fault_msg.unwrap_or("Streaming");
    let pipe_state = if !engine.pipeline_enabled {
        "off"
    } else if fault_msg.is_some() {
        "error"
    } else {
        "ok"
    };
    let det_state = if fault_msg.is_some() {
        "error"
    } else if engine.detections().is_empty() {
        "waiting"
    } else {
        "ok"
    };
    w.push_str("{\"stages\":[{\"stage\":\"camera\",\"label\":\"Camera\",\"state\":\"ok\",\"reason\":\"Connected\",\"hint\":null,\"progress\":null},{\"stage\":\"service\",\"label\":\"Camera service\",\"state\":\"ok\",\"reason\":\"On-chip MIPI-CSI\",\"hint\":null,\"progress\":null},{\"stage\":\"frames\",\"label\":\"Frames\",\"state\":");
    w.push_json_str(frames_state);
    w.push_str(",\"reason\":");
    w.push_json_str(frames_reason);
    w.push_str(",\"hint\":null,\"progress\":null},{\"stage\":\"pipeline\",\"label\":\"Pipeline\",\"state\":");
    w.push_json_str(pipe_state);
    w.push_str(",\"reason\":\"Active on MCU\",\"hint\":null,\"progress\":null},{\"stage\":\"detections\",\"label\":\"Tags\",\"state\":");
    w.push_json_str(det_state);
    w.push_str(",\"reason\":\"Eidos no_std\",\"hint\":null,\"progress\":null},{\"stage\":\"calibration\",\"label\":\"Calibration\",\"state\":\"ok\",\"reason\":\"On-chip intrinsics\",\"hint\":null,\"progress\":null}],\"blocking\":");
    if fault_msg.is_some() {
        w.push_str("\"frames\",\"summary\":");
        w.push_json_str(frames_reason);
    } else {
        w.push_str("null,\"summary\":\"Running on MCU\"");
    }
    w.push_byte(b'}');
}

fn write_camera_json(node: &McuNode, engine: &McuEngine, w: &mut BufWriter<'_>) {
    let gain_x10 = (u32::from(engine.controls.gain_q8) * 10 + 128) >> 8;
    let ae_state = if engine.controls.ae_enable { "auto" } else { "manual" };
    let fault_msg = engine.active_fault_message();
    let health = if fault_msg.is_some() { "error" } else { "healthy" };
    let frame_flow = if fault_msg.is_some() { "stalled" } else { "flowing" };
    w.push_str("{\"id\":");
    w.push_json_str(engine.camera_id.as_str());
    w.push_str(",\"name\":");
    w.push_json_str(engine.camera_name.as_str());
    w.push_str(",\"node_id\":");
    w.push_json_str(node.identity.node_id.as_str());
    w.push_str(",\"provider\":\"provider.cameras.");
    w.push_str(node.identity.node_id.as_str());
    w.push_str("\",\"health\":");
    w.push_json_str(health);
    w.push_str(",\"frame_flow\":");
    w.push_json_str(frame_flow);
    w.push_str(",\"availability\":\"available\",\"backend\":");
    w.push_json_str(engine.camera_backend.as_str());
    w.push_str(",\"labels\":{\"capture_role\":\"camera_stream\",\"styx.backend\":");
    w.push_json_str(engine.camera_backend.as_str());
    w.push_str("},\"frames_endpoint\":\"mcu://mipi-csi0\",\"used_by\":[");
    if engine.pipeline_enabled {
        w.push_json_str(engine.pipeline_id.as_str());
    }
    w.push_str("],\"mount\":null,\"live\":{\"sources\":[{\"name\":");
    w.push_json_str(engine.camera_name.as_str());
    w.push_str(",\"keys\":[\"mipi-csi0\"],\"in_use\":true}],\"clients\":1,\"frames_sent\":");
    w.push_u32(engine.frames_sent);
    w.push_str(",\"frames_skipped\":");
    w.push_u32(engine.frames_dropped);
    w.push_str(",\"restarts\":0,\"last_error\":");
    if let Some(msg) = fault_msg {
        w.push_json_str(msg);
    } else {
        w.push_str("null");
    }
    w.push_str(",\"captures\":[{\"name\":");
    w.push_json_str(engine.camera_name.as_str());
    w.push_str(",\"backend\":");
    w.push_json_str(engine.camera_backend.as_str());
    w.push_str(",\"mode\":\"");
    w.push_str(engine.mode_label.as_str());
    w.push_byte(b' ');
    w.push_u32(u32::from(engine.width));
    w.push_byte(b'x');
    w.push_u32(u32::from(engine.height));
    w.push_str("\",\"fps_configured\":");
    w.push_u32(u32::from(engine.controls.target_fps));
    w.push_str(".0,\"fps_measured\":");
    w.push_u32_tenths(engine.latency.fps_x10);
    w.push_str(",\"frames_delivered\":");
    w.push_u32(engine.frames_sent);
    w.push_str(",\"drops\":");
    w.push_u32(engine.frames_dropped);
    w.push_str(",\"latency_p50_ms\":");
    w.push_u32_hundredths((engine.latency.det_p50_us + 5) / 10);
    w.push_str(",\"latency_p95_ms\":");
    w.push_u32_hundredths((engine.latency.det_p99_us + 5) / 10);
    w.push_str(",\"exposure_us\":");
    w.push_u32(engine.controls.exposure_us);
    w.push_str(",\"analogue_gain\":");
    w.push_u32_tenths(gain_x10);
    w.push_str(",\"ae_state\":");
    w.push_json_str(ae_state);
    w.push_str(",\"last_error\":");
    if let Some(msg) = fault_msg {
        w.push_json_str(msg);
    } else {
        w.push_str("null");
    }
    w.push_str("}]},\"live_error\":");
    if let Some(msg) = fault_msg {
        w.push_json_str(msg);
    } else {
        w.push_str("null");
    }
    w.push_str(",\"service_online\":true,\"settings_writable\":true,\"preview_available\":true,\"preview\":null,\"status\":");
    write_camera_status_json(engine, w);
    w.push_byte(b'}');
}

fn write_camera_settings_json(engine: &McuEngine, w: &mut BufWriter<'_>) {
    let c = &engine.controls;
    let gain_x10 = (u32::from(c.gain_q8) * 10 + 128) >> 8;
    let gain_min_x10 = (u32::from(c.gain_min_q8) * 10 + 128) >> 8;
    let gain_max_x10 = (u32::from(c.gain_max_q8) * 10 + 128) >> 8;

    w.push_str("{\"writable\":true,\"controls\":[");
    // ae_enable
    w.push_str("{\"id\":4093640709,\"name\":\"ae_enable\",\"kind\":\"bool\",\"read_only\":false,\"min\":false,\"max\":true,\"default\":true,\"step\":null,\"menu\":null,\"current_entry\":null,\"effective_min\":null,\"effective_max\":null,\"current\":");
    w.push_bool(c.ae_enable);
    w.push_str(",\"standard\":\"ae\",\"writable\":true,\"inactive\":false,\"persisted\":false},");
    // exposure_time_us
    w.push_str("{\"id\":4093640705,\"name\":\"exposure_time_us\",\"kind\":\"uint\",\"read_only\":false,\"min\":");
    w.push_u32(c.exposure_min_us);
    w.push_str(",\"max\":");
    w.push_u32(c.exposure_max_us);
    w.push_str(",\"default\":15500,\"step\":100,\"menu\":null,\"current_entry\":null,\"effective_min\":null,\"effective_max\":null,\"current\":");
    w.push_u32(c.exposure_us);
    w.push_str(",\"standard\":\"exposure_us\",\"writable\":true,\"inactive\":false,\"persisted\":false},");
    // gain
    w.push_str("{\"id\":4093640706,\"name\":\"gain\",\"kind\":\"float\",\"read_only\":false,\"min\":");
    w.push_u32_tenths(gain_min_x10);
    w.push_str(",\"max\":");
    w.push_u32_tenths(gain_max_x10);
    w.push_str(",\"default\":4.0,\"step\":0.5,\"menu\":null,\"current_entry\":null,\"effective_min\":null,\"effective_max\":null,\"current\":");
    w.push_u32_tenths(gain_x10);
    w.push_str(",\"standard\":\"gain\",\"writable\":true,\"inactive\":false,\"persisted\":false},");
    // frame_rate
    w.push_str("{\"id\":4126146561,\"name\":\"frame_rate\",\"kind\":\"float\",\"read_only\":false,\"min\":1.0,\"max\":120.0,\"default\":60.0,\"step\":null,\"menu\":null,\"current_entry\":null,\"effective_min\":null,\"effective_max\":null,\"current\":");
    w.push_u32(u32::from(c.target_fps));
    w.push_str(".0,\"standard\":\"fps\",\"writable\":true,\"inactive\":false,\"persisted\":false}],\"mode\":\"");
    w.push_str(engine.mode_label.as_str());
    w.push_byte(b' ');
    w.push_u32(u32::from(engine.width));
    w.push_byte(b'x');
    w.push_u32(u32::from(engine.height));
    w.push_str("\",\"fps\":");
    w.push_u32_tenths(engine.latency.fps_x10);
    w.push_str(",\"exposure_us\":");
    w.push_u32(c.exposure_us);
    w.push_str(",\"analogue_gain\":");
    w.push_u32_tenths(gain_x10);
    w.push_str(",\"digital_gain\":1.0,\"ae_state\":");
    w.push_json_str(if c.ae_enable { "auto" } else { "manual" });
    w.push_str(",\"live_error\":null,\"persisted\":{}}");
}

fn write_calibration_json(engine: &McuEngine, w: &mut BufWriter<'_>) {
    let cal = &engine.calibration;
    w.push_str("{\"calibrations\":[{\"width\":");
    w.push_u32(u32::from(cal.width));
    w.push_str(",\"height\":");
    w.push_u32(u32::from(cal.height));
    w.push_str(",\"model\":\"pinhole\",\"fx\":");
    w.push_u32_tenths(cal.fx_x10);
    w.push_str(",\"fy\":");
    w.push_u32_tenths(cal.fy_x10);
    w.push_str(",\"cx\":");
    w.push_u32_tenths(cal.cx_x10);
    w.push_str(",\"cy\":");
    w.push_u32_tenths(cal.cy_x10);
    w.push_str(",\"distortion\":{\"k1\":0.0,\"k2\":0.0,\"k3\":0.0,\"k4\":0.0,\"k5\":0.0,\"k6\":0.0,\"p1\":0.0,\"p2\":0.0},\"source\":\"mcu-flash\",\"saved_at_ms\":0}],\"pipelines\":[{\"calibration\":{\"height\":");
    w.push_u32(u32::from(cal.height));
    w.push_str(",\"model\":\"pinhole\",\"status\":\"calibrated\",\"width\":");
    w.push_u32(u32::from(cal.width));
    w.push_str("},\"input\":\"frame\",\"pipeline\":");
    w.push_json_str(engine.pipeline_id.as_str());
    w.push_str("}]}");
}

fn write_stored_pipeline_json(node: &McuNode, engine: &McuEngine, p: &StoredPipeline, w: &mut BufWriter<'_>) {
    let fault_msg = engine.active_fault_message();
    let state = if !p.enabled {
        "stopped"
    } else if fault_msg.is_some() {
        "degraded"
    } else {
        "running"
    };
    let compiled = p.graph.compile(p.revision, p.enabled).ok();
    let dict = compiled.as_ref().map(|c| c.dictionary.as_str()).unwrap_or(engine.dictionary.as_str());
    w.push_str("{\"id\":");
    w.push_json_str(p.id.as_str());
    w.push_str(",\"workload_id\":\"pipeline.");
    w.push_str(p.id.as_str());
    w.push_str("\",\"name\":");
    w.push_json_str(p.name.as_str());
    w.push_str(",\"node_id\":");
    w.push_json_str(node.identity.node_id.as_str());
    w.push_str(",\"revision\":");
    w.push_u32(p.revision);
    w.push_str(",\"enabled\":");
    w.push_bool(p.enabled);
    w.push_str(",\"state\":");
    w.push_json_str(state);
    w.push_str(",\"graph\":");
    write_daedalus_graph_json(p.name.as_str(), &p.graph, w);
    w.push_str(",\"bindings\":{\"frame\":{\"resource_id\":");
    w.push_json_str(p.camera_resource_id.as_str());
    w.push_str(",\"pyramid\":");
    w.push_u32(u32::from(p.graph.pyramid));
    w.push_str("}},\"plugins\":[\"eidos\",\"styx\"],\"graph_error\":");
    if let Some(err) = p.graph_error {
        w.push_json_str(err.as_str());
    } else {
        w.push_str("null");
    }
    w.push_str(",\"managed\":true,\"search_mode\":");
    w.push_json_str(p.graph.search_mode.as_str());
    w.push_str(",\"full_search_every\":");
    w.push_u32(u32::from(p.graph.full_search_every));
    w.push_str(",\"dictionary\":");
    w.push_json_str(dict);
    w.push_str(",\"outputs\":[\"detections\",\"poses\"],\"pose\":");
    write_pipeline_pose_summary_json(node, engine, w);
    w.push_str(",\"telemetry\":{\"fps\":");
    w.push_u32_tenths(engine.latency.fps_x10);
    w.push_str(",\"last_tick_ms\":");
    w.push_u32_hundredths((engine.latency.det_avg_us + 5) / 10);
    w.push_str(",\"frame_driven\":true,\"frames_received\":");
    w.push_u32(engine.frames_sent);
    w.push_str(",\"frames_skipped\":");
    w.push_u32(engine.frames_dropped);
    w.push_str(",\"ticks_processed\":");
    w.push_u32(engine.latency.ticks_processed);
    w.push_str(",\"ticks_failed\":");
    w.push_u32(engine.latency.ticks_failed);
    w.push_str(",\"last_frame_width\":");
    w.push_u32(u32::from(engine.width));
    w.push_str(",\"last_frame_height\":");
    w.push_u32(u32::from(engine.height));
    w.push_str(",\"last_frame_timestamp\":");
    w.push_u64(engine.last_frame_ts_ns);
    w.push_str(",\"source_connected\":");
    w.push_bool(fault_msg.is_none());
    w.push_str(",\"last_error\":");
    if let Some(msg) = fault_msg {
        w.push_json_str(msg);
    } else {
        w.push_str("null");
    }
    w.push_str(",\"source_reconnects\":0,\"node_failures\":[],\"pipeline_inputs\":[],\"sources\":[{\"input\":\"frame\",\"resource_id\":");
    w.push_json_str(p.camera_resource_id.as_str());
    w.push_str(",\"socket\":\"mcu://mipi-csi0\"}]},\"session\":{\"status\":");
    w.push_json_str(state);
    w.push_str(",\"fps\":");
    w.push_u32_tenths(engine.latency.fps_x10);
    w.push_str(",\"det_avg_us\":");
    w.push_u32(engine.latency.det_avg_us);
    w.push_str(",\"det_p50_us\":");
    w.push_u32(engine.latency.det_p50_us);
    w.push_str(",\"det_p90_us\":");
    w.push_u32(engine.latency.det_p90_us);
    w.push_str(",\"det_p99_us\":");
    w.push_u32(engine.latency.det_p99_us);
    w.push_str(",\"det_max_us\":");
    w.push_u32(engine.latency.det_max_us);
    let loop_avg = if engine.loop_latency.avg_us > 0 { engine.loop_latency.avg_us } else { engine.latency.loop_avg_us };
    w.push_str(",\"loop_avg_us\":");
    w.push_u32(loop_avg);
    if engine.loop_latency.max_us > 0 {
        w.push_str(",\"loop_p50_us\":");
        w.push_u32(engine.loop_latency.p50_us);
        w.push_str(",\"loop_p90_us\":");
        w.push_u32(engine.loop_latency.p90_us);
        w.push_str(",\"loop_p99_us\":");
        w.push_u32(engine.loop_latency.p99_us);
        w.push_str(",\"loop_max_us\":");
        w.push_u32(engine.loop_latency.max_us);
    }
    w.push_str(",\"ticks_processed\":");
    w.push_u32(engine.latency.ticks_processed);
    w.push_str(",\"ticks_failed\":");
    w.push_u32(engine.latency.ticks_failed);
    w.push_str(",\"last_frame_width\":");
    w.push_u32(u32::from(engine.width));
    w.push_str(",\"last_frame_height\":");
    w.push_u32(u32::from(engine.height));
    w.push_str(",\"last_frame_timestamp\":");
    w.push_u64(engine.last_frame_ts_ns);
    w.push_str("}}");
}

fn write_outputs_json(engine: &McuEngine, w: &mut BufWriter<'_>) {
    w.push_str("[{\"pipeline\":");
    w.push_json_str(engine.pipeline_id.as_str());
    w.push_str(",\"port\":\"detections\",\"value\":");
    write_detections_value_json(engine, w);
    w.push_str("},{\"pipeline\":");
    w.push_json_str(engine.pipeline_id.as_str());
    w.push_str(",\"port\":\"poses\",\"value\":");
    write_poses_value_json(engine, w);
    w.push_str("}]");
}

fn write_detections_value_json(engine: &McuEngine, w: &mut BufWriter<'_>) {
    w.push_str("{\"detections\":[");
    for (i, d) in engine.detections().iter().enumerate() {
        if i > 0 {
            w.push_byte(b',');
        }
        w.push_str("{\"id\":");
        w.push_u32(d.id);
        w.push_str(",\"hamming_distance\":");
        w.push_u32(u32::from(d.hamming));
        w.push_str(",\"rotation\":");
        w.push_u32(u32::from(d.rotation));
        w.push_str(",\"corners\":[");
        for (ci, &(cx, cy)) in d.corners_x10.iter().enumerate() {
            if ci > 0 {
                w.push_byte(b',');
            }
            w.push_str("{\"x\":");
            w.push_i32_tenths(cx);
            w.push_str(",\"y\":");
            w.push_i32_tenths(cy);
            w.push_byte(b'}');
        }
        w.push_str("]}");
    }
    w.push_str("]}");
}

fn write_poses_value_json(engine: &McuEngine, w: &mut BufWriter<'_>) {
    w.push_str("{\"poses\":[");
    let mut first = true;
    for d in engine.detections() {
        let Some((tx, ty, tz)) = d.translation_mm else { continue };
        if !first {
            w.push_byte(b',');
        }
        first = false;
        w.push_str("{\"id\":");
        w.push_u32(d.id);
        w.push_str(",\"translation\":{\"x\":");
        w.push_i32_millis(tx);
        w.push_str(",\"y\":");
        w.push_i32_millis(ty);
        w.push_str(",\"z\":");
        w.push_i32_millis(tz);
        w.push_byte(b'}');
        if let Some((qw, qx, qy, qz)) = d.quat_x1000 {
            w.push_str(",\"rotation\":{\"w\":");
            w.push_i32_millis(i32::from(qw));
            w.push_str(",\"x\":");
            w.push_i32_millis(i32::from(qx));
            w.push_str(",\"y\":");
            w.push_i32_millis(i32::from(qy));
            w.push_str(",\"z\":");
            w.push_i32_millis(i32::from(qz));
            w.push_byte(b'}');
        }
        w.push_byte(b'}');
    }
    w.push_str("]}");
}

fn write_pipeline_pose_summary_json(node: &McuNode, engine: &McuEngine, w: &mut BufWriter<'_>) {
    w.push_str("{\"status\":\"calibrated\",\"observed_at_ms\":");
    w.push_u64(node.metrics.at_ms);
    w.push_str(",\"tags\":[");
    let mut first = true;
    for d in engine.detections() {
        let Some((tx, ty, tz)) = d.translation_mm else { continue };
        if !first {
            w.push_byte(b',');
        }
        first = false;
        w.push_str("{\"id\":");
        w.push_u32(d.id);
        w.push_str(",\"translation\":{\"x\":");
        w.push_i32_millis(tx);
        w.push_str(",\"y\":");
        w.push_i32_millis(ty);
        w.push_str(",\"z\":");
        w.push_i32_millis(tz);
        w.push_byte(b'}');
        if let Some((qw, qx, qy, qz)) = d.quat_x1000 {
            w.push_str(",\"rotation\":{\"w\":");
            w.push_i32_millis(i32::from(qw));
            w.push_str(",\"x\":");
            w.push_i32_millis(i32::from(qx));
            w.push_str(",\"y\":");
            w.push_i32_millis(i32::from(qy));
            w.push_str(",\"z\":");
            w.push_i32_millis(i32::from(qz));
            w.push_byte(b'}');
        }
        w.push_byte(b'}');
    }
    w.push_str("]}");
}

/// Zero-alloc `#![no_std]` JSON parser for `PUT /v1/cameras/{id}/calibration`.
pub fn parse_calibration_update(body: &[u8], fallback: CameraCalibration) -> CameraCalibration {
    let Ok(text) = core::str::from_utf8(body) else {
        return fallback;
    };
    CameraCalibration {
        width: find_json_u32(text, "width").map(|v| v.min(u32::from(u16::MAX)) as u16).unwrap_or(fallback.width),
        height: find_json_u32(text, "height").map(|v| v.min(u32::from(u16::MAX)) as u16).unwrap_or(fallback.height),
        fx_x10: find_json_tenths(text, "fx").unwrap_or(fallback.fx_x10),
        fy_x10: find_json_tenths(text, "fy").unwrap_or(fallback.fy_x10),
        cx_x10: find_json_tenths(text, "cx").unwrap_or(fallback.cx_x10),
        cy_x10: find_json_tenths(text, "cy").unwrap_or(fallback.cy_x10),
    }
}

/// Zero-alloc `#![no_std]` JSON parser for `PATCH`/`PUT /v1/pipelines/{id}`.
pub fn parse_pipeline_patch(body: &[u8]) -> PipelineConfigPatch {
    let Ok(text) = core::str::from_utf8(body) else {
        return PipelineConfigPatch::default();
    };
    let mut patch = PipelineConfigPatch::default();
    if let Some(en) = find_json_bool(text, "enabled") {
        patch.enabled = Some(en);
    }
    if let Some(mm) = find_json_u32(text, "tag_size_mm") {
        patch.tag_size_mm = Some(mm.min(u32::from(u16::MAX)) as u16);
    } else if let Some(m_x1000) = find_json_millis(text, "tag_size_m") {
        patch.tag_size_mm = Some(m_x1000.min(u32::from(u16::MAX)) as u16);
    }
    if let Some(dict) = find_json_str(text, "dictionary") {
        patch.dictionary = Some(FixedStr::from_str_trunc(dict));
    }
    patch
}

/// Zero-alloc `#![no_std]` JSON field parser for `PATCH /v1/cameras/{id}/settings`.
pub fn parse_control_patch(body: &[u8]) -> CameraControlPatch {
    let Ok(text) = core::str::from_utf8(body) else {
        return CameraControlPatch::default();
    };
    let mut patch = CameraControlPatch::default();
    if let Some(v) = find_json_bool(text, "ae_enable").or_else(|| find_json_bool(text, "ae")) {
        patch.ae_enable = Some(v);
    }
    if let Some(v) = find_json_u32(text, "exposure_time_us").or_else(|| find_json_u32(text, "exposure_us")) {
        patch.exposure_us = Some(v);
    }
    if let Some(v_x10) = find_json_tenths(text, "gain") {
        // Convert tenths (e.g. `45` = `4.5x`) -> Q8 (`4.5 * 256 = 1152`).
        let q8 = ((v_x10 * 256 + 5) / 10).min(u32::from(u16::MAX)) as u16;
        patch.gain_q8 = Some(q8);
    }
    if let Some(v) = find_json_u32(text, "frame_rate").or_else(|| find_json_u32(text, "fps")) {
        patch.target_fps = Some(v.min(u32::from(u16::MAX)) as u16);
    }
    patch
}

fn find_json_value_start<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let bytes = text.as_bytes();
    let kb = key.as_bytes();
    let mut i = 0usize;
    while i + kb.len() + 2 < bytes.len() {
        if bytes[i] == b'"' && bytes[i + 1..].starts_with(kb) && bytes[i + 1 + kb.len()] == b'"' {
            let mut j = i + 2 + kb.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                return Some(&text[j..]);
            }
        }
        i += 1;
    }
    None
}

fn find_json_bool(text: &str, key: &str) -> Option<bool> {
    let rest = find_json_value_start(text, key)?;
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn find_json_u32(text: &str, key: &str) -> Option<u32> {
    let rest = find_json_value_start(text, key)?;
    let mut acc = 0u32;
    let mut any = false;
    for b in rest.bytes() {
        if b.is_ascii_digit() {
            any = true;
            acc = acc.saturating_mul(10).saturating_add(u32::from(b - b'0'));
        } else {
            break;
        }
    }
    any.then_some(acc)
}

fn find_json_tenths(text: &str, key: &str) -> Option<u32> {
    let rest = find_json_value_start(text, key)?;
    let mut whole = 0u32;
    let mut frac = 0u32;
    let mut any = false;
    let mut in_frac = false;
    let mut frac_taken = false;
    for b in rest.bytes() {
        if b.is_ascii_digit() {
            any = true;
            let d = u32::from(b - b'0');
            if !in_frac {
                whole = whole.saturating_mul(10).saturating_add(d);
            } else if !frac_taken {
                frac = d;
                frac_taken = true;
            }
        } else if b == b'.' && !in_frac {
            in_frac = true;
        } else {
            break;
        }
    }
    any.then_some(whole.saturating_mul(10).saturating_add(frac))
}

fn find_json_millis(text: &str, key: &str) -> Option<u32> {
    let rest = find_json_value_start(text, key)?;
    let mut whole = 0u32;
    let mut frac = 0u32;
    let mut frac_digits = 0u32;
    let mut any = false;
    let mut in_frac = false;
    for b in rest.bytes() {
        if b.is_ascii_digit() {
            any = true;
            let d = u32::from(b - b'0');
            if !in_frac {
                whole = whole.saturating_mul(10).saturating_add(d);
            } else if frac_digits < 3 {
                frac = frac * 10 + d;
                frac_digits += 1;
            }
        } else if b == b'.' && !in_frac {
            in_frac = true;
        } else {
            break;
        }
    }
    while frac_digits < 3 {
        frac *= 10;
        frac_digits += 1;
    }
    any.then_some(whole.saturating_mul(1000).saturating_add(frac))
}

fn find_json_str<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let rest = find_json_value_start(text, key)?;
    let inner = rest.strip_prefix('"')?;
    let end = inner.find('"')?;
    Some(&inner[..end])
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}
