mod history;
mod model;
mod providers;
mod store;

use providers::Provider;
use std::{
    env,
    io::{self, BufWriter, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use store::Store;

const CONNECT_LIMIT: usize = 64;
const CONNECTION_STACK: usize = 512 * 1024;
const HEADER_LIMIT: usize = 8192;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

struct Server {
    store: Arc<Store>,
    token: Option<String>,
    connections: AtomicUsize,
}

impl Server {
    fn try_acquire_connection(&self) -> bool {
        let mut current = self.connections.load(Ordering::Relaxed);
        loop {
            if current >= CONNECT_LIMIT {
                return false;
            }
            match self.connections.compare_exchange_weak(
                current,
                current + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }
}

struct ConnectionSlot(Arc<Server>);

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::Relaxed);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[allow(deprecated, reason = "Use the smaller Ring backend for this prototype")]
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("configure TLS");
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(8)))
        .max_idle_connections_per_host(1)
        .build()
        .new_agent();
    let interval = env::var("USAGE_REFRESH_SECONDS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| (1..=86400).contains(n))
        .unwrap_or(300);
    let addr = env::var("USAGE_API_ADDR").unwrap_or_else(|_| "127.0.0.1:8787".into());
    let token = env::var("USAGE_API_TOKEN").ok().filter(|s| !s.is_empty());
    let allow_noauth = env::var("USAGE_API_ALLOW_NOAUTH")
        .ok()
        .is_some_and(|v| v == "1");
    if let Err(message) = check_bind_auth(&addr, token.as_deref(), allow_noauth) {
        eprintln!("{message}");
        std::process::exit(2);
    }
    let listener = TcpListener::bind(&addr)?;
    let store = Arc::new(Store::new());
    store.start_workers(agent, Duration::from_secs(interval))?;
    let server = Arc::new(Server {
        store,
        token,
        connections: AtomicUsize::new(0),
    });
    eprintln!("Listening on {}", listener.local_addr()?);

    for socket in listener.incoming() {
        let Ok(stream) = socket else { continue };
        if !server.try_acquire_connection() {
            reject_overloaded(stream);
            continue;
        }
        let slot = ConnectionSlot(Arc::clone(&server));
        let _ = thread::Builder::new()
            .stack_size(CONNECTION_STACK)
            .spawn(move || {
                let _ = serve(stream, &slot.0);
                drop(slot);
            });
    }
    Ok(())
}

/// Over-cap connections get a best-effort single-write 503 without spawning a thread; the short
/// write timeout caps any accept-loop stalls well below 50 ms.
fn reject_overloaded(mut stream: TcpStream) {
    const RESPONSE: &[u8] = concat!(
        "HTTP/1.1 503 Service Unavailable\r\n",
        "Content-Type: application/json\r\n",
        "Content-Length: 32\r\n",
        "Cache-Control: no-store\r\n",
        "Retry-After: 1\r\n",
        "Connection: close\r\n",
        "\r\n",
        "{\"error\":\"too_many_connections\"}"
    )
    .as_bytes();
    let _ = stream.set_write_timeout(Some(Duration::from_millis(20)));
    let _ = stream.write_all(RESPONSE);
}

fn serve(mut stream: TcpStream, server: &Server) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(SOCKET_TIMEOUT))?;
    let mut input = [0; HEADER_LIMIT];
    let mut filled = 0;
    let mut writer = BufWriter::new(stream.try_clone()?);
    for request_number in 1..=1024 {
        let deadline = Instant::now() + SOCKET_TIMEOUT;
        while !input[..filled].windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            if filled == input.len() {
                return respond(
                    &mut writer,
                    "431 Request Header Fields Too Large",
                    br#"{"error":"headers_too_large"}"#,
                    true,
                );
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            stream.set_read_timeout(Some(remaining))?;
            let n = stream.read(&mut input[filled..])?;
            if n == 0 {
                return Ok(());
            }
            filled += n;
        }
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut req = httparse::Request::new(&mut headers);
        let Ok(httparse::Status::Complete(consumed)) = req.parse(&input[..filled]) else {
            return respond(
                &mut writer,
                "400 Bad Request",
                br#"{"error":"invalid_request"}"#,
                true,
            );
        };
        if req.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("transfer-encoding")
                || (h.name.eq_ignore_ascii_case("content-length") && h.value != b"0")
        }) {
            return respond(
                &mut writer,
                "400 Bad Request",
                br#"{"error":"request_body_unsupported"}"#,
                true,
            );
        }
        let mut close = request_number == 1024
            || req.version != Some(1)
            || req.headers.iter().any(|h| {
                h.name.eq_ignore_ascii_case("connection")
                    && h.value
                        .split(|&b| b == b',')
                        .any(|v| v.trim_ascii().eq_ignore_ascii_case(b"close"))
            });
        route(&mut writer, server, &req, &mut close)?;
        if close {
            return Ok(());
        }
        input.copy_within(consumed..filled, 0);
        filled -= consumed;
    }
    Ok(())
}

