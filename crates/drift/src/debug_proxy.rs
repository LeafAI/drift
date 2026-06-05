//! Debug HTTP proxy for inspecting LLM request bodies.
//!
//! When `--trace-llm` is enabled, a local HTTP proxy intercepts requests
//! from aisdk to the LLM provider and logs the raw request body via
//! `tracing::info!` before forwarding to the upstream over TLS.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A minimal HTTP forward proxy for debugging LLM API requests.
///
/// Listens on `127.0.0.1:{random_port}`, accepts plain HTTP requests,
/// logs the request body, and forwards to the upstream provider over TLS.
pub struct DebugProxy {
    port: u16,
}

impl DebugProxy {
    /// Start a debug proxy bound to a random port on 127.0.0.1.
    ///
    /// `upstream_scheme` should be `"https"` (or `"http"` for local providers).
    /// `upstream_host` should be the LLM provider hostname (e.g. `"api.openai.com"`).
    pub async fn start(upstream_scheme: &str, upstream_host: &str) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let host = upstream_host.to_string();
        let scheme = upstream_scheme.to_string();

        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let h = host.clone();
                        let s = scheme.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, &s, &h).await;
                        });
                    }
                    Err(e) => {
                        tracing::error!("Debug proxy accept error: {}", e);
                        break;
                    }
                }
            }
        });

        Ok(Self { port })
    }

    /// The local port the proxy is listening on.
    pub fn port(&self) -> u16 {
        self.port
    }
}

/// Returns the default upstream base URL for a given provider type.
///
/// These match aisdk's built-in defaults so the proxy knows where to forward.
/// Returns `None` for providers without a known default (ollama/llama),
/// or for any type that requires an explicit `base_url` in config.
pub fn default_provider_base_url(provider_type: &str) -> Option<&'static str> {
    match provider_type.to_lowercase().as_str() {
        "openai" => Some("https://api.openai.com"),
        "anthropic" => Some("https://api.anthropic.com"),
        "deepseek" => Some("https://api.deepseek.com"),
        _ => None,
    }
}

/// Parse a base URL into `(scheme, host, path_prefix)`.
///
/// Examples:
/// - `"https://api.openai.com"` → `("https", "api.openai.com", "")`
/// - `"https://api.anthropic.com/v1/"` → `("https", "api.anthropic.com", "/v1")`
pub fn parse_upstream_url(url: &str) -> (String, String, String) {
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = url.strip_prefix("http://") {
        ("http", r)
    } else {
        // Not a valid URL — return as-is as host
        return ("https".to_string(), url.to_string(), String::new());
    };

    match rest.split_once('/') {
        Some((host, path)) if !path.is_empty() => {
            let trimmed = path.trim_end_matches('/');
            let path_prefix = if trimmed.is_empty() {
                String::new()
            } else {
                format!("/{}", trimmed)
            };
            (scheme.to_string(), host.to_string(), path_prefix)
        }
        _ => (scheme.to_string(), rest.to_string(), String::new()),
    }
}

async fn handle_connection(stream: tokio::net::TcpStream, scheme: &str, host: &str) {
    if let Err(e) = try_handle_connection(stream, scheme, host).await {
        tracing::warn!("Debug proxy request error: {}", e);
    }
}

async fn try_handle_connection(
    mut stream: tokio::net::TcpStream,
    scheme: &str,
    host: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // Read headers up to first \r\n\r\n (max 64 KB header block).
    let mut buf = vec![0u8; 65_536];
    let mut total = 0;
    loop {
        let n = stream.read(&mut buf[total..]).await?;
        if n == 0 {
            break;
        }
        total += n;
        if total >= 4 && buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if total >= buf.len() {
            return Err("headers too large".into());
        }
    }
    if total < 4 {
        return Ok(());
    }

    let request_str = std::str::from_utf8(&buf[..total])?;

    // Split headers and body at \r\n\r\n
    let (head, _initial_body) = request_str
        .split_once("\r\n\r\n")
        .ok_or("malformed HTTP request: no header/body separator")?;

    // Locate the byte offset where headers end (4 bytes for \r\n\r\n)
    let headers_end = buf[..total]
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .unwrap_or(total);

    // Parse Content-Length header
    let content_length = head
        .lines()
        .skip(1)
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);

    // Assemble the full body: anything we already read past headers + the rest
    let mut body_bytes = buf[headers_end..total].to_vec();
    if body_bytes.len() < content_length {
        body_bytes.resize(content_length, 0);
        stream
            .read_exact(&mut body_bytes[total - headers_end..])
            .await?;
    }
    body_bytes.truncate(content_length);
    let body = std::str::from_utf8(&body_bytes)?;

    // Parse request line: "POST /path HTTP/1.1"
    let request_line = head.lines().next().unwrap_or("");
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(());
    }
    let method = parts[0];
    let path = parts[1];

    // Log the raw request body
    tracing::info!(
        "\n=== LLM Request Body [{} {}] ===\n{}",
        method,
        path,
        body
    );

    // Build the upstream URL by replacing the proxy host with the real one
    let upstream_url = format!("{}://{}{}", scheme, host, path);

    // Forward the request — create a fresh client without proxy settings
    let client = reqwest::Client::builder().no_proxy().build()?;

    let mut req_builder = client
        .request(
            reqwest::Method::from_bytes(method.as_bytes())
                .unwrap_or(reqwest::Method::POST),
            &upstream_url,
        )
        .body(body.to_string());

    // Forward auth and content-type headers
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(": ") {
            let lower = k.to_lowercase();
            if matches!(
                lower.as_str(),
                "content-type" | "authorization" | "x-api-key" | "anthropic-version"
            ) {
                req_builder = req_builder.header(k, v);
            }
        }
    }

    let resp = req_builder.send().await?;

    // Build raw HTTP response
    let status = resp.status();
    let mut response = format!(
        "HTTP/1.1 {} {}\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or("")
    );

    // Forward response headers (strip transport-level ones — we recompute Content-Length)
    for (name, value) in resp.headers().iter() {
        let lower = name.as_str().to_lowercase();
        if lower != "transfer-encoding"
            && lower != "content-encoding"
            && lower != "content-length"
        {
            if let Ok(v) = value.to_str() {
                response.push_str(&format!("{}: {}\r\n", name, v));
            }
        }
    }

    let resp_body = resp.text().await?;
    response.push_str(&format!("Content-Length: {}\r\n", resp_body.len()));
    response.push_str("\r\n");
    response.push_str(&resp_body);

    stream.write_all(response.as_bytes()).await?;

    Ok(())
}
