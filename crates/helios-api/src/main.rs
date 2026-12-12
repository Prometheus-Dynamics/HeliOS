mod addons;
mod api;
#[cfg(test)]
mod api_check;
mod calibration;
mod clock_sync;
#[cfg(all(test, target_os = "linux"))]
mod conformance;
mod describe;
mod faults;
mod imu_fusion;
mod journal;
mod led;
mod mesh;
mod models;
mod multi_camera;
mod orion_api;
mod orion_bridge;
mod pipeline_bridge;
mod pipeline_store;
mod settings_store;
mod start_gate;

use std::env;
use std::fs;
use std::io::{self, IoSlice, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::orion_bridge::Bridge;

const DEFAULT_BIND: &str = "0.0.0.0:5800";
const DEFAULT_WEB_DIR: &str = "/usr/share/helios-ui";
/// The build's version, as scripts/version-rule.sh gives it (`<release>-dev.<count>+<commit>`): what /v1/info,
/// the health answer and the snapshot say, so a client can tell which build runs. Gaia passes it as `HELIOS_VERSION`
/// (the image's `version` setting); a build given none says `unversioned`, never the crate's version, and
/// scripts/check-built-version.sh refuses an image that carries that.
const VERSION: &str = match option_env!("HELIOS_VERSION") {
    Some(version) => version,
    None => "unversioned",
};
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONCURRENT_CONNS: usize = 64;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

fn main() {
    // `helios-api diagnostics-threads`: the root side of board.diagnostics.capture, run by
    // board-diagnostics-threads.service (diagnostics::root_answer), not the server.
    if env::args().nth(1).as_deref() == Some("diagnostics-threads") {
        let dir = Path::new("/run/board-diagnostics");
        match helios_diagnostics::root_answer(dir, Path::new("/proc")) {
            Ok(answer) => eprintln!(
                "helios-api diagnostics-threads: answered in {}",
                answer.display()
            ),
            Err(err) => eprintln!("helios-api diagnostics-threads: {err}"),
        }
        return;
    }
    install_signal_handlers();

    let bind_addr = env::var("HELIOS_BIND").unwrap_or_else(|_| DEFAULT_BIND.to_owned());
    let web_dir = resolve_web_dir(env::var_os("HELIOS_WEB_DIR").map(PathBuf::from));
    let listener = match TcpListener::bind(&bind_addr) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("helios-api: failed to bind {bind_addr}: {err}");
            std::process::exit(1);
        }
    };

    if let Err(err) = listener.set_nonblocking(true) {
        eprintln!("helios-api: failed to set nonblocking listener: {err}");
        std::process::exit(1);
    }

    let shutdown = Arc::new(AtomicBool::new(false));
    let bridge = Bridge::start(VERSION, Arc::clone(&shutdown));
    bridge.watch_addons(Arc::clone(&shutdown));

    let bound = listener
        .local_addr()
        .map_or_else(|_| bind_addr.clone(), |addr| addr.to_string());
    match &web_dir {
        Some(dir) => eprintln!(
            "helios-api {VERSION} listening on http://{bound} (web_dir={}, orion bridge active)",
            dir.display()
        ),
        None => eprintln!(
            "helios-api {VERSION} listening on http://{bound} (status page + orion bridge)"
        ),
    }

    if let Err(err) = serve_until(&listener, web_dir.map(Arc::from), Some(bridge), &shutdown) {
        eprintln!("helios-api: server error: {err}");
        std::process::exit(1);
    }

    eprintln!("helios-api: shutdown complete");
}

fn resolve_web_dir(configured: Option<PathBuf>) -> Option<PathBuf> {
    let candidate = configured.unwrap_or_else(|| PathBuf::from(DEFAULT_WEB_DIR));
    let canonical = fs::canonicalize(&candidate).ok()?;
    if canonical.join("index.html").is_file() {
        Some(canonical)
    } else {
        None
    }
}

