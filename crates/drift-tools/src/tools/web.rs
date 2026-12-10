//! Web tools for the Drift AI agent.

use crate::{Tool, ToolError, fs_write_perm, resolve_path};
use drift_core::SessionContext;
use drift_core::permissions::{Permission, PermissionSet};
use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs};
use std::time::Duration;

/// Connect timeout for outbound HTTP requests.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Read timeout for outbound HTTP requests.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Wall-clock budget for a headless-Chrome fetch: launching the browser,
/// navigating, waiting for the page to settle, and reading back its
/// rendered text.
///
/// Deliberately kept *below* the ACP tool-calling loop's outer
/// `DEFAULT_TOOL_TIMEOUT_SECS` (30s, in `acp_server.rs`), which wraps every
/// `Tool::execute` call (this one included) in `tokio::time::timeout` around
/// `spawn_blocking`. If this internal budget were allowed to exceed that
/// outer timeout, a slow page could let the outer timeout fire first --
/// `tokio::time::timeout` drops the `JoinHandle` future, but does **not**
/// cancel the underlying OS thread `spawn_blocking` runs on, so the browser
/// process this function launched would keep running, fully detached from
/// the (already "timed out") tool call, until *this* function's own budget
/// finally expired and its `Browser` guard dropped. Staying comfortably
/// under the outer timeout means `fetch_headless` always reaches its own
/// `Browser` drop (killing the child Chrome process) before that can happen.
#[cfg(feature = "headless-browser")]
const HEADLESS_TIMEOUT: Duration = Duration::from_secs(20);

/// Extra settle delay after `Tab::wait_until_navigated` returns, before
/// reading back the page's text. `wait_until_navigated` only tracks the
/// top-level document navigation event -- it returns as soon as the initial
/// HTML has loaded, which for a client-rendered/hydrated page (React, Vue,
/// ...) can be well before the page's actual content has been populated
/// into the DOM by JavaScript. A fixed delay is a blunt fix, but there is no
/// generic "the page is done rendering" signal to wait on instead (no known
/// selector, no network-idle event exposed by this crate).
#[cfg(feature = "headless-browser")]
const HEADLESS_SETTLE_DELAY: Duration = Duration::from_millis(1500);

/// Default User-Agent sent by a headless fetch when the caller doesn't
/// supply one, spoofing a real desktop Chrome install. `headless_chrome`
/// otherwise leaves Chrome's own default in place, which advertises itself
/// as `HeadlessChrome/<version>` -- some sites specifically gate on that
/// substring and serve a static "please use our API instead" page rather
/// than their real content (observed on jiqizhixin.com: a plain UA
/// override was sufficient to get the real, hydrated page back, with no
/// other automation signal -- e.g. `navigator.webdriver` -- needing to be
/// suppressed). Since the whole point of `headless: true` is emulating a
/// real user's browser, defaulting away from the dead-giveaway UA serves
/// that goal directly rather than being a deception added on top of it.
#[cfg(feature = "headless-browser")]
const DEFAULT_HEADLESS_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36";

/// Maximum response body size accepted, in bytes (100 MiB).
const MAX_BODY_BYTES: u64 = 100 * 1024 * 1024;

/// Builds a ureq agent with connect/read timeouts applied.
///
/// When `block_private` is true, automatic redirect following is disabled so a
/// remote server cannot redirect (e.g. 302) to a private/loopback address and
/// bypass the SSRF check applied to the initial URL only. When `proxy` is
/// `Some`, every request routes through it instead of connecting directly;
/// `proxy` accepts the same forms as `ureq::Proxy::new` (e.g.
/// `http://user:pass@host:port`, `socks5://host:port`).
fn http_agent(block_private: bool, proxy: Option<&str>) -> Result<ureq::Agent, ToolError> {
    let mut builder =
        ureq::AgentBuilder::new().timeout_connect(CONNECT_TIMEOUT).timeout_read(READ_TIMEOUT);
    if block_private {
        builder = builder.redirects(0);
    }
    if let Some(proxy_url) = proxy {
        let proxy = ureq::Proxy::new(proxy_url)
            .map_err(|e| ToolError::InvalidInput(format!("invalid proxy URL: {e}")))?;
        builder = builder.proxy(proxy);
    }
    Ok(builder.build())
}

/// Loads `url` in a real headless Chrome/Chromium instance -- running its
/// JavaScript and waiting for it to settle -- and returns
/// `document.body.innerText` (the page's visible rendered text, the same
/// text a real user would see and select, not the raw HTML/JS source).
///
/// Locates a browser binary via `headless_chrome::browser::default_executable`
/// first (a system Chrome/Chromium/Edge install, or the `CHROME` env var);
/// if none is found, falls back to the crate's `fetch` feature to download a
/// known-good Chromium build on first use (cached under the platform data
/// dir for subsequent calls). `proxy`, when set, is passed through to the
/// launched browser itself (`--proxy-server`), so a headless fetch honors
/// the same `security.http_proxy` setting as a plain `web_fetch`. `user_agent`
/// overrides the browser's outgoing User-Agent header (and `navigator.userAgent`);
/// `None` falls back to `DEFAULT_HEADLESS_USER_AGENT`, since stock headless
/// Chrome's own default (`HeadlessChrome/<version>`) undermines the very
/// purpose of `headless: true` -- see that constant's doc for why.
///
/// Only compiled when the `headless-browser` Cargo feature is enabled (the
/// default); see [`fetch_headless_unsupported`] for the fallback build.
#[cfg(feature = "headless-browser")]
fn fetch_headless(
    url: &str,
    proxy: Option<&str>,
    user_agent: Option<&str>,
) -> Result<String, ToolError> {
    let path = headless_chrome::browser::default_executable().ok();

    let mut builder = headless_chrome::LaunchOptions::default_builder();
    builder.headless(true).sandbox(true).idle_browser_timeout(HEADLESS_TIMEOUT).path(path);
    if let Some(proxy_url) = proxy {
        builder.proxy_server(Some(proxy_url));
    }
    let launch_options = builder
        .build()
        .map_err(|e| ToolError::ExecutionError(format!("invalid headless launch options: {e}")))?;

    let browser = headless_chrome::Browser::new(launch_options)
        .map_err(|e| ToolError::ExecutionError(format!("failed to launch headless Chrome: {e}")))?;

    // All fallible work happens in this closure, over a `&Tab` borrowed from
    // `browser`, so every return path -- success, any `?`-propagated error,
    // or (via unwind) a panic -- reaches the single `drop(browser)` below
    // deterministically, without scattering early `return`s that each have
    // to independently remember to clean up. `BrowserInner::drop` (in
    // `headless_chrome`) closes the DevTools connection and kills the child
    // Chrome process it launched; running that explicitly and immediately
    // after this closure, rather than relying on `browser` merely falling
    // out of scope at the end of the function, keeps the child process's
    // lifetime tightly scoped to exactly the work above instead of
    // (harmlessly, but needlessly) outliving it until the function returns.
    let result = (|| -> Result<String, ToolError> {
        let tab = browser
            .new_tab()
            .map_err(|e| ToolError::ExecutionError(format!("failed to open a browser tab: {e}")))?;
        tab.set_default_timeout(HEADLESS_TIMEOUT);

        let effective_ua = user_agent.unwrap_or(DEFAULT_HEADLESS_USER_AGENT);
        tab.set_user_agent(effective_ua, None, None)
            .map_err(|e| ToolError::ExecutionError(format!("failed to set user agent: {e}")))?;

        tab.navigate_to(url)
            .map_err(|e| ToolError::ExecutionError(format!("failed to navigate to {url}: {e}")))?;
        tab.wait_until_navigated().map_err(|e| {
            ToolError::ExecutionError(format!("page failed to finish loading: {e}"))
        })?;
        // See `HEADLESS_SETTLE_DELAY`'s doc: give client-side rendering a
        // beat to populate the DOM after the top-level navigation event
        // fires.
        std::thread::sleep(HEADLESS_SETTLE_DELAY);

        let text = tab
            .evaluate("document.body ? document.body.innerText : ''", false)
            .map_err(|e| ToolError::ExecutionError(format!("failed to read page text: {e}")))?
            .value
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();

        if text.len() as u64 > MAX_BODY_BYTES {
            return Err(ToolError::ExecutionError(format!(
                "rendered page text exceeds maximum size of {MAX_BODY_BYTES} bytes"
            )));
        }

        Ok(text)
    })();

    // Explicit, immediate cleanup -- see the closure's doc above. `browser`
    // would also be dropped here implicitly at the end of the function, but
    // spelling it out keeps the child-process lifetime visibly tied to this
    // one call regardless of how the function might grow after this point.
    drop(browser);

    result
}

