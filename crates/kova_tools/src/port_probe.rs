//! Process output parser and TCP listener probe for worktree Run services (`KOVA-105`).
//!
//! Parses common JVM / Node / Rust / generic server startup output lines (stripping ANSI escape
//! codes) and provides a non-blocking TCP loopback probe to confirm active listeners.

use std::time::Duration;

use kova_core::ListeningEndpoint;
use tokio::net::TcpStream;

/// Default timeout for a single loopback TCP listener probe.
pub const DEFAULT_TCP_PROBE_TIMEOUT: Duration = Duration::from_millis(150);

/// Event emitted by the listener output parser or process probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortProbeEvent {
    /// A confirmed listening endpoint was detected.
    Listening {
        /// Parsed or probed listening endpoint.
        endpoint: ListeningEndpoint,
    },
    /// The monitored process exited or stopped.
    Exited {
        /// Exit code (`None` when killed by signal or failed to start).
        exit_code: Option<i32>,
    },
}

/// Stateful per-run output monitor that deduplicates repeated listening announcements and tracks
/// exit transitions.
#[derive(Debug, Default, Clone)]
pub struct OutputPortMonitor {
    last_endpoint: Option<ListeningEndpoint>,
    exited: bool,
}

impl OutputPortMonitor {
    /// Creates a fresh output monitor.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_endpoint: None,
            exited: false,
        }
    }

    /// Feeds one `stdout`/`stderr` line and returns [`PortProbeEvent::Listening`] when a new or
    /// changed local listening endpoint is detected.
    pub fn observe_line(&mut self, line: &str) -> Option<PortProbeEvent> {
        if self.exited {
            return None;
        }
        let endpoint = parse_listening_endpoint(line)?;
        if self.last_endpoint.as_ref() == Some(&endpoint) {
            return None;
        }
        self.last_endpoint = Some(endpoint.clone());
        Some(PortProbeEvent::Listening { endpoint })
    }

    /// Records a TCP-probed listening endpoint if not already reported.
    pub fn observe_probed_endpoint(
        &mut self,
        endpoint: ListeningEndpoint,
    ) -> Option<PortProbeEvent> {
        if self.exited || endpoint.port == 0 {
            return None;
        }
        if self.last_endpoint.as_ref() == Some(&endpoint) {
            return None;
        }
        self.last_endpoint = Some(endpoint.clone());
        Some(PortProbeEvent::Listening { endpoint })
    }

    /// Marks the monitored process as exited and emits [`PortProbeEvent::Exited`] once.
    pub const fn observe_exit(&mut self, exit_code: Option<i32>) -> Option<PortProbeEvent> {
        if self.exited {
            return None;
        }
        self.exited = true;
        Some(PortProbeEvent::Exited { exit_code })
    }

    /// Returns the most recently detected listening endpoint, if any.
    #[must_use]
    pub const fn last_endpoint(&self) -> Option<&ListeningEndpoint> {
        self.last_endpoint.as_ref()
    }
}

/// Strips ANSI CSI (`\x1b[...`) and OSC (`\x1b]...\x07` / `\x1b]...\x1b\\`) escape sequences
/// from process output before parsing.
#[must_use]
pub fn strip_ansi_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek() {
                Some(&'[') => {
                    chars.next();
                    for seq_ch in chars.by_ref() {
                        if ('@'..='~').contains(&seq_ch) {
                            break;
                        }
                    }
                    continue;
                }
                Some(&']') => {
                    chars.next();
                    while let Some(seq_ch) = chars.next() {
                        if seq_ch == '\x07' {
                            break;
                        }
                        if seq_ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                    continue;
                }
                _ => {}
            }
        }
        out.push(ch);
    }
    out
}