fn serve_until(
    listener: &TcpListener,
    web_dir: Option<Arc<Path>>,
    bridge: Option<Arc<Bridge>>,
    shutdown: &Arc<AtomicBool>,
) -> io::Result<()> {
    let active = Arc::new(AtomicUsize::new(0));
    while !shutdown.load(Ordering::Relaxed) && !SHUTDOWN.load(Ordering::Relaxed) {
        if !wait_readable(listener, Duration::from_millis(200))? {
            continue;
        }

        loop {
            match listener.accept() {
                Ok((stream, _peer)) => {
                    let prev = active.fetch_add(1, Ordering::AcqRel);
                    if prev >= MAX_CONCURRENT_CONNS {
                        active.fetch_sub(1, Ordering::AcqRel);
                        let mut s = stream;
                        let _ = write_response(
                            &mut s,
                            &Response::json(
                                503,
                                "Service Unavailable",
                                r#"{"error":"too_many_connections"}"#.to_owned(),
                            ),
                            true,
                        );
                        continue;
                    }
                    let guard = core::mem::DropGuard::new(Arc::clone(&active), |c| {
                        c.fetch_sub(1, Ordering::AcqRel);
                    });
                    let web = web_dir.clone();
                    let br = bridge.clone();
                    let sd = Arc::clone(shutdown);
                    let _ = thread::Builder::new()
                        .name("helios-http".into())
                        .spawn(move || {
                            let _guard = guard;
                            if let Err(err) =
                                handle_connection(stream, web.as_deref(), br.as_deref(), &sd)
                                && err.kind() != io::ErrorKind::BrokenPipe
                                && err.kind() != io::ErrorKind::ConnectionReset
                            {
                                eprintln!("helios-api: connection error: {err}");
                            }
                        });
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => break,
                Err(err) => return Err(err),
            }
        }
    }
    shutdown.store(true, Ordering::Relaxed);
    Ok(())
}

fn handle_connection(
    mut stream: TcpStream,
    web_dir: Option<&Path>,
    bridge: Option<&Bridge>,
    shutdown: &AtomicBool,
) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;

    let mut raw = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let mut header_end: Option<(usize, usize)> = None;

    while raw.len() < MAX_HEADER_BYTES {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some((pos, pos + 4));
                    break;
                }
                if let Some(pos) = raw.windows(2).position(|w| w == b"\n\n") {
                    header_end = Some((pos, pos + 2));
                    break;
                }
            }
            Err(err)
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::TimedOut =>
            {
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }

    if raw.is_empty() {
        return Ok(());
    }

    let (hdr_bytes, body_start) = match header_end {
        Some((h, b)) => (&raw[..h], b),
        None => (&raw[..], raw.len()),
    };
    let header_str = String::from_utf8_lossy(hdr_bytes).into_owned();
    let content_len = parse_content_length(&header_str);
    let max_body = if is_model_upload_request(&header_str) {
        models::MAX_MODEL_BYTES
    } else {
        MAX_BODY_BYTES
    };

    let stream_req = parse_stream_request(&header_str)
        .or_else(|| bridge.and_then(|b| parse_alias_root_request(&header_str, b)));
    if let Some(resp) = held_by_security(
        &header_str,
        stream_req.is_some(),
        &helios_diagnostics::Places::board().security_view,
    ) {
        return write_response(&mut stream, &resp, true);
    }

    if content_len > max_body {
        let resp = Response::json(
            413,
            "Payload Too Large",
            r#"{"error":"payload_too_large"}"#.to_owned(),
        );
        return write_response(&mut stream, &resp, true);
    }

    if let Some(stream_req) = stream_req {
        return serve_mjpeg_stream(stream, bridge, shutdown, stream_req);
    }

    let mut owned_body: Vec<u8>;
    let body_slice: &[u8] = if content_len == 0 {
        &[]
    } else if raw.len() - body_start >= content_len {
        &raw[body_start..body_start + content_len]
    } else {
        owned_body = Vec::with_capacity(content_len);
        owned_body.extend_from_slice(&raw[body_start..]);
        while owned_body.len() < content_len {
            let want = (content_len - owned_body.len()).min(chunk.len());
            match stream.read(&mut chunk[..want]) {
                Ok(0) => break,
                Ok(n) => owned_body.extend_from_slice(&chunk[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err)
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.kind() == io::ErrorKind::TimedOut =>
                {
                    break;
                }
                Err(err) => return Err(err),
            }
        }
        owned_body.truncate(content_len);
        &owned_body
    };

    let (response, include_body) =
        dispatch_request(&header_str, body_slice, web_dir, bridge, shutdown);
    write_response(&mut stream, &response, include_body)
}

struct StreamRequest {
    topic: String,
    field: String,
    target_id: Option<String>,
    max_fps: Option<u32>,
}

fn parse_stream_request(raw_headers: &str) -> Option<StreamRequest> {
    let first_line = raw_headers.lines().next()?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    if method != "GET" {
        return None;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let normalized = path
        .strip_prefix("/camera")
        .filter(|rest| {
            *rest == "/stream"
                || *rest == "/stream.mjpg"
                || *rest == "/stream.mjpeg"
                || rest.starts_with("/stream/")
        })
        .unwrap_or(path);
    if normalized != "/stream"
        && normalized != "/stream.mjpg"
        && normalized != "/stream.mjpeg"
        && !normalized.starts_with("/stream/")
    {
        return None;
    }
    let mut topic = normalized
        .strip_prefix("/stream/")
        .map(|s| {
            let decoded = percent_decode(s);
            decoded
                .strip_suffix(".mjpeg")
                .or_else(|| decoded.strip_suffix(".mjpg"))
                .unwrap_or(&decoded)
                .to_owned()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| orion_bridge::DEFAULT_PREVIEW.to_owned());
    let mut field = String::new();
    let mut target_id = None;
    let mut max_fps = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let decoded = percent_decode(v);
            match k {
                "topic" if !decoded.is_empty() => topic = decoded,
                "field" => field = decoded,
                "id" if !decoded.is_empty() => target_id = Some(decoded),
                "fps" => {
                    if let Ok(n) = decoded.parse::<u32>()
                        && n > 0
                    {
                        max_fps = Some(n.clamp(1, 120));
                    }
                }
                _ => {}
            }
        }
    }
    Some(StreamRequest {
        topic,
        field,
        target_id,
        max_fps,
    })
}