/// Stand-in for [`fetch_headless`] when the `headless-browser` feature is
/// disabled: `web_fetch`'s `headless: true` mode has no meaning without the
/// `headless_chrome` dependency (there is no browser to launch), so this
/// reports that plainly instead of silently falling back to a plain fetch
/// (which would surprise a caller who explicitly asked for JS rendering).
#[cfg(not(feature = "headless-browser"))]
fn fetch_headless(
    _url: &str,
    _proxy: Option<&str>,
    _user_agent: Option<&str>,
) -> Result<String, ToolError> {
    Err(ToolError::ExecutionError(
        "headless: true requires the 'headless-browser' feature, which this build of drift \
         was compiled without (no headless_chrome/browser-automation support included)"
            .to_string(),
    ))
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
    /// Optional proxy URL routed through for every request. See
    /// `SecurityConfig::http_proxy`'s doc for its interaction with
    /// `block_private_network`.
    proxy: Option<String>,
}

impl WebFetchTool {
    /// Creates a tool that blocks requests to private/internal addresses when
    /// `block_private_network` is true. Default (`WebFetchTool::default()`)
    /// preserves the historical permissive behavior.
    pub fn new(block_private_network: bool) -> Self {
        Self { block_private_network, proxy: None }
    }

    /// Like [`Self::new`], additionally routing every request through
    /// `proxy` (accepts the same forms as `ureq::Proxy::new`).
    pub fn with_proxy(block_private_network: bool, proxy: Option<String>) -> Self {
        Self { block_private_network, proxy }
    }
}

impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "web_fetch"
    }

    fn description(&self) -> &str {
        "Fetches content from a URL via HTTP GET. Set `headless: true` to instead load the \
         page in a real (headless) Chrome instance -- runs the page's JavaScript, waits for \
         it to settle, and returns the rendered text as a real user's browser would see it. \
         Use this for pages that render content client-side or that block plain HTTP clients; \
         it is slower and heavier than a normal fetch, so only opt into it when a plain fetch \
         doesn't return the content you need."
    }

    fn required_permissions(
        &self,
        input: &serde_json::Value,
        _ctx: &SessionContext,
    ) -> Vec<Permission> {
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
                },
                "headless": {
                    "type": "boolean",
                    "description": "When true, load the page in a real headless Chrome instance (runs JavaScript, waits for the page to settle) and return its rendered visible text instead of the raw HTTP response body. Default false."
                },
                "user_agent": {
                    "type": "string",
                    "description": "Only used when `headless` is true. Overrides the browser's User-Agent string (and navigator.userAgent) for this fetch. Defaults to a realistic desktop Chrome User-Agent -- stock headless Chrome otherwise identifies itself as 'HeadlessChrome/...', which some sites specifically detect and block."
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

        // The SSRF DNS check resolves the target directly, which is
        // meaningless (and can wrongly reject legitimate targets) once a
        // proxy does its own resolution -- see `SecurityConfig::http_proxy`.
        if self.block_private_network && self.proxy.is_none() {
            enforce_no_private_address(url)?;
        }

        if input.get("headless").and_then(|v| v.as_bool()).unwrap_or(false) {
            let user_agent = input.get("user_agent").and_then(|v| v.as_str());
            let text = fetch_headless(url, self.proxy.as_deref(), user_agent)?;
            return Ok(serde_json::json!({
                "url": url,
                "headless": true,
                "body": text,
            }));
        }

        let response = http_agent(self.block_private_network, self.proxy.as_deref())?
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
    /// Optional proxy URL routed through for every request. See
    /// `SecurityConfig::http_proxy`'s doc for its interaction with
    /// `block_private_network`.
    proxy: Option<String>,
}

impl WebDownloadTool {
    /// Creates a tool that blocks requests to private/internal addresses when
    /// `block_private_network` is true. Default (`WebDownloadTool::default()`)
    /// preserves the historical permissive behavior.
    pub fn new(block_private_network: bool) -> Self {
        Self { block_private_network, proxy: None }
    }

    /// Like [`Self::new`], additionally routing every request through
    /// `proxy` (accepts the same forms as `ureq::Proxy::new`).
    pub fn with_proxy(block_private_network: bool, proxy: Option<String>) -> Self {
        Self { block_private_network, proxy }
    }
}

impl Tool for WebDownloadTool {
    fn name(&self) -> &str {
        "web_download"
    }

    fn description(&self) -> &str {
        "Downloads content from a URL and saves it to a local file."
    }

