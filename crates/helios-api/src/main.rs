use std::env;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const DEFAULT_BIND: &str = "0.0.0.0:5800";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_REQUEST_BYTES: usize = 8192;
const IO_TIMEOUT: Duration = Duration::from_secs(2);

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

fn main() {
    install_signal_handlers();

    let bind_addr = env::var("HELIOS_BIND").unwrap_or_else(|_| DEFAULT_BIND.to_owned());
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
    eprintln!("helios-api {VERSION} listening on http://{bound}");

    if let Err(err) = serve_until(&listener, &SHUTDOWN) {
        eprintln!("helios-api: server error: {err}");
        std::process::exit(1);
    }

    eprintln!("helios-api: shutdown complete");
}

fn serve_until(listener: &TcpListener, shutdown: &AtomicBool) -> io::Result<()> {
    while !shutdown.load(Ordering::Relaxed) {
        if !wait_readable(listener, Duration::from_millis(200))? {
            continue;
        }

        loop {
            match listener.accept() {
                Ok((stream, _peer)) => {
                    if let Err(err) = handle_connection(stream) {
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

fn handle_connection(mut stream: TcpStream) -> io::Result<()> {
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
    let (response, include_body) = dispatch_request(&request);
    write_response(&mut stream, &response, include_body)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Response {
    status_code: u16,
    reason: &'static str,
    content_type: &'static str,
    allow: Option<&'static str>,
    body: String,
}

impl Response {
    fn json(status_code: u16, reason: &'static str, body: String) -> Self {
        Self {
            status_code,
            reason,
            content_type: "application/json",
            allow: None,
            body,
        }
    }

    fn html(status_code: u16, reason: &'static str, body: String) -> Self {
        Self {
            status_code,
            reason,
            content_type: "text/html; charset=utf-8",
            allow: None,
            body,
        }
    }
}

fn dispatch_request(raw_request: &str) -> (Response, bool) {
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
    (route_path(path), include_body)
}

fn route_path(path: &str) -> Response {
    match path {
        "/health" => Response::json(
            200,
            "OK",
            format!(r#"{{"status":"ok","service":"helios-api","version":"{VERSION}"}}"#),
        ),
        "/v1/info" => {
            let arch = env::consts::ARCH;
            Response::json(
                200,
                "OK",
                format!(
                    r#"{{"product":"helios-next","version":"{VERSION}","arch":"{arch}","stack":["lemnos","orion","styx","daedalus","eidos"]}}"#
                ),
            )
        }
        "/" => {
            let arch = env::consts::ARCH;
            let body = format!(
                "<!doctype html>\n\
                 <html lang=\"en\">\n\
                 <head><meta charset=\"utf-8\"><title>HeliOS next</title></head>\n\
                 <body>\n\
                 <h1>HeliOS next — Blank-Slate API Ready</h1>\n\
                 <p>Service: <code>helios-api {VERSION}</code> ({arch})</p>\n\
                 <ul>\n\
                 <li><a href=\"/health\">/health</a></li>\n\
                 <li><a href=\"/v1/info\">/v1/info</a></li>\n\
                 </ul>\n\
                 </body>\n\
                 </html>\n"
            );
            Response::html(200, "OK", body)
        }
        _ => {
            let escaped = escape_json_str(path);
            Response::json(
                404,
                "Not Found",
                format!(r#"{{"error":"not_found","path":"{escaped}"}}"#),
            )
        }
    }
}

fn write_response(
    writer: &mut impl Write,
    response: &Response,
    include_body: bool,
) -> io::Result<()> {
    let mut header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        response.status_code,
        response.reason,
        response.content_type,
        response.body.len(),
    );
    if let Some(allow) = response.allow {
        header.push_str("Allow: ");
        header.push_str(allow);
        header.push_str("\r\n");
    }
    header.push_str("\r\n");

    writer.write_all(header.as_bytes())?;
    if include_body {
        writer.write_all(response.body.as_bytes())?;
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

    #[test]
    fn health_endpoint_returns_ok_json() {
        let (resp, include_body) =
            dispatch_request("GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(include_body);
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.content_type, "application/json");
        assert_eq!(
            resp.body,
            format!(r#"{{"status":"ok","service":"helios-api","version":"{VERSION}"}}"#)
        );
    }

    #[test]
    fn info_endpoint_lists_stack_and_arch() {
        let (resp, include_body) =
            dispatch_request("GET /v1/info HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(include_body);
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.content_type, "application/json");
        assert!(resp.body.contains(r#""product":"helios-next""#));
        assert!(resp.body.contains(&format!(r#""version":"{VERSION}""#)));
        assert!(
            resp.body
                .contains(&format!(r#""arch":"{}""#, env::consts::ARCH))
        );
        assert!(
            resp.body
                .contains(r#""stack":["lemnos","orion","styx","daedalus","eidos"]"#)
        );
    }

    #[test]
    fn root_endpoint_returns_html_status_page() {
        let (resp, include_body) = dispatch_request("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(include_body);
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.content_type, "text/html; charset=utf-8");
        assert!(resp.body.contains("HeliOS next — Blank-Slate API Ready"));
    }

    #[test]
    fn unknown_path_returns_404_json_with_escaped_path() {
        let (resp, include_body) =
            dispatch_request("GET /missing/\"x\"?a=1 HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(include_body);
        assert_eq!(resp.status_code, 404);
        assert_eq!(resp.content_type, "application/json");
        assert_eq!(
            resp.body,
            r#"{"error":"not_found","path":"/missing/\"x\""}"#
        );
    }

    #[test]
    fn head_and_method_not_allowed_work() {
        let (resp, include_body) =
            dispatch_request("HEAD /health?probe=1 HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(!include_body);
        assert_eq!(resp.status_code, 200);

        let (resp, include_body) =
            dispatch_request("POST /health HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(include_body);
        assert_eq!(resp.status_code, 405);
        assert_eq!(resp.allow, Some("GET, HEAD"));
    }

    #[test]
    fn tcp_server_serves_endpoints_and_shuts_down() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        listener.set_nonblocking(true).expect("set nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = Arc::clone(&shutdown);

        let handle = thread::spawn(move || serve_until(&listener, &server_shutdown));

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
        assert!(index.contains("HeliOS next — Blank-Slate API Ready"));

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