/// A request for the root of the stream port whose Host is an alias's (`<alias>.local`, `camera.publisher.alias`):
/// that camera's preview stream, as a Limelight serves its stream at the root of 5800. Any other Host gets the page.
fn parse_alias_root_request(raw_headers: &str, bridge: &Bridge) -> Option<StreamRequest> {
    let mut lines = raw_headers.lines();
    let mut parts = lines.next()?.split_whitespace();
    if parts.next()? != "GET" {
        return None;
    }
    let target = parts.next()?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/" {
        return None;
    }
    let host = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("host")
            .then(|| value.trim())
    })?;
    let topic = bridge.alias_stream_topic(host)?;
    let max_fps = query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == "fps").then(|| {
            v.parse::<u32>()
                .ok()
                .filter(|n| *n > 0)
                .map(|n| n.clamp(1, 120))
        })?
    });
    Some(StreamRequest {
        topic,
        field: String::new(),
        target_id: None,
        max_fps,
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn serve_mjpeg_stream(
    mut stream: TcpStream,
    bridge: Option<&Bridge>,
    shutdown: &AtomicBool,
    req: StreamRequest,
) -> io::Result<()> {
    let Some(bridge) = bridge else {
        return write_response(
            &mut stream,
            &Response::json(
                503,
                "Service Unavailable",
                r#"{"error":"bridge_disabled"}"#.to_owned(),
            ),
            true,
        );
    };
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    stream.write_all(
        b"HTTP/1.1 200 OK\r\n\
          Content-Type: multipart/x-mixed-replace; boundary=frame\r\n\
          Cache-Control: no-store, no-cache, must-revalidate\r\n\
          Pragma: no-cache\r\n\
          Access-Control-Allow-Origin: *\r\n\
          Connection: close\r\n\r\n",
    )?;
    stream.flush()?;

    let min_interval = req
        .max_fps
        .map(|fps| Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1))));
    let mut last_sent: Option<Instant> = None;
    let mut last_seq = 0_u64;
    let mut part_hdr = String::with_capacity(128);
    let mut num_buf = core::fmt::NumBuffer::new();
    let mut preview: Option<orion_bridge::PreviewStreamGuard> = None;
    while !shutdown.load(Ordering::Relaxed) && !SHUTDOWN.load(Ordering::Relaxed) {
        if preview.is_none() {
            match bridge.open_preview_stream(req.target_id.as_deref(), &req.topic, &req.field) {
                Ok(guard) => preview = Some(guard),
                Err(_) => {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
            }
        }
        if let (Some(interval), Some(prev)) = (min_interval, last_sent) {
            let elapsed = prev.elapsed();
            if elapsed < interval {
                thread::sleep((interval - elapsed).min(Duration::from_millis(20)));
                continue;
            }
        }
        let Some(guard) = preview.as_ref() else {
            continue;
        };
        let Some(frame) = guard.wait_next(last_seq, shutdown, Duration::from_millis(250)) else {
            continue;
        };
        last_seq = frame.seq;
        last_sent = Some(Instant::now());
        // The capture time goes with each part: the key a viewer pairs the frame by with a
        // tag result's `timestamp_ns` (`<resource>.detections`).
        part_hdr.clear();
        part_hdr.push_str("--frame\r\nContent-Type: ");
        part_hdr.push_str(frame.mime);
        part_hdr.push_str("\r\nContent-Length: ");
        part_hdr.push_str((frame.bytes.len() as u64).format_into(&mut num_buf));
        part_hdr.push_str("\r\n");
        if let Some(ns) = frame.facts.and_then(|f| f.timestamp_ns) {
            part_hdr.push_str("X-Timestamp-Ns: ");
            part_hdr.push_str(ns.format_into(&mut num_buf));
            part_hdr.push_str("\r\n");
        }
        part_hdr.push_str("\r\n");
        write_all_vectored(
            &mut stream,
            &[
                IoSlice::new(part_hdr.as_bytes()),
                IoSlice::new(&frame.bytes),
                IoSlice::new(b"\r\n"),
            ],
        )?;
    }
    Ok(())
}