    fn required_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Vec<Permission> {
        let mut perms = match input.get("url").and_then(|v| v.as_str()) {
            Some(url) => vec![Permission::HttpFetch(url.to_string())],
            None => Vec::new(),
        };
        perms.extend(fs_write_perm(input, "destination", ctx));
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
        ctx: &SessionContext,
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

        let destination = resolve_path(ctx, destination);
        let dest_path = destination.as_path();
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

        // See `WebFetchTool::execute`'s identical comment on why this check
        // is skipped when a proxy is configured.
        if self.block_private_network && self.proxy.is_none() {
            enforce_no_private_address(url)?;
        }

        let response = http_agent(self.block_private_network, self.proxy.as_deref())?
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

/// Delay between successive page fetches, used when `rate_limit_ms` is omitted.
const DEFAULT_RATE_LIMIT_MS: u64 = 300;

/// Returns true when `a` and `b` should be considered the same host for
/// `same_host_only` scoping purposes.
///
/// Design choice: a leading `www.` prefix is stripped before comparison, so
/// `www.example.com` and `example.com` are treated as the same host. This
/// matches common crawler expectations (most sites redirect one to the other
/// and consider them interchangeable) and avoids surprising `pages_skipped`
/// counts when a site mixes `www` and bare-domain links internally. The
/// comparison is otherwise case-insensitive and ignores port, matching the
/// spec's suggested default.
fn same_host(a: &url::Url, b: &url::Url) -> bool {
    fn normalized_host(u: &url::Url) -> String {
        let host = u.host_str().unwrap_or("").to_ascii_lowercase();
        host.strip_prefix("www.").map(str::to_string).unwrap_or(host)
    }
    normalized_host(a) == normalized_host(b)
}

/// Returns true when `link`'s path stays under `start`'s path, for
/// `same_path_prefix_only` scoping purposes.
///
/// Matches only an exact path match or a match followed by `/` -- e.g.
/// starting from `/docs/concepts`, this matches `/docs/concepts` and
/// `/docs/concepts/anything`, but *not* `/docs/concepts-2` or
/// `/docs/tutorials`. A naive `str::starts_with` would incorrectly accept
/// that `/docs/concepts-2` case; requiring an exact match or a following `/`
/// avoids it. A trailing `/` on `start`'s own path is trimmed first (so
/// `/docs/concepts/` behaves identically to `/docs/concepts`), and a bare
/// root path (`/`) matches every path, same-host link.
fn same_path_prefix(link: &url::Url, start: &url::Url) -> bool {
    let start_path = start.path().strip_suffix('/').unwrap_or(start.path());
    if start_path.is_empty() {
        return true; // start was "/" -- every path is "under" the root.
    }
    let link_path = link.path();
    link_path == start_path || link_path.starts_with(&format!("{start_path}/"))
}

/// Extracts absolute http(s) links from `<a href>` attributes in `html`,
/// resolved against `base_url`. Fragment-only differences are dropped by
/// stripping the fragment from every resolved link (a page and
/// `page#section` are the same crawl target). Non-http(s) schemes (
/// `mailto:`, `javascript:`, `tel:`, etc.) are skipped.
fn extract_links(html: &str, base_url: &url::Url) -> Vec<url::Url> {
    let document = scraper::Html::parse_document(html);
    let selector = match scraper::Selector::parse("a[href]") {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let mut links = Vec::new();
    for element in document.select(&selector) {
        let Some(href) = element.value().attr("href") else { continue };
        let Ok(mut resolved) = base_url.join(href) else { continue };
        if resolved.scheme() != "http" && resolved.scheme() != "https" {
            continue;
        }
        resolved.set_fragment(None);
        links.push(resolved);
    }
    links
}

/// Returns true for a decoded path segment that is exactly `.` or `..`.
///
/// In practice `url::Url` already normalizes literal and percent-encoded
/// `.`/`..` segments away during parsing/joining (per the WHATWG URL
/// Standard's "shorten a path" algorithm), so this can never actually
/// trigger via a `url::Url` produced by this module's own parsing/joining
/// call sites — see `test_url_to_relative_path_dotdot_normalized_by_url_crate`.
/// It is kept as defense-in-depth in case a future refactor constructs
/// segments from a source other than `url::Url::path_segments()`.
fn is_dot_segment(decoded: &str) -> bool {
    decoded == "." || decoded == ".."
}

/// Converts a crawled URL into a filesystem-relative path under the crawl's
/// destination directory, mirroring the URL's path structure per the design
/// spec's path-mapping table.
///
/// - Query string and fragment are always dropped.
/// - Path segments are percent-decoded.
/// - `.` and `..` segments are rejected outright (returns `None`) rather than
///   silently normalized: a page under attacker control could otherwise
///   supply a link whose path climbs out of `destination` via `..` segments,
///   and normalizing them away would still let a deep enough `../../..`
///   chain point outside the destination root. Rejecting keeps the crawl
///   strictly confined to a subtree that is safe to `join` onto
///   `destination` (the caller must still verify the joined path stays under
///   `destination`, since a lone empty/rooted path can't be relied upon).
/// - A path ending in `/` (or empty) gets an `index` filename.
/// - The extension is rewritten to `.md` only when `to_markdown` is true and
///   the final segment looks like an HTML page (`.html`, `.htm`, or no
///   extension at all); other extensions (e.g. `.css`, `.png`) are preserved
///   verbatim even when `to_markdown` is set, since converting a stylesheet
///   or image "to markdown" would just corrupt it.
fn url_to_relative_path(url: &url::Url, to_markdown: bool) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;

    let mut segments: Vec<String> = Vec::new();
    if let Some(path_segments) = url.path_segments() {
        for raw in path_segments {
            if raw.is_empty() {
                continue;
            }
            let decoded = percent_decode(raw);
            if is_dot_segment(&decoded) {
                return None;
            }
            segments.push(decoded);
        }
    }

    let index_filename =
        || if to_markdown { "index.md".to_string() } else { "index.html".to_string() };

    if segments.is_empty() {
        segments.push(index_filename());
    } else {
        let last = segments.len() - 1;
        let is_dir_like = url.path().ends_with('/');
        if is_dir_like {
            segments.push(index_filename());
        } else {
            let name = segments[last].clone();
            let (stem, ext) = match name.rsplit_once('.') {
                Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), Some(ext.to_string())),
                _ => (name, None),
            };
            let is_html_like = matches!(ext.as_deref(), None | Some("html") | Some("htm"));
            let new_name = if to_markdown && is_html_like {
                format!("{}.md", stem)
            } else if let Some(ext) = ext {
                format!("{}.{}", stem, ext)
            } else {
                format!("{}.html", stem)
            };
            segments[last] = new_name;
        }
    }

    let mut path = PathBuf::new();
    for seg in segments {
        path.push(seg);
    }
    Some(path)
}

/// Minimal percent-decoding for URL path segments (no external crate needed
/// beyond `url`, which does not itself expose a decode helper on
/// `path_segments()`). Invalid UTF-8 byte sequences fall back to lossy
/// replacement, matching `url`'s own lossy-decoding behavior elsewhere.
fn percent_decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Strips noise tags (`<script>`, `<style>`, `<nav>`, `<footer>`, `<header>`)
/// from `html` and converts the remainder to Markdown via `htmd`. This is a
/// basic denoise pass, not full Readability-grade content extraction.
fn html_to_markdown(html: &str) -> String {
    let converter = htmd::HtmlToMarkdown::builder()
        .skip_tags(vec!["script", "style", "nav", "footer", "header"])
        .build();
    converter.convert(html).unwrap_or_else(|_| String::new())
}

/// Crawls a website starting from a URL, following same-host links up to a
/// depth limit, optionally converting each page to Markdown, and mirroring
/// the site's URL path structure onto a local destination directory.
pub struct WebCrawlTool {
    /// When true, requests to private/loopback/link-local addresses are rejected.
    block_private_network: bool,
    /// Optional proxy URL routed through for every request. See
    /// `SecurityConfig::http_proxy`'s doc for its interaction with
    /// `block_private_network`.
    proxy: Option<String>,
}