fn route(
    writer: &mut impl Write,
    server: &Server,
    req: &httparse::Request<'_, '_>,
    close: &mut bool,
) -> io::Result<()> {
    let target = req.path.unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/healthz"
        && server
            .token
            .as_ref()
            .is_some_and(|token| !authorized(req, token))
    {
        *close = true;
        return respond(
            writer,
            "401 Unauthorized",
            br#"{"error":"unauthorized"}"#,
            *close,
        );
    }
    if req.method != Some("GET") {
        return respond(
            writer,
            "405 Method Not Allowed",
            br#"{"error":"method_not_allowed"}"#,
            *close,
        );
    }
    let fresh = || query.split('&').any(|param| param == "fresh=1");
    match path {
        "/healthz" => respond(writer, "200 OK", br#"{"ok":true}"#, *close),
        "/v1/t3/quota" => respond(writer, "200 OK", &server.store.snapshot().t3, *close),
        "/v1/history" => {
            let (status, body) = history::history(query);
            match status {
                200 => respond(writer, "200 OK", &body, *close),
                503 => respond_extra(
                    writer,
                    "503 Service Unavailable",
                    &body,
                    *close,
                    Some(("Retry-After", "5")),
                ),
                _ => respond(writer, "400 Bad Request", &body, *close),
            }
        }
        "/v1/limits" => {
            let snapshot = if fresh() {
                server.store.refresh(&Provider::ALL)
            } else {
                server.store.snapshot()
            };
            respond(writer, "200 OK", &snapshot.all, *close)
        }
        _ => {
            let provider = path.strip_prefix("/v1/limits/").and_then(|id| {
                Provider::ALL
                    .into_iter()
                    .find(|provider| provider.id() == id)
            });
            if let Some(provider) = provider {
                let snapshot = if fresh() {
                    server.store.refresh(&[provider])
                } else {
                    server.store.snapshot()
                };
                return respond(writer, "200 OK", &snapshot.one[provider as usize], *close);
            }
            respond(writer, "404 Not Found", br#"{"error":"not_found"}"#, *close)
        }
    }
}

fn authorized(req: &httparse::Request<'_, '_>, token: &str) -> bool {
    let mut headers = req
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("authorization"));
    let Some(header) = headers.next() else {
        return false;
    };
    if headers.next().is_some() {
        return false;
    }
    let value = header.value.trim_ascii();
    let Some((scheme, secret)) = value.split_at_checked(7) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case(b"bearer ") || secret.len() != token.len() {
        return false;
    }
    let different = secret
        .iter()
        .zip(token.as_bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    std::hint::black_box(different) == 0
}

fn is_loopback_bind(addr: &str) -> bool {
    use std::net::ToSocketAddrs;
    let Ok(addrs) = addr.to_socket_addrs() else {
        return false;
    };
    let mut any = false;
    for addr in addrs {
        any = true;
        if !addr.ip().is_loopback() {
            return false;
        }
    }
    any
}

fn check_bind_auth(addr: &str, token: Option<&str>, allow_noauth: bool) -> Result<(), String> {
    if token.is_some() || allow_noauth || is_loopback_bind(addr) {
        return Ok(());
    }
    Err(format!(
        "refusing to start: USAGE_API_ADDR={addr} is not a loopback address and USAGE_API_TOKEN is not set; set USAGE_API_TOKEN, bind a loopback address, or set USAGE_API_ALLOW_NOAUTH=1"
    ))
}

fn respond(writer: &mut impl Write, status: &str, body: &[u8], close: bool) -> io::Result<()> {
    respond_extra(writer, status, body, close, None)
}

fn respond_extra(
    writer: &mut impl Write,
    status: &str,
    body: &[u8],
    close: bool,
    extra: Option<(&str, &str)>,
) -> io::Result<()> {
    write!(
        writer,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\n",
        body.len(),
    )?;
    if let Some((name, value)) = extra {
        write!(writer, "{name}: {value}\r\n")?;
    }
    write!(
        writer,
        "Connection: {}\r\n\r\n",
        if close { "close" } else { "keep-alive" },
    )?;
    writer.write_all(body)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_stack_is_512_kib() {
        assert_eq!(CONNECTION_STACK, 512 * 1024);
    }

    #[test]
    fn connection_limit_acquisition_stops_at_cap() {
        let server = Server {
            store: Arc::new(Store::new()),
            token: None,
            connections: AtomicUsize::new(0),
        };
        for _ in 0..CONNECT_LIMIT {
            assert!(server.try_acquire_connection());
        }
        assert!(!server.try_acquire_connection());
        assert_eq!(server.connections.load(Ordering::Relaxed), CONNECT_LIMIT);
    }

    fn serve_one(server: Arc<Server>, request: &[u8]) -> String {
        use std::io::{Read as _, Write as _};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = serve(stream, &server);
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.write_all(request).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        handle.join().unwrap();
        String::from_utf8(response).unwrap()
    }

    #[test]
    fn unauthorized_response_closes_connection() {
        let server = Arc::new(Server {
            store: Arc::new(Store::new()),
            token: Some("secret".to_owned()),
            connections: AtomicUsize::new(0),
        });
        let response = serve_one(
            server,
            b"GET /v1/limits HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(response.starts_with("HTTP/1.1 401 Unauthorized\r\n"));
        assert!(response.contains("Connection: close\r\n"));
        assert!(response.ends_with(r#"{"error":"unauthorized"}"#));
    }

    #[test]
    fn oversized_header_response_closes_connection() {
        let server = Arc::new(Server {
            store: Arc::new(Store::new()),
            token: None,
            connections: AtomicUsize::new(0),
        });
        let response = serve_one(server, &vec![b'a'; HEADER_LIMIT]);
        assert!(response.starts_with("HTTP/1.1 431 Request Header Fields Too Large\r\n"));
        assert!(response.contains("Connection: close\r\n"));
        assert!(response.ends_with(r#"{"error":"headers_too_large"}"#));
    }

    #[test]
    fn overloaded_connection_gets_503_json() {
        use std::io::Read as _;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).unwrap();
            response
        });
        let (stream, _) = listener.accept().unwrap();
        let started = Instant::now();
        reject_overloaded(stream);
        assert!(started.elapsed() < Duration::from_millis(50));
        let response = String::from_utf8(client.join().unwrap()).unwrap();
        assert!(response.starts_with("HTTP/1.1 503 Service Unavailable\r\n"));
        assert!(response.contains("Content-Type: application/json\r\n"));
        assert!(response.contains("Retry-After: 1\r\n"));
        assert!(response.contains("Connection: close\r\n"));
        assert!(response.ends_with("\r\n\r\n{\"error\":\"too_many_connections\"}"));
    }

    #[test]
    fn bind_auth_requires_token_on_non_loopback() {
        assert!(check_bind_auth("127.0.0.1:8787", None, false).is_ok());
        assert!(check_bind_auth("[::1]:8787", None, false).is_ok());
        assert!(check_bind_auth("127.0.0.1:8787", None, false).is_ok());
        assert!(check_bind_auth("100.64.0.1:8787", Some("secret"), false).is_ok());
        assert!(check_bind_auth("0.0.0.0:8787", Some("secret"), false).is_ok());
        assert!(check_bind_auth("100.64.0.1:8787", None, true).is_ok());
        for addr in ["100.64.0.1:8787", "0.0.0.0:8787", "[::]:8787"] {
            let error = check_bind_auth(addr, None, false).unwrap_err();
            assert!(error.contains("USAGE_API_TOKEN"), "{error}");
            assert!(error.contains("USAGE_API_ALLOW_NOAUTH"), "{error}");
        }
        assert!(is_loopback_bind("127.0.0.1:8787"));
        assert!(is_loopback_bind("127.5.5.5:1"));
        assert!(is_loopback_bind("[::1]:8787"));
        assert!(!is_loopback_bind("100.64.0.1:8787"));
        assert!(!is_loopback_bind("0.0.0.0:8787"));
    }
}