/// Parses a single `stdout`/`stderr` line for a local listening endpoint.
///
/// Recognizes:
/// - Local HTTP/HTTPS URLs (`http://localhost:8080`, `http://127.0.0.1:3000/api`,
///   `https://[::1]:8443`, `http://0.0.0.0:5173/`)
/// - JVM server startup lines (`Tomcat started on port 8080 (http)`,
///   `Tomcat started on port(s): 8080 (http)`, `Netty started on port 8081`,
///   `Jetty started on port(s) 8080`, `Undertow started on port(s) 8080`)
/// - Generic listener announcements (`Listening on 127.0.0.1:8080`, `Listening on [::1]:8080`,
///   `Bound to 0.0.0.0:8080`, `Listening on port 8080`)
///
/// External (non-local) URLs and port `0` are intentionally ignored.
#[must_use]
pub fn parse_listening_endpoint(raw_line: &str) -> Option<ListeningEndpoint> {
    let cleaned = strip_ansi_codes(raw_line);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(endpoint) = parse_local_url(trimmed) {
        return Some(endpoint);
    }
    if let Some(endpoint) = parse_jvm_server_port(trimmed) {
        return Some(endpoint);
    }
    parse_generic_listener(trimmed)
}

/// Probes whether a TCP listener is currently accepting connections on `host:port`.
///
/// Wildcard bind hosts (`0.0.0.0`, `::`, `[::]`, `*`) are probed on `127.0.0.1`.
pub async fn probe_tcp_listening(host: &str, port: u16, timeout: Duration) -> bool {
    if port == 0 {
        return false;
    }
    let connect_host = match host.trim() {
        "" | "0.0.0.0" | "::" | "[::]" | "*" => "127.0.0.1",
        "[::1]" => "::1",
        other => other,
    };
    tokio::time::timeout(timeout, TcpStream::connect((connect_host, port)))
        .await
        .is_ok_and(|res| res.is_ok())
}

/// Confirms a parsed [`ListeningEndpoint`] by opening a short loopback TCP connection.
pub async fn confirm_tcp_endpoint(endpoint: &ListeningEndpoint, timeout: Duration) -> bool {
    probe_tcp_listening(&endpoint.host, endpoint.port, timeout).await
}

fn parse_local_url(line: &str) -> Option<ListeningEndpoint> {
    for scheme in ["https://", "http://"] {
        let mut offset = 0;
        while let Some(rel) = line[offset..].find(scheme) {
            let start = offset + rel;
            let after_scheme = &line[start + scheme.len()..];
            let token = after_scheme
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .trim_end_matches([',', '.', ';', ')', ']', '"', '\'', '│', '┃', '|']);
            if let Some((host, port, path)) = split_host_port_path(token)
                && is_local_bind_host(&host)
                && port > 0
            {
                let scheme_name = scheme.trim_end_matches("://");
                return Some(ListeningEndpoint::new(scheme_name, host, port, path));
            }
            offset = start + scheme.len();
        }
    }
    None
}

fn split_host_port_path(authority_and_path: &str) -> Option<(String, u16, String)> {
    let (authority, path) = match authority_and_path.find('/') {
        Some(idx) => {
            let raw_path = &authority_and_path[idx..];
            let normalized_path = if raw_path == "/" { "" } else { raw_path };
            (&authority_and_path[..idx], normalized_path.to_owned())
        }
        None => (authority_and_path, String::new()),
    };

    if let Some(rest) = authority.strip_prefix('[') {
        let end_bracket = rest.find(']')?;
        let host = format!("[{}]", &rest[..end_bracket]);
        let after_bracket = &rest[end_bracket + 1..];
        let port_str = after_bracket.strip_prefix(':')?;
        let port = parse_port_prefix(port_str)?;
        return Some((host, port, path));
    }

    let colon = authority.rfind(':')?;
    let host = &authority[..colon];
    let port_str = &authority[colon + 1..];
    if host.is_empty() {
        return None;
    }
    let port = parse_port_prefix(port_str)?;
    Some((host.to_owned(), port, path))
}

fn parse_jvm_server_port(line: &str) -> Option<ListeningEndpoint> {
    let lower = line.to_ascii_lowercase();
    let is_jvm_server = lower.contains("tomcat started on port")
        || lower.contains("netty started on port")
        || lower.contains("jetty started on port")
        || lower.contains("undertow started on port");
    if !is_jvm_server {
        return None;
    }

    let marker = "started on port";
    let idx = lower.find(marker)?;
    let tail = &line[idx + marker.len()..];
    let port = extract_first_port_number(tail)?;
    let scheme = if lower.contains("(https)") || lower.contains("with scheme https") {
        "https"
    } else {
        "http"
    };
    Some(ListeningEndpoint::new(scheme, "127.0.0.1", port, ""))
}