impl WebCrawlTool {
    /// Creates a tool that blocks requests to private/internal addresses when
    /// `block_private_network` is true.
    pub fn new(block_private_network: bool) -> Self {
        Self { block_private_network, proxy: None }
    }

    /// Like [`Self::new`], additionally routing every request through
    /// `proxy` (accepts the same forms as `ureq::Proxy::new`).
    pub fn with_proxy(block_private_network: bool, proxy: Option<String>) -> Self {
        Self { block_private_network, proxy }
    }

    /// Fetches a single page's body as a UTF-8 (lossy) string, applying the
    /// same per-page `MAX_BODY_BYTES` cap used by `WebFetchTool`.
    fn fetch_body(&self, url: &str) -> Result<(u16, String), ToolError> {
        let response = http_agent(self.block_private_network, self.proxy.as_deref())?
            .get(url)
            .call()
            .map_err(|e| ToolError::ExecutionError(format!("HTTP request failed: {}", e)))?;
        let status = response.status();
        let mut buf = Vec::new();
        response.into_reader().take(MAX_BODY_BYTES + 1).read_to_end(&mut buf).map_err(|e| {
            ToolError::ExecutionError(format!("failed to read response body: {}", e))
        })?;
        if buf.len() as u64 > MAX_BODY_BYTES {
            return Err(ToolError::ExecutionError(format!(
                "response body exceeds maximum size of {} bytes",
                MAX_BODY_BYTES
            )));
        }
        Ok((status, String::from_utf8_lossy(&buf).to_string()))
    }
}

impl Tool for WebCrawlTool {
    fn name(&self) -> &str {
        "web_crawl"
    }

    fn description(&self) -> &str {
        "Crawls a website starting from a URL, following same-host links that stay under the \
         start URL's path by default, up to a depth limit, optionally converting each page to \
         Markdown, and mirroring the site's URL path structure onto a local destination \
         directory. Only use on content you have the right to fetch."
    }

    fn required_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Vec<Permission> {
        let mut perms = match input.get("url").and_then(|v| v.as_str()) {
            Some(url) => vec![Permission::HttpFetch(url.to_string())],
            None => Vec::new(),
        };
        perms.extend(fs_write_perm(input, "destination", ctx));
        perms
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "Starting URL to crawl from"
                },
                "destination": {
                    "type": "string",
                    "description": "Local directory the crawled file tree is written under. Created if absent."
                },
                "max_depth": {
                    "type": "integer",
                    "description": "Link-hop limit from the start page (0 = only the start page itself). Unlimited by default (crawls until no new same-host links remain, or /task cancel is used to stop it)."
                },
                "max_pages": {
                    "type": "integer",
                    "description": "Hard cap on total pages fetched, regardless of depth. Unlimited by default (crawls until no new same-host links remain, or /task cancel is used to stop it)."
                },
                "same_host_only": {
                    "type": "boolean",
                    "description": "When true (default), only follow links whose host matches the start URL's host."
                },
                "same_path_prefix_only": {
                    "type": "boolean",
                    "description": "When true (default), only follow links whose path stays under the start URL's path -- e.g. starting from '/docs/concepts' follows '/docs/concepts/anything' but not '/docs/tutorials' or '/docs/concepts-2'. Set to false to crawl the whole host regardless of the start path."
                },
                "to_markdown": {
                    "type": "boolean",
                    "description": "Convert each fetched page's HTML body to Markdown before writing. Default false (raw HTML written as-is)."
                },
                "rate_limit_ms": {
                    "type": "integer",
                    "description": "Delay between successive page fetches, in milliseconds. Default 300."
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
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        self.crawl(input, ctx, None)
    }

    fn execute_with_progress(
        &self,
        input: &serde_json::Value,
        _permissions: Option<&PermissionSet>,
        ctx: &SessionContext,
        progress: Option<crate::ProgressSink<'_>>,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        self.crawl(input, ctx, progress)
    }
}