fn parse_content_length(headers: &str) -> usize {
    for line in headers.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
            && let Ok(n) = v.trim().parse::<usize>()
        {
            return n;
        }
    }
    0
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Response {
    status_code: u16,
    reason: &'static str,
    content_type: &'static str,
    cache_control: &'static str,
    allow: Option<&'static str>,
    body: Vec<u8>,
}

impl Response {
    fn json(status_code: u16, reason: &'static str, body: String) -> Self {
        Self {
            status_code,
            reason,
            content_type: "application/json",
            cache_control: "no-store",
            allow: None,
            body: body.into_bytes(),
        }
    }

    fn html(status_code: u16, reason: &'static str, body: String) -> Self {
        Self {
            status_code,
            reason,
            content_type: "text/html; charset=utf-8",
            cache_control: "no-store",
            allow: None,
            body: body.into_bytes(),
        }
    }

    fn asset(content_type: &'static str, cache_control: &'static str, body: Vec<u8>) -> Self {
        Self {
            status_code: 200,
            reason: "OK",
            content_type,
            cache_control,
            allow: None,
            body,
        }
    }
}

fn dispatch_request(
    raw_headers: &str,
    body: &[u8],
    web_dir: Option<&Path>,
    bridge: Option<&Bridge>,
    shutdown: &AtomicBool,
) -> (Response, bool) {
    let Some(first_line) = raw_headers.lines().next() else {
        return (
            Response::json(400, "Bad Request", r#"{"error":"bad_request"}"#.to_owned()),
            true,
        );
    };

    let mut parts = first_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return (
            Response::json(400, "Bad Request", r#"{"error":"bad_request"}"#.to_owned()),
            true,
        );
    };

    if !version.starts_with("HTTP/1.") {
        return (
            Response::json(400, "Bad Request", r#"{"error":"bad_request"}"#.to_owned()),
            true,
        );
    }

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };

    if method == "POST" && path == "/call" {
        let Some(bridge) = bridge else {
            return (
                Response::json(
                    503,
                    "Service Unavailable",
                    r#"{"error":"bridge_disabled"}"#.to_owned(),
                ),
                true,
            );
        };
        let Ok(parsed) = serde_json::from_slice::<Value>(body) else {
            return (
                Response::json(
                    400,
                    "Bad Request",
                    r#"{"error":"invalid JSON body"}"#.to_owned(),
                ),
                true,
            );
        };
        let Some(name) = parsed.get("name").and_then(Value::as_str) else {
            return (
                Response::json(
                    400,
                    "Bad Request",
                    r#"{"error":"missing `name` field"}"#.to_owned(),
                ),
                true,
            );
        };
        let args = parsed.get("args").cloned().unwrap_or(Value::Null);
        let reply = bridge.handle_call(name, args);
        return (Response::json(200, "OK", reply.to_string()), true);
    }

    if path == "/api/models" || path.starts_with("/api/models/") {
        return handle_models_request(method, path, body);
    }

    let include_body = match method {
        "GET" => true,
        "HEAD" => false,
        _ => {
            let mut resp = Response::json(
                405,
                "Method Not Allowed",
                r#"{"error":"method_not_allowed"}"#.to_owned(),
            );
            resp.allow = Some("GET, HEAD, POST");
            return (resp, true);
        }
    };

    if path == "/updates" {
        let Some(bridge) = bridge else {
            return (
                Response::json(
                    503,
                    "Service Unavailable",
                    r#"{"error":"bridge_disabled"}"#.to_owned(),
                ),
                include_body,
            );
        };
        let after = parse_after_query(query);
        let reply = bridge.updates_after_json(after, shutdown);
        return (Response::json(200, "OK", reply), include_body);
    }

    (route_path(path, web_dir, bridge.is_some()), include_body)
}

/// The refusal of a request for the board itself (its calls, updates, pictures and models) while the board's security
/// switch is on: nothing in HTTP says who asks, so no one is let in. The page and what it says of the program stay.
fn held_by_security(raw_headers: &str, is_stream: bool, view: &Path) -> Option<Response> {
    let target = raw_headers.lines().next()?.split_whitespace().nth(1)?;
    let path = target.split_once('?').map_or(target, |(p, _)| p);
    let the_board = matches!(path, "/call" | "/updates") || path.starts_with("/api/") || is_stream;
    (the_board && helios_diagnostics::security_on(view)).then(|| {
        Response::json(
            403,
            "Forbidden",
            r#"{"error":"this board's security switch is on: use the Atlas app, which can sign in"}"#.to_owned(),
        )
    })
}

fn is_model_upload_request(raw_headers: &str) -> bool {
    let Some(first_line) = raw_headers.lines().next() else {
        return false;
    };
    let mut parts = first_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return false;
    };
    let path = target.split_once('?').map_or(target, |(p, _)| p);
    matches!(method, "PUT" | "POST") && path.starts_with("/api/models/")
}