fn parse_generic_listener(line: &str) -> Option<ListeningEndpoint> {
    let lower = line.to_ascii_lowercase();
    let markers = [
        "listening on ",
        "listening at ",
        "bound to ",
        "serving on ",
        "started on port ",
        "started server on ",
        "running at ",
        "running on ",
    ];
    for marker in markers {
        let Some(idx) = lower.find(marker) else {
            continue;
        };
        let tail = line[idx + marker.len()..].trim();
        if let Some(first_token) = tail.split_whitespace().next() {
            let cleaned = first_token.trim_matches([',', '.', ';', ')', '"', '\'', '(', '`']);
            if let Some((host, port, _)) = split_host_port_path(cleaned)
                && is_local_bind_host(&host)
                && port > 0
            {
                let scheme = if lower.contains("https") || lower.contains("tls") {
                    "https"
                } else {
                    "http"
                };
                return Some(ListeningEndpoint::new(scheme, host, port, ""));
            }
        }
        if lower[idx..].contains("port")
            && let Some(port) = extract_first_port_number(tail)
        {
            let scheme = if lower.contains("https") {
                "https"
            } else {
                "http"
            };
            return Some(ListeningEndpoint::new(scheme, "127.0.0.1", port, ""));
        }
    }
    None
}

fn extract_first_port_number(text: &str) -> Option<u16> {
    for token in text.split(|c: char| !c.is_ascii_digit()) {
        if token.is_empty() {
            continue;
        }
        if let Ok(port) = token.parse::<u16>()
            && port > 0
        {
            return Some(port);
        }
        break;
    }
    None
}

fn parse_port_prefix(text: &str) -> Option<u16> {
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    let port = digits.parse::<u16>().ok()?;
    (port > 0).then_some(port)
}