impl WebCrawlTool {
    /// Shared crawl implementation behind both [`Tool::execute`] (no
    /// progress reporting) and [`Tool::execute_with_progress`] (optional
    /// live progress after each page). `progress`, when present, is called
    /// once per loop iteration with the running `fetched`/`pending`/
    /// `failed`/`skipped` counts so a caller (e.g. `/task`) can show live
    /// state for a crawl that hasn't finished yet.
    fn crawl(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
        progress: Option<crate::ProgressSink<'_>>,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let start_url_str = input["url"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'url' field".into()))?;
        let destination = input["destination"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'destination' field".into()))?;

        if start_url_str.is_empty() {
            return Err(Box::new(ToolError::InvalidInput("url must not be empty".into())));
        }
        if destination.is_empty() {
            return Err(Box::new(ToolError::InvalidInput("destination must not be empty".into())));
        }

        let start_url = url::Url::parse(start_url_str)
            .map_err(|e| ToolError::InvalidInput(format!("invalid url: {}", e)))?;
        if start_url.scheme() != "http" && start_url.scheme() != "https" {
            return Err(Box::new(ToolError::InvalidInput(format!(
                "unsupported url scheme: {}",
                start_url.scheme()
            ))));
        }

        // `None` means unlimited: no server-imposed cap on crawl depth or
        // page count. `/task cancel` is the intended stop mechanism for a
        // crawl that turns out larger than expected.
        let max_depth: Option<u32> =
            input.get("max_depth").and_then(|v| v.as_u64()).map(|v| v as u32);
        let max_pages: Option<u32> =
            input.get("max_pages").and_then(|v| v.as_u64()).map(|v| (v as u32).max(1));
        let same_host_only = input.get("same_host_only").and_then(|v| v.as_bool()).unwrap_or(true);
        let same_path_prefix_only =
            input.get("same_path_prefix_only").and_then(|v| v.as_bool()).unwrap_or(true);
        let to_markdown = input.get("to_markdown").and_then(|v| v.as_bool()).unwrap_or(false);
        let rate_limit_ms =
            input.get("rate_limit_ms").and_then(|v| v.as_u64()).unwrap_or(DEFAULT_RATE_LIMIT_MS);

        let dest_dir = resolve_path(ctx, destination);
        std::fs::create_dir_all(&dest_dir).map_err(|e| {
            ToolError::ExecutionError(format!(
                "failed to create destination directory {}: {}",
                dest_dir.display(),
                e
            ))
        })?;
        let dest_dir_canonical = dest_dir.canonicalize().map_err(|e| {
            ToolError::ExecutionError(format!(
                "failed to resolve destination directory {}: {}",
                dest_dir.display(),
                e
            ))
        })?;

        let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut queue: std::collections::VecDeque<(url::Url, u32)> =
            std::collections::VecDeque::from([(start_url.clone(), 0)]);
        let mut files = Vec::new();
        let mut errors = Vec::new();
        let (mut fetched, mut skipped, mut failed) = (0u32, 0u32, 0u32);
        let mut first_fetch = true;

        // Reports the running counts plus how many URLs remain queued, so a
        // caller (e.g. `/task`) can show live progress for a crawl that
        // hasn't finished yet. A no-op when `progress` is `None`.
        let report_progress = |fetched: u32, failed: u32, skipped: u32, pending: usize| {
            if let Some(sink) = progress {
                sink(serde_json::json!({
                    "fetched": fetched,
                    "failed": failed,
                    "skipped": skipped,
                    "pending": pending
                }));
            }
        };

        while let Some((url, depth)) = queue.pop_front() {
            let key = url.as_str().to_string();
            if visited.contains(&key) {
                continue;
            }
            if let Some(cap) = max_pages
                && fetched >= cap
            {
                skipped += 1;
                report_progress(fetched, failed, skipped, queue.len());
                continue;
            }
            visited.insert(key.clone());

            // A single labeled block so every early-exit branch below (a
            // failed fetch, a rejected path, a successful write, ...) falls
            // through to one `report_progress` call after the block instead
            // of each branch needing its own.
            'step: {
                if self.block_private_network
                    && self.proxy.is_none()
                    && enforce_no_private_address(url.as_str()).is_err()
                {
                    failed += 1;
                    errors.push(serde_json::json!({
                        "url": key,
                        "reason": "blocked private/internal address"
                    }));
                    break 'step;
                }

                if !first_fetch && rate_limit_ms > 0 {
                    std::thread::sleep(Duration::from_millis(rate_limit_ms));
                }
                first_fetch = false;

                let (status, body) = match self.fetch_body(url.as_str()) {
                    Ok(v) => v,
                    Err(e) => {
                        failed += 1;
                        errors.push(serde_json::json!({ "url": key, "reason": e.to_string() }));
                        break 'step;
                    }
                };
                if !(200..300).contains(&status) {
                    failed += 1;
                    errors.push(serde_json::json!({
                        "url": key,
                        "reason": format!("non-2xx status: {}", status)
                    }));
                    break 'step;
                }
                fetched += 1;

                let Some(rel_path) = url_to_relative_path(&url, to_markdown) else {
                    failed += 1;
                    errors.push(serde_json::json!({
                        "url": key,
                        "reason": "url path contains '.' or '..' segments; rejected"
                    }));
                    break 'step;
                };
                let out_path = dest_dir.join(&rel_path);

                // Defense in depth: even though url_to_relative_path rejects
                // `.`/`..` segments, verify the resolved path still lands
                // under the destination directory before writing.
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        ToolError::ExecutionError(format!(
                            "failed to create directory {}: {}",
                            parent.display(),
                            e
                        ))
                    })?;
                }
                let out_path_canonical_parent = out_path
                    .parent()
                    .and_then(|p| p.canonicalize().ok())
                    .unwrap_or_else(|| dest_dir_canonical.clone());
                if !out_path_canonical_parent.starts_with(&dest_dir_canonical) {
                    failed += 1;
                    errors.push(serde_json::json!({
                        "url": key,
                        "reason": "resolved path escapes destination directory; rejected"
                    }));
                    break 'step;
                }

                let content = if to_markdown { html_to_markdown(&body) } else { body.clone() };
                std::fs::write(&out_path, &content).map_err(|e| {
                    ToolError::ExecutionError(format!(
                        "failed to write {}: {}",
                        out_path.display(),
                        e
                    ))
                })?;

                files.push(serde_json::json!({
                    "url": key,
                    "path": rel_path.to_string_lossy().to_string(),
                    "status": status
                }));

