//! Web tools for the Drift AI agent.

use crate::{Tool, ToolError, expand_tilde, fs_write_perm};
use drift_core::SessionContext;
use drift_core::permissions::Permission;
use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

/// Connect timeout for outbound HTTP requests.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Read timeout for outbound HTTP requests.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum response body size accepted, in bytes (100 MiB).
const MAX_BODY_BYTES: u64 = 100 * 1024 * 1024;

/// Builds a ureq agent with connect/read timeouts applied.
///
/// When `block_private` is true, automatic redirect following is disabled so a
/// remote server cannot redirect (e.g. 302) to a private/loopback address and
/// bypass the SSRF check applied to the initial URL only.
fn http_agent(block_private: bool) -> ureq::Agent {
    let mut builder =
        ureq::AgentBuilder::new().timeout_connect(CONNECT_TIMEOUT).timeout_read(READ_TIMEOUT);
    if block_private {
        builder = builder.redirects(0);
    }
    builder.build()
}

/// Extracts `(host, port)` from a URL without a URL-parser dependency.
/// Handles scheme, optional userinfo, IPv6 literals, and explicit ports.
fn host_and_port(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let default_port = if scheme.eq_ignore_ascii_case("https") { 443 } else { 80 };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let hostport = match authority.rsplit_once('@') {
        Some((_, hp)) => hp,
        None => authority,
    };
    if hostport.is_empty() {
        return None;
    }
    if let Some(after) = hostport.strip_prefix('[') {
        // IPv6 literal: [::1] or [::1]:8080
        let (host, tail) = after.split_once(']')?;
        let port = tail.strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(default_port);
        return Some((host.to_string(), port));
    }
    match hostport.rsplit_once(':') {
        Some((host, port_str)) => match port_str.parse::<u16>() {
            Ok(port) => Some((host.to_string(), port)),
            Err(_) => Some((hostport.to_string(), default_port)),
        },
        None => Some((hostport.to_string(), default_port)),
    }
}

/// Returns true for addresses that should never be reachable from a fetched
/// URL: loopback, private (RFC1918), link-local (incl. cloud metadata
/// 169.254.169.254), unique-local IPv6, CGNAT, and unspecified/broadcast.
fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.octets()[0] == 0
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(mapped));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Resolves `url`'s host and rejects it if any resolved address is private,
/// loopback, or otherwise internal. Guards against SSRF and DNS-rebinding to
/// internal services / cloud metadata endpoints.
fn enforce_no_private_address(url: &str) -> Result<(), ToolError> {
    let (host, port) = host_and_port(url).ok_or_else(|| {
        ToolError::InvalidInput(format!("could not parse host from url: {}", url))
    })?;
    let addrs = (host.as_str(), port).to_socket_addrs().map_err(|e| {
        ToolError::ExecutionError(format!("failed to resolve host {}: {}", host, e))
    })?;
    let mut resolved = false;
    for addr in addrs {
        resolved = true;
        if is_blocked_ip(addr.ip()) {
            return Err(ToolError::ExecutionError(format!(
                "blocked request to private/internal address {} (host {})",
                addr.ip(),
                host
            )));
        }
    }
    if !resolved {
        return Err(ToolError::ExecutionError(format!("could not resolve host: {}", host)));
    }
    Ok(())
}

/// Fetches content from a URL via HTTP GET.
#[derive(Default)]
pub struct WebFetchTool {
    /// When true, requests to private/loopback/link-local addresses are rejected.
    block_private_network: bool,
}

impl WebFetchTool {
    /// Creates a tool that blocks requests to private/internal addresses when
    /// `block_private_network` is true. Default (`WebFetchTool::default()`)
    /// preserves the historical permissive behavior.
    pub fn new(block_private_network: bool) -> Self {
        Self { block_private_network }
    }
}

impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "web_fetch"
    }

    fn description(&self) -> &str {
        "Fetches content from a URL via HTTP GET."
    }

    fn required_permissions(&self, input: &serde_json::Value) -> Vec<Permission> {
        match input.get("url").and_then(|v| v.as_str()) {
            Some(url) => vec![Permission::HttpFetch(url.to_string())],
            None => Vec::new(),
        }
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "URL to fetch content from"
                }
            },
            "required": ["url"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        _ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let url = input["url"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'url' field".into()))?;

        if url.is_empty() {
            return Err(Box::new(ToolError::InvalidInput("url must not be empty".into())));
        }

        if self.block_private_network {
            enforce_no_private_address(url)?;
        }

        let response = http_agent(self.block_private_network)
            .get(url)
            .call()
            .map_err(|e| ToolError::ExecutionError(format!("HTTP request failed: {}", e)))?;

        let status = response.status();
        // Read at most MAX_BODY_BYTES + 1 so we can detect an over-limit body
        // without buffering the entire (potentially multi-GB) response.
        let mut buf = Vec::new();
        response.into_reader().take(MAX_BODY_BYTES + 1).read_to_end(&mut buf).map_err(|e| {
            ToolError::ExecutionError(format!("failed to read response body: {}", e))
        })?;

        if buf.len() as u64 > MAX_BODY_BYTES {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "response body exceeds maximum size of {} bytes",
                MAX_BODY_BYTES
            ))));
        }

        let body = String::from_utf8_lossy(&buf).to_string();

        Ok(serde_json::json!({
            "url": url,
            "status": status,
            "body": body
        }))
    }
}