fn is_local_bind_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "0.0.0.0" | "::1" | "[::1]" | "::" | "[::]" | "*"
    )
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert deterministic parser and TCP probe behavior"
)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn parses_spring_boot_tomcat_and_netty_lines() {
        let tomcat = parse_listening_endpoint(
            "2026-12-06 INFO o.s.b.w.e.tomcat.TomcatWebServer : Tomcat started on port 8123 (http) with context path ''",
        )
        .unwrap();
        assert_eq!(tomcat.port, 8123);
        assert_eq!(tomcat.scheme, "http");
        assert_eq!(tomcat.open_url(), "http://127.0.0.1:8123");

        let tomcat_legacy = parse_listening_endpoint(
            "Tomcat started on port(s): 8443 (https) with context path '/api'",
        )
        .unwrap();
        assert_eq!(tomcat_legacy.port, 8443);
        assert_eq!(tomcat_legacy.scheme, "https");

        let netty = parse_listening_endpoint("Netty started on port 9091").unwrap();
        assert_eq!(netty.port, 9091);
    }

    #[test]
    fn parses_local_urls_with_ansi_codes_and_ignores_external_urls() {
        let vite = parse_listening_endpoint("\x1b[32m  ➜  Local:   http://localhost:5173/\x1b[0m")
            .unwrap();
        assert_eq!(vite.host, "localhost");
        assert_eq!(vite.port, 5173);
        assert_eq!(vite.open_url(), "http://localhost:5173");

        let wildcard =
            parse_listening_endpoint("Quarkus listening on: http://0.0.0.0:8085/health").unwrap();
        assert_eq!(wildcard.port, 8085);
        assert_eq!(wildcard.open_url(), "http://127.0.0.1:8085/health");

        let ipv6 = parse_listening_endpoint("Server ready at https://[::1]:8443").unwrap();
        assert_eq!(ipv6.port, 8443);
        assert_eq!(ipv6.open_url(), "https://[::1]:8443");

        assert_eq!(
            parse_listening_endpoint("Downloading https://repo.maven.apache.org:443/maven2/foo"),
            None
        );
        assert_eq!(
            parse_listening_endpoint("Listening on http://127.0.0.1:0"),
            None
        );
    }

    #[test]
    fn parses_generic_host_port_and_port_announcements() {
        let axum = parse_listening_endpoint("INFO server: listening on 127.0.0.1:3030").unwrap();
        assert_eq!(axum.port, 3030);

        let generic = parse_listening_endpoint("App listening on port 4040").unwrap();
        assert_eq!(generic.port, 4040);
    }

    #[test]
    fn parses_vite_nextjs_cra_webpack_parcel_and_astro_dev_server_logs() {
        // Vite with nested ANSI color + bold codes around the port number
        let vite_ansi = parse_listening_endpoint(
            "\x1b[32m  ➜  \x1b[1mLocal:\x1b[22m   \x1b[36mhttp://localhost:\x1b[1m5173\x1b[22m/\x1b[39m",
        )
        .unwrap();
        assert_eq!(vite_ansi.host, "localhost");
        assert_eq!(vite_ansi.port, 5173);
        assert_eq!(vite_ansi.open_url(), "http://localhost:5173");

        // Vite on 127.0.0.1 with offset port
        let vite_ip = parse_listening_endpoint("  ➜  Local:   http://127.0.0.1:5174/").unwrap();
        assert_eq!(vite_ip.host, "127.0.0.1");
        assert_eq!(vite_ip.port, 5174);

        // OSC 8 terminal hyperlink
        let osc = parse_listening_endpoint(
            "\x1b]8;;http://localhost:5173/\x07http://localhost:5173/\x1b]8;;\x07",
        )
        .unwrap();
        assert_eq!(osc.port, 5173);

        // Next.js 14/15 format
        let next_modern =
            parse_listening_endpoint("\x1b[32m  - Local:        http://localhost:3000\x1b[0m")
                .unwrap();
        assert_eq!(next_modern.host, "localhost");
        assert_eq!(next_modern.port, 3000);

        // Next.js legacy format with url
        let next_legacy = parse_listening_endpoint(
            "ready - started server on 0.0.0.0:3000, url: http://localhost:3000",
        )
        .unwrap();
        assert_eq!(next_legacy.port, 3000);
        assert_eq!(next_legacy.open_url(), "http://localhost:3000");

        // Next.js legacy format without url suffix
        let next_host_only =
            parse_listening_endpoint("ready - started server on 0.0.0.0:3001").unwrap();
        assert_eq!(next_host_only.port, 3001);
        assert_eq!(next_host_only.open_url(), "http://127.0.0.1:3001");

        // Create React App
        let cra = parse_listening_endpoint("  Local:            http://localhost:3000").unwrap();
        assert_eq!(cra.port, 3000);

        // Webpack Dev Server
        let webpack = parse_listening_endpoint(
            "<i> [webpack-dev-server] Project is running at http://localhost:8080/",
        )
        .unwrap();
        assert_eq!(webpack.port, 8080);
        assert_eq!(webpack.open_url(), "http://localhost:8080");

        // Parcel
        let parcel = parse_listening_endpoint("Server running at http://localhost:1234").unwrap();
        assert_eq!(parcel.port, 1234);

        // Astro
        let astro = parse_listening_endpoint("┃ Local    http://localhost:4321/").unwrap();
        assert_eq!(astro.port, 4321);
    }

    #[test]
    fn monitor_deduplicates_and_reports_exit_once() {
        let mut monitor = OutputPortMonitor::new();
        assert_eq!(
            monitor.observe_line("Listening on http://127.0.0.1:8123"),
            Some(PortProbeEvent::Listening {
                endpoint: ListeningEndpoint::http_localhost(8123),
            })
        );
        assert_eq!(
            monitor.observe_line("Listening on http://127.0.0.1:8123"),
            None
        );
        assert_eq!(
            monitor.observe_exit(Some(0)),
            Some(PortProbeEvent::Exited { exit_code: Some(0) })
        );
        assert_eq!(monitor.observe_exit(Some(0)), None);
        assert_eq!(
            monitor.observe_line("Listening on http://127.0.0.1:8124"),
            None
        );
    }

    #[tokio::test]
    async fn tcp_probe_confirms_bound_listener_and_rejects_closed_port() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let endpoint = ListeningEndpoint::new("http", "0.0.0.0", port, "");

        assert!(confirm_tcp_endpoint(&endpoint, DEFAULT_TCP_PROBE_TIMEOUT).await);

        drop(listener);
        assert!(!confirm_tcp_endpoint(&endpoint, DEFAULT_TCP_PROBE_TIMEOUT).await);
    }
}
