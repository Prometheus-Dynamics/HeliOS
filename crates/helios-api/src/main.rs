use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const DEFAULT_BIND: &str = "0.0.0.0:5800";
const DEFAULT_WEB_DIR: &str = "/usr/share/helios-ui";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_REQUEST_BYTES: usize = 8192;
const IO_TIMEOUT: Duration = Duration::from_secs(2);

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

fn main() {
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

    let bound = listener
        .local_addr()
        .map_or_else(|_| bind_addr.clone(), |addr| addr.to_string());
    match &web_dir {
        Some(dir) => eprintln!(
            "helios-api {VERSION} listening on http://{bound} (web_dir={})",
            dir.display()
        ),
        None => eprintln!("helios-api {VERSION} listening on http://{bound} (status page only)"),
    }

    if let Err(err) = serve_until(&listener, web_dir.as_deref(), &SHUTDOWN) {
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
    web_dir: Option<&Path>,
    shutdown: &AtomicBool,
) -> io::Result<()> {
    while !shutdown.load(Ordering::Relaxed) {
        if !wait_readable(listener, Duration::from_millis(200))? {
            continue;
        }

        loop {
            match listener.accept() {
                Ok((stream, _peer)) => {
                    if let Err(err) = handle_connection(stream, web_dir) {
                        eprintln!("helios-api: connection error: {err}");
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => break,
                Err(err) => return Err(err),
            }
        }
    }
    Ok(())
}

fn handle_connection(mut stream: TcpStream, web_dir: Option<&Path>) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;

    let mut buf = [0u8; MAX_REQUEST_BYTES];
    let mut len = 0usize;

    while len < buf.len() {
        match stream.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => {
                len += n;
                if buf[..len].windows(4).any(|w| w == b"\r\n\r\n")
                    || buf[..len].windows(2).any(|w| w == b"\n\n")
                {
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

    if len == 0 {
        return Ok(());
    }

    let request = String::from_utf8_lossy(&buf[..len]);
    let (response, include_body) = dispatch_request(&request, web_dir);
    write_response(&mut stream, &response, include_body)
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

fn dispatch_request(raw_request: &str, web_dir: Option<&Path>) -> (Response, bool) {
    let Some(first_line) = raw_request.lines().next() else {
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

    let include_body = match method {
        "GET" => true,
        "HEAD" => false,
        _ => {
            let mut resp = Response::json(
                405,
                "Method Not Allowed",
                r#"{"error":"method_not_allowed"}"#.to_owned(),
            );
            resp.allow = Some("GET, HEAD");
            return (resp, true);
        }
    };

    let path = target.split('?').next().unwrap_or(target);
    (route_path(path, web_dir), include_body)
}

fn route_path(path: &str, web_dir: Option<&Path>) -> Response {
    match path {
        "/health" => Response::json(
            200,
            "OK",
            format!(r#"{{"status":"ok","service":"helios-api","version":"{VERSION}"}}"#),
        ),
        "/v1/info" => {
            let arch = env::consts::ARCH;
            let ui = web_dir.is_some();
            Response::json(
                200,
                "OK",
                format!(
                    r#"{{"product":"helios-next","version":"{VERSION}","arch":"{arch}","ui":{ui},"stack":["lemnos","orion","styx","daedalus","eidos"]}}"#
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

    // SPA fallback for extensionless client routes (e.g., `/pipelines`, `/devices/raze`)
    let has_extension = rel
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.contains('.'));
    if !has_extension {
        let index = web_dir.join("index.html");
        if let Ok(bytes) = fs::read(index) {
            return Some(Response::asset("text/html; charset=utf-8", "no-store", bytes));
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
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn write_response(
    writer: &mut impl Write,
    response: &Response,
    include_body: bool,
) -> io::Result<()> {
    let mut header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: {}\r\nConnection: close\r\n",
        response.status_code,
        response.reason,
        response.content_type,
        response.body.len(),
        response.cache_control,
    );
    if let Some(allow) = response.allow {
        header.push_str("Allow: ");
        header.push_str(allow);
        header.push_str("\r\n");
    }
    header.push_str("\r\n");

    writer.write_all(header.as_bytes())?;
    if include_body {
        writer.write_all(&response.body)?;
    }
    writer.flush()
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
    use core::ffi::{c_int, c_short, c_ulong};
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

    pub fn wait_readable(_listener: &TcpListener, timeout: Duration) -> io::Result<bool> {
        thread::sleep(timeout.min(Duration::from_millis(25)));
        Ok(true)
    }
}

use sys::{install_signal_handlers, wait_readable};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn body_str(resp: &Response) -> &str {
        std::str::from_utf8(&resp.body).expect("utf-8 body")
    }

    #[test]
    fn health_endpoint_returns_ok_json() {
        let (resp, include_body) =
            dispatch_request("GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n", None);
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
        let (resp, include_body) =
            dispatch_request("GET /v1/info HTTP/1.1\r\nHost: localhost\r\n\r\n", None);
        assert!(include_body);
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.content_type, "application/json");
        let body = body_str(&resp);
        assert!(body.contains(r#""product":"helios-next""#));
        assert!(body.contains(&format!(r#""version":"{VERSION}""#)));
        assert!(body.contains(&format!(r#""arch":"{}""#, env::consts::ARCH)));
        assert!(body.contains(r#""ui":false"#));
        assert!(body.contains(r#""stack":["lemnos","orion","styx","daedalus","eidos"]"#));
    }

    #[test]
    fn root_endpoint_returns_html_status_page_without_web_dir() {
        let (resp, include_body) =
            dispatch_request("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n", None);
        assert!(include_body);
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.content_type, "text/html; charset=utf-8");
        assert!(body_str(&resp).contains("HeliOS next — API Ready"));
    }

    #[test]
    fn unknown_path_returns_404_json_with_escaped_path() {
        let (resp, include_body) = dispatch_request(
            "GET /missing/\"x\"?a=1 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            None,
        );
        assert!(include_body);
        assert_eq!(resp.status_code, 404);
        assert_eq!(resp.content_type, "application/json");
        assert_eq!(
            body_str(&resp),
            r#"{"error":"not_found","path":"/missing/\"x\""}"#
        );
    }

    #[test]
    fn head_and_method_not_allowed_work() {
        let (resp, include_body) =
            dispatch_request("HEAD /health?probe=1 HTTP/1.1\r\nHost: localhost\r\n\r\n", None);
        assert!(!include_body);
        assert_eq!(resp.status_code, 200);

        let (resp, include_body) =
            dispatch_request("POST /health HTTP/1.1\r\nHost: localhost\r\n\r\n", None);
        assert!(include_body);
        assert_eq!(resp.status_code, 405);
        assert_eq!(resp.allow, Some("GET, HEAD"));
    }

    #[test]
    fn static_web_dir_serves_spa_assets_and_blocks_traversal() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let root = env::temp_dir().join(format!("helios-api-web-{stamp}-{}", std::process::id()));
        fs::create_dir_all(root.join("assets")).expect("mkdir assets");
        fs::create_dir_all(root.join("models")).expect("mkdir models");
        fs::write(root.join("index.html"), b"<!doctype html><div id=app>Atlas</div>")
            .expect("write index");
        fs::write(root.join("assets/app.js"), b"console.log('ok');").expect("write js");
        fs::write(root.join("models/raze-case.glb"), b"glTF").expect("write glb");

        let web_dir = resolve_web_dir(Some(root.clone())).expect("resolve web dir");

        let (root_resp, _) =
            dispatch_request("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n", Some(&web_dir));
        assert_eq!(root_resp.status_code, 200);
        assert_eq!(root_resp.content_type, "text/html; charset=utf-8");
        assert_eq!(root_resp.cache_control, "no-store");
        assert!(body_str(&root_resp).contains("Atlas"));

        let (js_resp, _) = dispatch_request(
            "GET /assets/app.js HTTP/1.1\r\nHost: localhost\r\n\r\n",
            Some(&web_dir),
        );
        assert_eq!(js_resp.status_code, 200);
        assert_eq!(js_resp.content_type, "text/javascript; charset=utf-8");
        assert_eq!(js_resp.cache_control, "public, max-age=31536000, immutable");

        let (glb_resp, _) = dispatch_request(
            "GET /models/raze-case.glb HTTP/1.1\r\nHost: localhost\r\n\r\n",
            Some(&web_dir),
        );
        assert_eq!(glb_resp.status_code, 200);
        assert_eq!(glb_resp.content_type, "model/gltf-binary");
        assert_eq!(glb_resp.body, b"glTF");

        let (spa_resp, _) = dispatch_request(
            "GET /devices/raze/pipelines HTTP/1.1\r\nHost: localhost\r\n\r\n",
            Some(&web_dir),
        );
        assert_eq!(spa_resp.status_code, 200);
        assert_eq!(spa_resp.content_type, "text/html; charset=utf-8");
        assert!(body_str(&spa_resp).contains("Atlas"));

        let (missing_asset, _) = dispatch_request(
            "GET /assets/missing.js HTTP/1.1\r\nHost: localhost\r\n\r\n",
            Some(&web_dir),
        );
        assert_eq!(missing_asset.status_code, 404);

        let (traversal, _) = dispatch_request(
            "GET /../etc/passwd HTTP/1.1\r\nHost: localhost\r\n\r\n",
            Some(&web_dir),
        );
        assert_eq!(traversal.status_code, 404);

        let (info_resp, _) = dispatch_request(
            "GET /v1/info HTTP/1.1\r\nHost: localhost\r\n\r\n",
            Some(&web_dir),
        );
        assert!(body_str(&info_resp).contains(r#""ui":true"#));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tcp_server_serves_endpoints_and_shuts_down() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        listener.set_nonblocking(true).expect("set nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = Arc::clone(&shutdown);

        let handle = thread::spawn(move || serve_until(&listener, None, &server_shutdown));

        let http_get = |path: &str| -> String {
            let mut stream = TcpStream::connect(addr).expect("connect");
            let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            stream.write_all(req.as_bytes()).expect("write request");
            let mut out = String::new();
            stream.read_to_string(&mut out).expect("read response");
            out
        };

        let health = http_get("/health");
        assert!(health.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(
            health.ends_with(r#"{"status":"ok","service":"helios-api","version":"0.1.0-next"}"#)
        );

        let info = http_get("/v1/info");
        assert!(info.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(info.contains(r#""product":"helios-next""#));

        let index = http_get("/");
        assert!(index.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(index.contains("HeliOS next — API Ready"));

        let missing = http_get("/nope");
        assert!(missing.starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert!(missing.ends_with(r#"{"error":"not_found","path":"/nope"}"#));

        shutdown.store(true, Ordering::Relaxed);
        handle
            .join()
            .expect("server thread panicked")
            .expect("server returned error");
    }
}