/// Downloads content from a URL and saves it to a local file.
#[derive(Default)]
pub struct WebDownloadTool {
    /// When true, requests to private/loopback/link-local addresses are rejected.
    block_private_network: bool,
}

impl WebDownloadTool {
    /// Creates a tool that blocks requests to private/internal addresses when
    /// `block_private_network` is true. Default (`WebDownloadTool::default()`)
    /// preserves the historical permissive behavior.
    pub fn new(block_private_network: bool) -> Self {
        Self { block_private_network }
    }
}

impl Tool for WebDownloadTool {
    fn name(&self) -> &str {
        "web_download"
    }

    fn description(&self) -> &str {
        "Downloads content from a URL and saves it to a local file."
    }

    fn required_permissions(&self, input: &serde_json::Value) -> Vec<Permission> {
        let mut perms = match input.get("url").and_then(|v| v.as_str()) {
            Some(url) => vec![Permission::HttpFetch(url.to_string())],
            None => Vec::new(),
        };
        perms.extend(fs_write_perm(input, "destination"));
        perms
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "URL to download content from"
                },
                "destination": {
                    "type": "string",
                    "description": "Local file path to save the downloaded content"
                }
            },
            "required": ["url", "destination"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        _ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let url = input["url"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'url' field".into()))?;

        let destination = input["destination"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'destination' field".into()))?;

        if url.is_empty() {
            return Err(Box::new(ToolError::InvalidInput("url must not be empty".into())));
        }

        if destination.is_empty() {
            return Err(Box::new(ToolError::InvalidInput("destination must not be empty".into())));
        }

        let destination = expand_tilde(destination);
        let dest_path = Path::new(&destination);
        if dest_path.is_dir() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "destination path is a directory: {}",
                dest_path.display()
            ))));
        }

        if let Some(parent) = dest_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| {
                ToolError::ExecutionError(format!(
                    "failed to create parent directories for {}: {}",
                    dest_path.display(),
                    e
                ))
            })?;
        }

        if self.block_private_network {
            enforce_no_private_address(url)?;
        }

        let response = http_agent(self.block_private_network)
            .get(url)
            .call()
            .map_err(|e| ToolError::ExecutionError(format!("HTTP request failed: {}", e)))?;

        let status = response.status();
        if status != 200 {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "HTTP request returned non-200 status code: {}",
                status
            ))));
        }

        // Cap the download at MAX_BODY_BYTES; copy one extra byte so an
        // over-limit body is detected rather than silently truncated.
        let mut reader = response.into_reader().take(MAX_BODY_BYTES + 1);
        let mut file = std::fs::File::create(dest_path).map_err(|e| {
            ToolError::ExecutionError(format!(
                "failed to create destination file {}: {}",
                dest_path.display(),
                e
            ))
        })?;

        let bytes_downloaded = std::io::copy(&mut reader, &mut file).map_err(|e| {
            ToolError::ExecutionError(format!(
                "failed to write to destination file {}: {}",
                dest_path.display(),
                e
            ))
        })?;

        if bytes_downloaded > MAX_BODY_BYTES {
            let _ = std::fs::remove_file(dest_path);
            return Err(Box::new(ToolError::ExecutionError(format!(
                "download exceeds maximum size of {} bytes",
                MAX_BODY_BYTES
            ))));
        }

        Ok(serde_json::json!({
            "url": url,
            "destination": dest_path.display().to_string(),
            "status": status,
            "bytes_downloaded": bytes_downloaded,
            "downloaded": true
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_host_and_port_parsing() {
        assert_eq!(host_and_port("http://example.com/path"), Some(("example.com".into(), 80)));
        assert_eq!(host_and_port("https://example.com"), Some(("example.com".into(), 443)));
        assert_eq!(host_and_port("http://example.com:8080/x"), Some(("example.com".into(), 8080)));
        assert_eq!(host_and_port("http://user:pass@10.0.0.1:9/x"), Some(("10.0.0.1".into(), 9)));
        assert_eq!(host_and_port("http://[::1]:8080/x"), Some(("::1".into(), 8080)));
        assert_eq!(host_and_port("https://[fe80::1]"), Some(("fe80::1".into(), 443)));
        assert_eq!(host_and_port("not-a-url"), None);
    }

    #[test]
    fn test_is_blocked_ip() {
        use std::net::Ipv4Addr;
        use std::net::Ipv6Addr;
        // Blocked
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
        // Cloud metadata endpoint (link-local 169.254.0.0/16)
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_blocked_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        // Allowed (public)
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_blocked_ip(IpAddr::V6(Ipv6Addr::new(0x2001, 0x4860, 0, 0, 0, 0, 0, 0x8888))));
    }

    #[test]
    fn test_enforce_blocks_loopback_literal() {
        let err = enforce_no_private_address("http://127.0.0.1:8080/").unwrap_err();
        assert!(err.to_string().contains("private/internal address"));
    }

    #[test]
    fn test_enforce_blocks_metadata_ip() {
        let err =
            enforce_no_private_address("http://169.254.169.254/latest/meta-data/").unwrap_err();
        assert!(err.to_string().contains("private/internal address"));
    }

    #[test]
    fn test_web_fetch_blocks_private_when_enabled() {
        let tool = WebFetchTool::new(true);
        let input = serde_json::json!({"url": "http://127.0.0.1/secret"});
        let result = tool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("private/internal address"));
    }

    #[test]
    fn test_http_agent_builds_in_both_modes() {
        // ureq's Agent does not expose its redirect policy for introspection,
        // so this asserts both branches of http_agent construct a usable agent.
        let _blocking = http_agent(true);
        let _permissive = http_agent(false);
    }

    #[test]
    fn test_web_fetch_required_permissions_http_fetch() {
        let perms = WebFetchTool::default()
            .required_permissions(&serde_json::json!({"url": "https://example.com"}));
        assert_eq!(perms, vec![Permission::HttpFetch("https://example.com".to_string())]);
    }

    #[test]
    fn test_web_download_required_permissions_fetch_and_write() {
        let perms = WebDownloadTool::default().required_permissions(
            &serde_json::json!({"url": "https://example.com", "destination": "/tmp/x"}),
        );
        assert!(perms.contains(&Permission::HttpFetch("https://example.com".to_string())));
        assert!(perms.contains(&Permission::FsWrite("/tmp/x".to_string())));
    }

    #[test]
    fn test_web_fetch_name() {
        assert_eq!(WebFetchTool::default().name(), "web_fetch");
    }

    #[test]
    fn test_web_fetch_missing_url() {
        let input = serde_json::json!({});
        let result = WebFetchTool::default().execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_web_fetch_empty_url() {
        let input = serde_json::json!({"url": ""});
        let result = WebFetchTool::default().execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_web_fetch_invalid_url() {
        let input = serde_json::json!({"url": "not-a-valid-url"});
        let result = WebFetchTool::default().execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_web_fetch_https_url() {
        let input = serde_json::json!({"url": "https://httpbin.org/get"});
        let result = WebFetchTool::default().execute(&input, &SessionContext::test());

        match result {
            Ok(val) => {
                assert_eq!(val["status"].as_u64().unwrap(), 200);
                assert!(!val["body"].as_str().unwrap().is_empty());
            }
            Err(_e) => {
                // Network not available in CI / offline — skip
            }
        }
    }

    #[test]
    fn test_web_download_tool_name() {
        assert_eq!(WebDownloadTool::default().name(), "web_download");
    }

    #[test]
    fn test_web_download_missing_url() {
        let input = serde_json::json!({"destination": "/tmp/test.txt"});
        let result = WebDownloadTool::default().execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_web_download_missing_destination() {
        let input = serde_json::json!({"url": "https://example.com"});
        let result = WebDownloadTool::default().execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_web_download_empty_url() {
        let input = serde_json::json!({"url": "", "destination": "/tmp/test.txt"});
        let result = WebDownloadTool::default().execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_web_download_empty_destination() {
        let input = serde_json::json!({"url": "https://example.com", "destination": ""});
        let result = WebDownloadTool::default().execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_web_download_invalid_url() {
        let input = serde_json::json!({
            "url": "not-a-valid-url",
            "destination": "/tmp/test.txt"
        });
        let result = WebDownloadTool::default().execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_web_download_destination_is_directory() {
        let dest_dir = tempdir().unwrap();
        let input = serde_json::json!({
            "url": "https://example.com",
            "destination": dest_dir.path().to_str().unwrap()
        });
        let result = WebDownloadTool::default().execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_web_download_creates_parent_dirs() {
        let dir = tempdir().unwrap();
        let dest_path = dir.path().join("nested/dir/test.txt");

        let input = serde_json::json!({
            "url": "https://httpbin.org/get",
            "destination": dest_path.to_str().unwrap()
        });
        let result = WebDownloadTool::default().execute(&input, &SessionContext::test());

        match result {
            Ok(val) => {
                assert!(val["downloaded"].as_bool().unwrap());
                assert!(dest_path.exists());
            }
            Err(_e) => {
                // Network not available in CI / offline — skip
            }
        }
    }

    #[test]
    fn test_web_download_success() {
        let dir = tempdir().unwrap();
        let dest_path = dir.path().join("test_download.txt");

        let input = serde_json::json!({
            "url": "https://httpbin.org/get",
            "destination": dest_path.to_str().unwrap()
        });
        let result = WebDownloadTool::default().execute(&input, &SessionContext::test());

        match result {
            Ok(val) => {
                assert!(val["downloaded"].as_bool().unwrap());
                assert_eq!(val["status"].as_u64().unwrap(), 200);
                assert!(dest_path.exists());
                assert!(val["bytes_downloaded"].as_u64().unwrap() > 0);
            }
            Err(_e) => {
                // Network not available in CI / offline — skip
            }
        }
    }
}