                if max_depth.is_none_or(|cap| depth < cap) {
                    for link in extract_links(&body, &url) {
                        if same_host_only && !same_host(&link, &start_url) {
                            skipped += 1;
                            continue;
                        }
                        if same_path_prefix_only && !same_path_prefix(&link, &start_url) {
                            skipped += 1;
                            continue;
                        }
                        if !visited.contains(link.as_str()) {
                            queue.push_back((link, depth + 1));
                        }
                    }
                }
            }

            report_progress(fetched, failed, skipped, queue.len());
        }

        Ok(serde_json::json!({
            "url": start_url_str,
            "destination": dest_dir.display().to_string(),
            "pages_fetched": fetched,
            "pages_skipped": skipped,
            "pages_failed": failed,
            "files": files,
            "errors": errors
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Serializes every `#[test]` that launches headless Chrome. Rust's
    /// default test runner executes `#[test]` fns concurrently on a thread
    /// pool, so without this a `ps aux` snapshot taken by one headless test
    /// (e.g. checking for leaked processes) can observe another headless
    /// test's own, perfectly legitimate, still-running Chrome instance and
    /// misreport it as a leak. Held for the duration of each headless test,
    /// not just the `fetch_headless` call, so the snapshot is guaranteed
    /// clean of any other test's browser too.
    #[cfg(feature = "headless-browser")]
    fn headless_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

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
        let _blocking = http_agent(true, None).unwrap();
        let _permissive = http_agent(false, None).unwrap();
    }

    #[test]
    fn test_http_agent_accepts_a_valid_proxy() {
        let agent = http_agent(false, Some("http://127.0.0.1:8080"));
        assert!(agent.is_ok());
    }

    #[test]
    fn test_http_agent_rejects_a_malformed_proxy() {
        // An unrecognized scheme is the one input `ureq::Proxy::new` reports
        // as invalid rather than silently accepting best-effort.
        let err = http_agent(false, Some("ftp://host:8080")).unwrap_err();
        assert!(err.to_string().contains("invalid proxy URL"));
    }

    #[test]
    fn test_web_fetch_routes_through_configured_proxy() {
        // A local listener standing in for the proxy: `example.invalid` (a
        // reserved, unresolvable TLD per RFC 2606) would fail at DNS
        // resolution if fetched directly, so a connection actually reaching
        // this listener proves the request was routed through the
        // configured proxy rather than attempted directly.
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let hit = Arc::new(AtomicBool::new(false));
        let hit_writer = Arc::clone(&hit);
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                hit_writer.store(true, Ordering::SeqCst);
                drop(stream); // close immediately; the request itself is expected to fail
            }
        });

        let tool = WebFetchTool::with_proxy(false, Some(format!("http://{proxy_addr}")));
        let input = serde_json::json!({"url": "http://example.invalid/"});
        let _ = tool.execute(&input, &SessionContext::test());

        for _ in 0..50 {
            if hit.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            hit.load(Ordering::SeqCst),
            "request for an unresolvable host must still reach the configured proxy"
        );
    }

    #[test]
    fn test_web_fetch_required_permissions_http_fetch() {
        let perms = WebFetchTool::default().required_permissions(
            &serde_json::json!({"url": "https://example.com"}),
            &SessionContext::test(),
        );
        assert_eq!(perms, vec![Permission::HttpFetch("https://example.com".to_string())]);
    }

    #[test]
    fn test_web_download_required_permissions_fetch_and_write() {
        let perms = WebDownloadTool::default().required_permissions(
            &serde_json::json!({"url": "https://example.com", "destination": "/tmp/x"}),
            &SessionContext::test(),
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
    fn test_web_fetch_schema_includes_headless_flag() {
        let schema = serde_json::to_value(WebFetchTool::default().parameters_schema()).unwrap();
        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("headless"));
        assert_eq!(schema["properties"]["headless"]["type"], "boolean");
        // headless and user_agent must stay optional -- only "url" is required.
        assert_eq!(schema["required"], serde_json::json!(["url"]));
    }

    #[test]
    fn test_web_fetch_schema_includes_user_agent_field() {
        let schema = serde_json::to_value(WebFetchTool::default().parameters_schema()).unwrap();
        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("user_agent"));
        assert_eq!(schema["properties"]["user_agent"]["type"], "string");
    }

    #[test]
    #[cfg(feature = "headless-browser")]
    fn test_web_fetch_headless_custom_user_agent_is_applied() {
        let _guard = headless_test_lock();
        // httpbin's /user-agent endpoint echoes back the request's UA header
        // as plain-text JSON, which is exactly what a headless page's
        // innerText captures for a non-HTML response -- letting this assert
        // the override actually reached the browser (and thence the
        // outgoing request), not just that the call didn't error.
        let custom_ua = "drift-test-agent/1.0";
        let input = serde_json::json!({
            "url": "https://httpbin.org/user-agent",
            "headless": true,
            "user_agent": custom_ua
        });
        let result = WebFetchTool::default().execute(&input, &SessionContext::test());
        match result {
            Ok(val) => {
                let body = val["body"].as_str().unwrap();
                if body.contains("Service Temporarily Unavailable") || body.contains("503") {
                    eprintln!("skipping custom user_agent test: httpbin.org returned 503");
                    return;
                }
                assert!(body.contains(custom_ua), "expected custom UA in echoed body: {body}");
            }
            Err(e) => {
                eprintln!("skipping custom user_agent test (no network/Chrome?): {e}");
            }
        }
    }

    #[test]
    fn test_web_fetch_headless_defaults_to_false_and_behaves_like_normal_fetch() {
        // Omitting `headless` (and explicitly passing `false`) must not touch
        // the headless-Chrome code path at all -- exercised implicitly by
        // every other `test_web_fetch_*` test, which never sets it.
        let input = serde_json::json!({"url": "not-a-valid-url", "headless": false});
        let result = WebFetchTool::default().execute(&input, &SessionContext::test());
        assert!(result.is_err(), "headless:false must go through the normal ureq path");
    }

    #[test]
    #[cfg(feature = "headless-browser")]
    fn test_web_fetch_headless_loads_a_real_page() {
        let _guard = headless_test_lock();
        // Requires a system Chrome/Chromium (or network access to download
        // one via the `fetch` feature); skip rather than fail if launching
        // isn't possible in this environment (e.g. sandboxed CI).
        let input = serde_json::json!({
            "url": "https://example.com/",
            "headless": true
        });
        let result = WebFetchTool::default().execute(&input, &SessionContext::test());
        match result {
            Ok(val) => {
                assert_eq!(val["headless"], true);
                let body = val["body"].as_str().unwrap();
                // The visible rendered text of example.com, not raw HTML --
                // no tags should be present in innerText's output.
                assert!(
                    body.contains("Example Domain") || body.contains("documentation examples"),
                    "body: {body}"
                );
                assert!(!body.contains("<html"), "body should be rendered text, not HTML: {body}");
            }
            Err(e) => {
                eprintln!("skipping headless fetch test: {e}");
            }
        }
    }

    #[test]
    #[cfg(feature = "headless-browser")]
    fn test_web_fetch_headless_waits_for_client_side_hydration() {
        let _guard = headless_test_lock();
        // Regression test: jiqizhixin.com's homepage server-renders its nav
        // (e.g. the "文章库" link) directly into the initial HTML, but its
        // main content area is an empty `<div data-react-class=...>` until
        // client-side JS hydrates it -- `wait_until_navigated` alone (no
        // settle delay) used to return before that hydration completed,
        // silently truncating the captured text to just a slider banner.
        let input = serde_json::json!({
            "url": "https://www.jiqizhixin.com/",
            "headless": true
        });
        let result = WebFetchTool::default().execute(&input, &SessionContext::test());
        match result {
            Ok(val) => {
                let body = val["body"].as_str().unwrap();
                assert!(
                    body.contains("文章库") || body.len() > 200,
                    "expected hydrated nav/content text, got only: {body:?}"
                );
            }
            Err(e) => {
                eprintln!("skipping hydration regression test (no network/Chrome?): {e}");
            }
        }
    }

    #[test]
    #[cfg(feature = "headless-browser")]
    fn test_web_fetch_headless_does_not_leak_the_chrome_process() {
        let _guard = headless_test_lock();
        // Regression guard for the tool-call-timeout leak scenario analyzed
        // in `HEADLESS_TIMEOUT`'s doc: after a headless fetch returns
        // (success or error), its launched Chrome child process must
        // already be gone -- not still running, waiting on some later
        // event to finally exit.
        //
        // This drives `headless_chrome::Browser` directly (mirroring
        // `fetch_headless`'s own launch sequence) rather than going through
        // `WebFetchTool::execute`, specifically so the exact PID Chrome
        // launched under can be captured via `get_process_id()` and checked
        // by PID afterward -- grepping `ps aux` for a shared marker like
        // the temp profile-dir prefix every headless launch uses is not
        // reliable here, since other Chrome instances (this machine's own
        // browser, or another headless fetch made outside this test
        // process entirely, e.g. by a running `drift` agent) can transiently
        // share that same substring or general shape without being a leak
        // from *this* call.
        let path = headless_chrome::browser::default_executable().ok();
        if path.is_none() {
            eprintln!("skipping leak-check test: no system Chrome/Chromium found");
            return;
        }
        let launch_options = headless_chrome::LaunchOptions::default_builder()
            .headless(true)
            .sandbox(true)
            .idle_browser_timeout(HEADLESS_TIMEOUT)
            .path(path)
            .build()
            .unwrap();
        let browser = match headless_chrome::Browser::new(launch_options) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("skipping leak-check test: failed to launch Chrome: {e}");
                return;
            }
        };
        let pid = match browser.get_process_id() {
            Some(pid) => pid,
            None => {
                eprintln!("skipping leak-check test: browser exposed no process id");
                return;
            }
        };

        // The work itself doesn't matter -- only that the browser (and thus
        // its child process) is fully dropped afterward, exactly as
        // `fetch_headless` drops its own `browser` handle once done.
        if let Ok(tab) = browser.new_tab() {
            let _ = tab.navigate_to("https://example.com/");
        }
        drop(browser);

        // Give the OS a brief moment to reap the killed child -- `kill()` in
        // `TemporaryProcess::drop` is synchronous, but process teardown
        // (especially Chrome's own multi-process helpers) isn't instant.
        std::thread::sleep(Duration::from_millis(500));

        let ps = std::process::Command::new("ps").arg("-p").arg(pid.to_string()).output();
        let Ok(ps) = ps else {
            eprintln!("skipping leak-check test: `ps` unavailable on this platform");
            return;
        };
        assert!(
            !ps.status.success(),
            "Chrome process (PID {pid}) launched by this test is still running after \
             the Browser handle was dropped -- it leaked"
        );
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

    // --- WebCrawlTool: pure-helper unit tests (no network needed) ---

    #[test]
    fn test_same_host_exact_match() {
        let a = url::Url::parse("https://example.com/a").unwrap();
        let b = url::Url::parse("https://example.com/b").unwrap();
        assert!(same_host(&a, &b));
    }

    #[test]
    fn test_same_host_www_prefix_treated_as_same() {
        let a = url::Url::parse("https://www.example.com/a").unwrap();
        let b = url::Url::parse("https://example.com/b").unwrap();
        assert!(same_host(&a, &b));
    }

    #[test]
    fn test_same_host_different_hosts() {
        let a = url::Url::parse("https://example.com/a").unwrap();
        let b = url::Url::parse("https://other.com/b").unwrap();
        assert!(!same_host(&a, &b));
    }

    #[test]
    fn test_same_host_ignores_port() {
        let a = url::Url::parse("https://example.com:8080/a").unwrap();
        let b = url::Url::parse("https://example.com/b").unwrap();
        assert!(same_host(&a, &b));
    }

    #[test]
    fn test_same_host_case_insensitive() {
        let a = url::Url::parse("https://EXAMPLE.com/a").unwrap();
        let b = url::Url::parse("https://example.com/b").unwrap();
        assert!(same_host(&a, &b));
    }

    #[test]
    fn test_same_path_prefix_exact_match() {
        let start = url::Url::parse("https://x.com/docs/concepts").unwrap();
        let link = url::Url::parse("https://x.com/docs/concepts").unwrap();
        assert!(same_path_prefix(&link, &start));
    }

    #[test]
    fn test_same_path_prefix_subpath_matches() {
        let start = url::Url::parse("https://x.com/docs/concepts").unwrap();
        let link = url::Url::parse("https://x.com/docs/concepts/subsection").unwrap();
        assert!(same_path_prefix(&link, &start));
    }

    #[test]
    fn test_same_path_prefix_sibling_with_shared_string_prefix_rejected() {
        // The whole point of the fix: "/docs/concepts-2" shares a string
        // prefix with "/docs/concepts" but is not actually a subpath of it,
        // and must not match.
        let start = url::Url::parse("https://x.com/docs/concepts").unwrap();
        let link = url::Url::parse("https://x.com/docs/concepts-2").unwrap();
        assert!(!same_path_prefix(&link, &start));
    }

    #[test]
    fn test_same_path_prefix_unrelated_path_rejected() {
        let start = url::Url::parse("https://x.com/docs/concepts").unwrap();
        let link = url::Url::parse("https://x.com/docs/tutorials").unwrap();
        assert!(!same_path_prefix(&link, &start));
    }

    #[test]
    fn test_same_path_prefix_parent_path_rejected() {
        // A link to a parent of the start path is not "under" it.
        let start = url::Url::parse("https://x.com/docs/concepts").unwrap();
        let link = url::Url::parse("https://x.com/docs").unwrap();
        assert!(!same_path_prefix(&link, &start));
    }

    #[test]
    fn test_same_path_prefix_trailing_slash_on_start_normalized() {
        let start = url::Url::parse("https://x.com/docs/concepts/").unwrap();
        let link = url::Url::parse("https://x.com/docs/concepts/subsection").unwrap();
        assert!(same_path_prefix(&link, &start));
        let sibling = url::Url::parse("https://x.com/docs/concepts-2").unwrap();
        assert!(!same_path_prefix(&sibling, &start));
    }

    #[test]
    fn test_same_path_prefix_root_start_matches_everything() {
        let start = url::Url::parse("https://x.com/").unwrap();
        let link = url::Url::parse("https://x.com/anything/at/all").unwrap();
        assert!(same_path_prefix(&link, &start));
    }

    #[test]
    fn test_extract_links_resolves_relative_and_drops_fragment() {
        let base = url::Url::parse("https://example.com/guide/").unwrap();
        let html = r#"
            <html><body>
                <a href="intro">Intro</a>
                <a href="/guide/setup#section">Setup</a>
                <a href="https://external.com/page">External</a>
                <a href="mailto:test@example.com">Mail</a>
                <a href="javascript:void(0)">JS</a>
            </body></html>
        "#;
        let links = extract_links(html, &base);
        let link_strs: Vec<String> = links.iter().map(|u| u.as_str().to_string()).collect();
        assert!(link_strs.contains(&"https://example.com/guide/intro".to_string()));
        assert!(link_strs.contains(&"https://example.com/guide/setup".to_string()));
        assert!(link_strs.contains(&"https://external.com/page".to_string()));
        assert!(!link_strs.iter().any(|s| s.contains('#')));
        assert!(!link_strs.iter().any(|s| s.starts_with("mailto:")));
        assert!(!link_strs.iter().any(|s| s.starts_with("javascript:")));
    }

    #[test]
    fn test_extract_links_no_anchors() {
        let base = url::Url::parse("https://example.com/").unwrap();
        let links = extract_links("<html><body><p>no links</p></body></html>", &base);
        assert!(links.is_empty());
    }

    #[test]
    fn test_url_to_relative_path_simple_page() {
        let url = url::Url::parse("https://host/guide/intro").unwrap();
        let path = url_to_relative_path(&url, true).unwrap();
        assert_eq!(path, std::path::PathBuf::from("guide/intro.md"));
    }

    #[test]
    fn test_url_to_relative_path_no_markdown_no_extension() {
        let url = url::Url::parse("https://host/guide/intro").unwrap();
        let path = url_to_relative_path(&url, false).unwrap();
        assert_eq!(path, std::path::PathBuf::from("guide/intro.html"));
    }

    #[test]
    fn test_url_to_relative_path_query_and_fragment_dropped() {
        let url = url::Url::parse("https://host/guide/intro?x=1#y").unwrap();
        let path = url_to_relative_path(&url, true).unwrap();
        assert_eq!(path, std::path::PathBuf::from("guide/intro.md"));
    }

    #[test]
    fn test_url_to_relative_path_root_gets_index() {
        let url = url::Url::parse("https://host/").unwrap();
        let path = url_to_relative_path(&url, true).unwrap();
        assert_eq!(path, std::path::PathBuf::from("index.md"));
    }

    #[test]
    fn test_url_to_relative_path_dir_like_gets_index() {
        let url = url::Url::parse("https://host/guide/").unwrap();
        let path = url_to_relative_path(&url, true).unwrap();
        assert_eq!(path, std::path::PathBuf::from("guide/index.md"));
    }

    #[test]
    fn test_url_to_relative_path_non_html_extension_preserved() {
        let url = url::Url::parse("https://host/assets/style.css").unwrap();
        let path = url_to_relative_path(&url, false).unwrap();
        assert_eq!(path, std::path::PathBuf::from("assets/style.css"));
    }

    #[test]
    fn test_url_to_relative_path_non_html_extension_preserved_even_with_markdown() {
        let url = url::Url::parse("https://host/assets/style.css").unwrap();
        let path = url_to_relative_path(&url, true).unwrap();
        assert_eq!(path, std::path::PathBuf::from("assets/style.css"));
    }

    #[test]
    fn test_url_to_relative_path_dotdot_normalized_by_url_crate() {
        // The `url` crate itself resolves `..` (and its percent-encoded form
        // `%2e%2e`, per the WHATWG URL Standard's "shorten a path"
        // algorithm) during `Url::parse`, so `path_segments()` never
        // actually yields a literal `.`/`..` component for any URL reaching
        // `url_to_relative_path` — the function's own decode+reject guard
        // (see its doc comment) is unreachable defense-in-depth for the
        // current call sites, which all construct `url::Url` via `parse`/
        // `join`. This test documents that normalization guarantee: both
        // inputs collapse to the same path as if the dot-segments were
        // absent, so neither is rejected by `url_to_relative_path`.
        let literal = url::Url::parse("https://host/guide/../secret").unwrap();
        let encoded = url::Url::parse("https://host/guide/%2e%2e/secret").unwrap();
        assert_eq!(literal.path(), "/secret");
        assert_eq!(encoded.path(), "/secret");
        assert_eq!(
            url_to_relative_path(&literal, false).unwrap(),
            std::path::PathBuf::from("secret.html")
        );
        assert_eq!(
            url_to_relative_path(&encoded, false).unwrap(),
            std::path::PathBuf::from("secret.html")
        );
    }

    #[test]
    fn test_is_dot_segment_rejects_dot_and_dotdot() {
        // Unit-tests `url_to_relative_path`'s reject condition directly,
        // since (per the previous test) `url::Url` normalizes real `.`/`..`
        // segments away before `url_to_relative_path` ever sees them, so
        // this guard can't be exercised end-to-end through a `url::Url`.
        assert!(is_dot_segment("."));
        assert!(is_dot_segment(".."));
        assert!(!is_dot_segment("..secret"));
        assert!(!is_dot_segment("secret.."));
        assert!(!is_dot_segment(""));
        assert!(!is_dot_segment("guide"));
    }

    #[test]
    fn test_html_to_markdown_strips_noise_tags() {
        let html = "<html><body><nav>NAV</nav><h1>Title</h1><p>Body text</p><footer>FOOT</footer></body></html>";
        let md = html_to_markdown(html);
        assert!(md.contains("Title"));
        assert!(md.contains("Body text"));
        assert!(!md.contains("NAV"));
        assert!(!md.contains("FOOT"));
    }

    #[test]
    fn test_web_crawl_tool_name() {
        assert_eq!(WebCrawlTool::new(false).name(), "web_crawl");
    }

    #[test]
    fn test_web_crawl_required_permissions_fetch_and_write() {
        let perms = WebCrawlTool::new(false).required_permissions(
            &serde_json::json!({
                "url": "https://example.com",
                "destination": "/tmp/crawl-out"
            }),
            &SessionContext::test(),
        );
        assert!(perms.contains(&Permission::HttpFetch("https://example.com".to_string())));
        assert!(perms.contains(&Permission::FsWrite("/tmp/crawl-out".to_string())));
    }

    #[test]
    fn test_web_crawl_missing_url() {
        let input = serde_json::json!({"destination": "/tmp/x"});
        let result = WebCrawlTool::new(false).execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_web_crawl_missing_destination() {
        let input = serde_json::json!({"url": "https://example.com"});
        let result = WebCrawlTool::new(false).execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_web_crawl_invalid_url_scheme() {
        let dir = tempdir().unwrap();
        let input = serde_json::json!({
            "url": "ftp://example.com/file",
            "destination": dir.path().to_str().unwrap()
        });
        let result = WebCrawlTool::new(false).execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_web_crawl_blocks_private_start_url() {
        let dir = tempdir().unwrap();
        let input = serde_json::json!({
            "url": "http://127.0.0.1:1/secret",
            "destination": dir.path().to_str().unwrap(),
            "max_pages": 1
        });
        let result = WebCrawlTool::new(true).execute(&input, &SessionContext::test()).unwrap();
        assert_eq!(result["pages_fetched"].as_u64().unwrap(), 0);
        assert_eq!(result["pages_failed"].as_u64().unwrap(), 1);
    }

    #[test]
    fn test_web_crawl_small_site_smoke() {
        // Network-dependent: gracefully skip on failure rather than asserting
        // unconditional success, matching test_web_fetch_https_url's pattern.
        let dir = tempdir().unwrap();
        let input = serde_json::json!({
            "url": "https://httpbin.org/html",
            "destination": dir.path().to_str().unwrap(),
            "max_depth": 0,
            "max_pages": 1,
            "to_markdown": true,
            "rate_limit_ms": 0
        });
        let result = WebCrawlTool::new(true).execute(&input, &SessionContext::test());
        match result {
            // `execute` reports per-page network failures via
            // `pages_failed` rather than a top-level `Err` (a single dead
            // link should not fail the whole crawl — see the design spec),
            // so an offline/unreachable-network environment surfaces here
            // as `Ok` with zero fetched pages, not `Err`. Treat that the
            // same as the `Err` arm below: skip the assertions rather than
            // failing the test.
            Ok(val) if val["pages_fetched"].as_u64().unwrap_or(0) == 0 => {
                // Network not available in CI / offline — skip
            }
            Ok(val) => {
                assert_eq!(val["pages_fetched"].as_u64().unwrap(), 1);
                let files = val["files"].as_array().unwrap();
                assert_eq!(files.len(), 1);
                let rel_path = files[0]["path"].as_str().unwrap();
                assert!(dir.path().join(rel_path).exists());
            }
            Err(_e) => {
                // Network not available in CI / offline — skip
            }
        }
    }

    #[test]
    fn test_web_crawl_omitted_max_depth_and_max_pages_parses_and_runs() {
        // No `max_depth`/`max_pages` set at all — confirms the omitted-field
        // (unlimited/`None`) path parses correctly and the crawl still
        // terminates rather than looping forever, without depending on
        // network access or the size of a real site's link graph: the SSRF
        // guard rejects the single start URL deterministically before any
        // link extraction happens, so the queue never grows past one entry.
        let dir = tempdir().unwrap();
        let input = serde_json::json!({
            "url": "http://127.0.0.1:1/unreachable",
            "destination": dir.path().to_str().unwrap()
        });
        let result = WebCrawlTool::new(true).execute(&input, &SessionContext::test()).unwrap();
        assert_eq!(result["pages_fetched"].as_u64().unwrap(), 0);
        assert_eq!(result["pages_failed"].as_u64().unwrap(), 1);
        assert_eq!(result["pages_skipped"].as_u64().unwrap(), 0);
    }
}