fn handle_models_request(method: &str, path: &str, body: &[u8]) -> (Response, bool) {
    let dir = models::models_dir();
    if path == "/api/models" {
        return match method {
            "GET" => (
                Response::json(200, "OK", models::list_models(&dir).to_string()),
                true,
            ),
            "HEAD" => (
                Response::json(200, "OK", models::list_models(&dir).to_string()),
                false,
            ),
            _ => {
                let mut resp = Response::json(
                    405,
                    "Method Not Allowed",
                    r#"{"error":"method_not_allowed"}"#.to_owned(),
                );
                resp.allow = Some("GET, HEAD");
                (resp, true)
            }
        };
    }
    let raw_name = path.trim_start_matches("/api/models/");
    let decoded = percent_decode(raw_name);
    let result = match method {
        "PUT" | "POST" => models::save_model(&dir, &decoded, body),
        "DELETE" => models::delete_model(&dir, &decoded),
        _ => {
            let mut resp = Response::json(
                405,
                "Method Not Allowed",
                r#"{"error":"method_not_allowed"}"#.to_owned(),
            );
            resp.allow = Some("PUT, POST, DELETE");
            return (resp, true);
        }
    };
    match result {
        Ok(val) => (Response::json(200, "OK", val.to_string()), true),
        Err((code, msg)) => {
            let reason = match code {
                400 => "Bad Request",
                404 => "Not Found",
                413 => "Payload Too Large",
                _ => "Internal Server Error",
            };
            (
                Response::json(
                    code,
                    reason,
                    serde_json::json!({ "ok": false, "error": msg }).to_string(),
                ),
                true,
            )
        }
    }
}

fn parse_after_query(query: Option<&str>) -> u64 {
    let Some(q) = query else { return 0 };
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "after"
            && let Ok(n) = v.parse::<u64>()
        {
            return n;
        }
    }
    0
}

fn route_path(path: &str, web_dir: Option<&Path>, has_bridge: bool) -> Response {
    match path {
        "/health" => Response::json(
            200,
            "OK",
            format!(r#"{{"status":"ok","service":"helios-api","version":"{VERSION}"}}"#),
        ),
        "/v1/info" => {
            let arch = env::consts::ARCH;
            let ui = web_dir.is_some();
            // A Linux board serves every module of the API; an MCU board names the ones its build has.
            let modules = api::Module::ALL
                .iter()
                .map(|m| format!("\"{}\"", m.name()))
                .collect::<Vec<_>>()
                .join(",");
            let api_version = api::API_VERSION;
            Response::json(
                200,
                "OK",
                format!(
                    r#"{{"product":"helios-next","version":"{VERSION}","arch":"{arch}","ui":{ui},"bridge":{has_bridge},"api":{api_version},"modules":[{modules}],"stack":["lemnos","orion","styx","daedalus","eidos"]}}"#
                ),
            )
        }
        _ => {
            if !path.starts_with("/v1/")
                && !path.starts_with("/api/")
                && let Some(dir) = web_dir
                && let Some(resp) = serve_web_asset(dir, path)
            {
                return resp;
            }
            if path == "/" {
                let arch = env::consts::ARCH;
                let body = format!(
                    "<!doctype html>\n\
                     <html lang=\"en\">\n\
                     <head><meta charset=\"utf-8\"><title>HeliOS next</title></head>\n\
                     <body>\n\
                     <h1>HeliOS next — API Ready</h1>\n\
                     <p>Service: <code>helios-api {VERSION}</code> ({arch})</p>\n\
                     <ul>\n\
                     <li><a href=\"/health\">/health</a></li>\n\
                     <li><a href=\"/v1/info\">/v1/info</a></li>\n\
                     </ul>\n\
                     </body>\n\
                     </html>\n"
                );
                return Response::html(200, "OK", body);
            }
            let escaped = escape_json_str(path);
            Response::json(
                404,
                "Not Found",
                format!(r#"{{"error":"not_found","path":"{escaped}"}}"#),
            )
        }
    }
}

fn serve_web_asset(web_dir: &Path, request_path: &str) -> Option<Response> {
    let trimmed = request_path.trim_start_matches('/');
    let rel = if trimmed.is_empty() {
        Path::new("index.html")
    } else {
        Path::new(trimmed)
    };

    for comp in rel.components() {
        if !matches!(comp, Component::Normal(_)) {
            return None;
        }
    }

    let candidate = web_dir.join(rel);
    if let Ok(canonical) = fs::canonicalize(&candidate)
        && canonical.starts_with(web_dir)
        && canonical.is_file()
        && let Ok(bytes) = fs::read(&canonical)
    {
        let content_type = mime_type_for(&canonical);
        let cache = if trimmed.starts_with("assets/") {
            "public, max-age=31536000, immutable"
        } else {
            "no-store"
        };
        return Some(Response::asset(content_type, cache, bytes));
    }

    let has_extension = rel
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.contains('.'));
    if !has_extension {
        let index = web_dir.join("index.html");
        if let Ok(bytes) = fs::read(index) {
            return Some(Response::asset(
                "text/html; charset=utf-8",
                "no-store",
                bytes,
            ));
        }
    }

    None
}

fn mime_type_for(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "glb" => "model/gltf-binary",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Writes every slice in `slices` via `write_vectored` (handling short writes & `EINTR`) so HTTP
/// headers + payloads and MJPEG multipart frames flush in a single kernel syscall.
fn write_all_vectored(writer: &mut impl Write, slices: &[IoSlice<'_>]) -> io::Result<()> {
    let mut idx = 0usize;
    let mut offset = 0usize;
    let mut bufs = [IoSlice::new(&[]); 4];
    while idx < slices.len() {
        let mut count = 0usize;
        for (slot, src) in bufs.iter_mut().zip(&slices[idx..]) {
            let data = if count == 0 { &src[offset..] } else { &src[..] };
            if !data.is_empty() {
                *slot = IoSlice::new(data);
                count += 1;
            }
        }
        if count == 0 {
            break;
        }
        match writer.write_vectored(&bufs[..count]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole vectored buffer",
                ));
            }
            Ok(mut n) => {
                while idx < slices.len() && n > 0 {
                    let rem = slices[idx].len() - offset;
                    if n >= rem {
                        n -= rem;
                        idx += 1;
                        offset = 0;
                    } else {
                        offset += n;
                        n = 0;
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn write_response(
    writer: &mut impl Write,
    response: &Response,
    include_body: bool,
) -> io::Result<()> {
    let mut num = core::fmt::NumBuffer::new();
    let mut header = String::with_capacity(192);
    header.push_str("HTTP/1.1 ");
    header.push_str(u64::from(response.status_code).format_into(&mut num));
    header.push(' ');
    header.push_str(response.reason);
    header.push_str("\r\nContent-Type: ");
    header.push_str(response.content_type);
    header.push_str("\r\nContent-Length: ");
    header.push_str((response.body.len() as u64).format_into(&mut num));
    header.push_str("\r\nCache-Control: ");
    header.push_str(response.cache_control);
    header.push_str("\r\nConnection: close\r\n");
    if let Some(allow) = response.allow {
        header.push_str("Allow: ");
        header.push_str(allow);
        header.push_str("\r\n");
    }
    header.push_str("\r\n");

    if include_body && !response.body.is_empty() {
        write_all_vectored(
            writer,
            &[
                IoSlice::new(header.as_bytes()),
                IoSlice::new(&response.body),
            ],
        )
    } else {
        writer.write_all(header.as_bytes())
    }
}

fn escape_json_str(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(unix)]
mod sys {
    use core::ffi::{c_int, c_long, c_short, c_ulong};
    use std::io;
    use std::net::TcpListener;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::SHUTDOWN;

    const SIGINT: c_int = 2;
    const SIGTERM: c_int = 15;
    const POLLIN: c_short = 0x0001;

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: c_short,
        revents: c_short,
    }

    type SigHandler = extern "C" fn(c_int);

    unsafe extern "C" {
        fn signal(sig: c_int, handler: SigHandler) -> usize;
        fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
        fn clock_gettime(clock: c_int, now: *mut TimeSpec) -> c_int;
    }

    const CLOCK_MONOTONIC: c_int = 1;

    #[repr(C)]
    struct TimeSpec {
        seconds: c_long,
        nanos: c_long,
    }

    pub fn monotonic_ns() -> u64 {
        let mut now = TimeSpec {
            seconds: 0,
            nanos: 0,
        };
        // SAFETY: `now` is a valid pointer to a `timespec` for the duration of the call.
        unsafe { clock_gettime(CLOCK_MONOTONIC, &raw mut now) };
        now.seconds as u64 * 1_000_000_000 + now.nanos as u64
    }

    extern "C" fn handle_signal(_sig: c_int) {
        SHUTDOWN.store(true, Ordering::Relaxed);
    }

    pub fn install_signal_handlers() {
        // SAFETY: `handle_signal` only performs an async-signal-safe atomic store.
        unsafe {
            let _ = signal(SIGINT, handle_signal);
            let _ = signal(SIGTERM, handle_signal);
        }
    }

    pub fn wait_readable(listener: &TcpListener, timeout: Duration) -> io::Result<bool> {
        let mut pfd = PollFd {
            fd: listener.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        };
        let timeout_ms = c_int::try_from(timeout.as_millis()).unwrap_or(c_int::MAX);
        // SAFETY: `pfd` is a valid pointer to one initialized `PollFd` for the duration of `poll`.
        let rc = unsafe { poll(&raw mut pfd, 1, timeout_ms) };
        if rc > 0 {
            Ok((pfd.revents & POLLIN) != 0)
        } else if rc == 0 {
            Ok(false)
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(err)
            }
        }
    }
}

#[cfg(not(unix))]
mod sys {
    use std::io;
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    pub fn install_signal_handlers() {}

    pub fn monotonic_ns() -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_nanos() as u64
    }

    pub fn wait_readable(_listener: &TcpListener, timeout: Duration) -> io::Result<bool> {
        thread::sleep(timeout.min(Duration::from_millis(25)));
        Ok(true)
    }
}

use sys::{install_signal_handlers, wait_readable};

/// The board's `CLOCK_MONOTONIC` now, in nanoseconds: the clock a frame's capture time is on.
pub(crate) fn monotonic_ns() -> u64 {
    sys::monotonic_ns()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn body_str(resp: &Response) -> &str {
        std::str::from_utf8(&resp.body).expect("utf-8 body")
    }

    #[test]
    fn the_security_switch_holds_the_board_and_not_its_page() {
        let view = env::temp_dir().join(format!("helios-api-security-{}", std::process::id()));
        let _ = fs::remove_file(&view);
        let held = |line: &str| {
            let raw = format!("{line} HTTP/1.1\r\nHost: x");
            held_by_security(&raw, parse_stream_request(&raw).is_some(), &view)
                .map(|r| r.status_code)
        };
        let board = [
            "POST /call",
            "GET /updates?after=3",
            "GET /stream",
            "GET /camera/stream/cam0.mjpg?fps=5",
            "GET /api/models",
            "PUT /api/models/x.tflite",
        ];
        let page = ["GET /", "GET /assets/app.js", "GET /health", "GET /v1/info"];
        for off in [None, Some("off\ngeneration 2\n")] {
            if let Some(text) = off {
                fs::write(&view, text).expect("write the view");
            }
            for line in board.iter().chain(&page) {
                assert_eq!(held(line), None, "{line} with the switch off");
            }
        }
        for on in ["on\ngeneration 3\n", "", "off\n"] {
            fs::write(&view, on).expect("write the view");
            for line in board {
                assert_eq!(held(line), Some(403), "{line} with the switch {on:?}");
            }
            for line in page {
                assert_eq!(held(line), None, "{line} with the switch {on:?}");
            }
        }
        fs::remove_file(&view).expect("remove the view");
    }

    #[test]
    fn health_endpoint_returns_ok_json() {
        let sd = AtomicBool::new(false);
        let (resp, include_body) = dispatch_request(
            "GET /health HTTP/1.1\r\nHost: localhost",
            &[],
            None,
            None,
            &sd,
        );
        assert!(include_body);
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.content_type, "application/json");
        assert_eq!(
            body_str(&resp),
            format!(r#"{{"status":"ok","service":"helios-api","version":"{VERSION}"}}"#)
        );
    }

    #[test]
    fn info_endpoint_lists_stack_and_arch() {
        let sd = AtomicBool::new(false);
        let (resp, include_body) = dispatch_request(
            "GET /v1/info HTTP/1.1\r\nHost: localhost",
            &[],
            None,
            None,
            &sd,
        );
        assert!(include_body);
        assert_eq!(resp.status_code, 200);
        let body = body_str(&resp);
        assert!(body.contains(r#""product":"helios-next""#));
        assert!(body.contains(r#""ui":false"#));
        assert!(body.contains(r#""stack":["lemnos","orion","styx","daedalus","eidos"]"#));
        assert!(body.contains(r#""modules":["core","board","#), "{body}");
    }

    #[test]
    fn static_web_dir_serves_spa_assets_and_blocks_traversal() {
        let sd = AtomicBool::new(false);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let root = env::temp_dir().join(format!("helios-api-web-{stamp}-{}", std::process::id()));
        fs::create_dir_all(root.join("assets")).expect("mkdir assets");
        fs::write(
            root.join("index.html"),
            b"<!doctype html><div id=app>Atlas</div>",
        )
        .expect("write index");
        fs::write(root.join("assets/app.js"), b"console.log('ok');").expect("write js");

        let web_dir = resolve_web_dir(Some(root.clone())).expect("resolve web dir");
        let (root_resp, _) = dispatch_request(
            "GET / HTTP/1.1\r\nHost: localhost",
            &[],
            Some(&web_dir),
            None,
            &sd,
        );
        assert_eq!(root_resp.status_code, 200);
        assert!(body_str(&root_resp).contains("Atlas"));

        let (traversal, _) = dispatch_request(
            "GET /../etc/passwd HTTP/1.1\r\nHost: localhost",
            &[],
            Some(&web_dir),
            None,
            &sd,
        );
        assert_eq!(traversal.status_code, 404);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn post_call_snapshot_and_updates_work_over_tcp() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        listener.set_nonblocking(true).expect("set nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let shutdown = Arc::new(AtomicBool::new(false));
        let bridge = Bridge::start(VERSION, Arc::clone(&shutdown));
        let server_shutdown = Arc::clone(&shutdown);

        let handle =
            thread::spawn(move || serve_until(&listener, None, Some(bridge), &server_shutdown));

        let payload = br#"{"name":"snapshot","args":null}"#;
        let mut stream = TcpStream::connect(addr).expect("connect");
        let req = format!(
            "POST /call HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            payload.len()
        );
        stream.write_all(req.as_bytes()).expect("write hdr");
        stream.write_all(payload).expect("write body");
        let mut out = String::new();
        stream.read_to_string(&mut out).expect("read response");
        assert!(out.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(out.contains(r#""mode":"real""#));
        assert!(out.contains(r#""inventory""#));

        shutdown.store(true, Ordering::Relaxed);
        handle
            .join()
            .expect("server thread panicked")
            .expect("server returned error");
    }

    /// The response's head to `GET <target>` with `Host: <host>`, over TCP.
    fn head_of(addr: std::net::SocketAddr, target: &str, host: &str) -> String {
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let req = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: curl/8\r\n\r\n");
        stream.write_all(req.as_bytes()).expect("write");
        let mut got = Vec::new();
        let mut byte = [0_u8; 1];
        while !got.ends_with(b"\r\n\r\n") && stream.read(&mut byte).expect("read") == 1 {
            got.push(byte[0]);
        }
        String::from_utf8_lossy(&got).into_owned()
    }

    #[test]
    fn an_alias_host_gets_its_cameras_stream_at_the_root_and_any_other_the_page() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        listener.set_nonblocking(true).expect("set nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let shutdown = Arc::new(AtomicBool::new(false));
        let bridge = Bridge::start(VERSION, Arc::clone(&shutdown));
        bridge.set_alias_preview_for_test("limelight", "styx.lemnos:cam0-sensor.preview");
        let web = env::temp_dir().join(format!("helios-api-alias-web-{}", std::process::id()));
        fs::create_dir_all(&web).unwrap();
        fs::write(web.join("index.html"), "<html>HeliOS</html>").unwrap();
        let server_shutdown = Arc::clone(&shutdown);
        let server_web = web.clone();
        let handle = thread::spawn(move || {
            serve_until(
                &listener,
                Some(Arc::from(server_web.as_path())),
                Some(bridge),
                &server_shutdown,
            )
        });

        for host in [
            "limelight.local:5800",
            "limelight.local",
            "LimeLight.local.:5800",
        ] {
            let head = head_of(addr, "/", host);
            assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{host}: {head}");
            assert!(head.contains("multipart/x-mixed-replace"), "{host}: {head}");
        }
        for host in [
            "raze-front.local:5800",
            "10.63.90.11:5800",
            "limelight-2.local",
            "limelight",
        ] {
            let head = head_of(addr, "/", host);
            assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{host}: {head}");
            assert!(head.contains("text/html"), "{host}: {head}");
        }
        // Only the root: the alias's Host still reaches the board's other paths.
        let health = head_of(addr, "/health", "limelight.local:5800");
        assert!(health.contains("application/json"), "{health}");

        shutdown.store(true, Ordering::Relaxed);
        handle
            .join()
            .expect("server thread panicked")
            .expect("server returned error");
        let _ = fs::remove_dir_all(&web);
    }

    #[test]
    fn stream_request_parses_mjpg_paths_percent_encoding_and_fps() {
        let plain = parse_stream_request("GET /stream HTTP/1.1\r\nHost: raze").expect("plain");
        assert_eq!(plain.topic, orion_bridge::DEFAULT_PREVIEW);
        assert_eq!(plain.max_fps, None);

        let elastic = parse_stream_request("GET /stream.mjpg?fps=30 HTTP/1.1\r\nHost: raze")
            .expect("elastic mjpg");
        assert_eq!(elastic.topic, orion_bridge::DEFAULT_PREVIEW);
        assert_eq!(elastic.max_fps, Some(30));

        let cam = parse_stream_request(
            "GET /camera/stream/styx.lemnos%3Acam0-sensor.preview.mjpg?fps=15 HTTP/1.1\r\n",
        )
        .expect("named camera mjpg");
        assert_eq!(cam.topic, "styx.lemnos:cam0-sensor.preview");
        assert_eq!(cam.max_fps, Some(15));

        let clamped = parse_stream_request("GET /stream.mjpeg?fps=500 HTTP/1.1\r\n").expect("fps");
        assert_eq!(clamped.max_fps, Some(120));

        assert!(parse_stream_request("POST /stream.mjpg HTTP/1.1\r\n").is_none());
        assert!(parse_stream_request("GET /health HTTP/1.1\r\n").is_none());
    }
}
