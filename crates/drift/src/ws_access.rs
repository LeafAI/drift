//! Admission policy for the WebSocket/HTTP transport: who may connect, from
//! which origin, and whether a given listen configuration is safe to start.
//!
//! This is deliberately pure logic with no I/O, so every rule here -- each of
//! which is a security boundary once drift is reachable from the internet --
//! is unit-testable in isolation.
//!
//! Three independent concerns live here:
//! - [`TrustedProxies`]: decides whether a connection's *own* TCP peer address
//!   is a reverse proxy we trust to set `X-Forwarded-*` headers. Forwarded
//!   headers from anyone else are attacker-controlled and are ignored.
//! - [`OriginPolicy`]: browsers do not apply the same-origin policy to
//!   WebSocket handshakes, so any web page can make a visitor's browser
//!   connect to a drift server (carrying that visitor's cookies). The server
//!   must therefore check the `Origin` header itself.
//! - [`check_listen_safety`]: refuses to start in a configuration that exposes
//!   an unauthenticated or unencrypted listener beyond loopback.

use ipnet::IpNet;
use std::net::{IpAddr, SocketAddr};

/// The set of reverse-proxy source addresses whose `X-Forwarded-*` headers
/// are believed. Empty by default: with no `--trust-proxy`, every forwarded
/// header is ignored, so a client cannot spoof its own address or claim a
/// TLS-terminated connection it never made.
#[derive(Debug, Clone, Default)]
pub struct TrustedProxies {
    nets: Vec<IpNet>,
}

impl TrustedProxies {
    /// Parses a list of CIDRs or bare IPs (`10.0.0.0/8`, `192.168.1.5`,
    /// `::1`). A bare address is treated as a single-host network. Returns
    /// the offending entry on failure so the caller can name it in the error.
    pub fn parse<I, S>(entries: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut nets = Vec::new();
        for entry in entries {
            let raw = entry.as_ref().trim();
            if raw.is_empty() {
                continue;
            }
            let net = if raw.contains('/') {
                raw.parse::<IpNet>().map_err(|e| format!("invalid CIDR {raw:?}: {e}"))?
            } else {
                let ip =
                    raw.parse::<IpAddr>().map_err(|e| format!("invalid address {raw:?}: {e}"))?;
                IpNet::from(ip)
            };
            nets.push(net);
        }
        Ok(Self { nets })
    }

    /// True when no proxy is trusted at all (the default).
    pub fn is_empty(&self) -> bool {
        self.nets.is_empty()
    }

    /// True when `peer` (the TCP source address of the connection itself,
    /// never a header value) is one of the trusted proxies. IPv4-mapped IPv6
    /// peers (`::ffff:10.0.0.1`) are normalised first so a dual-stack listener
    /// does not make an IPv4 allow-list silently fail to match.
    pub fn is_trusted(&self, peer: IpAddr) -> bool {
        let peer = normalize_ip(peer);
        self.nets.iter().any(|net| net.contains(&peer))
    }
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// What the transport learned about how a client actually reached us,
/// after deciding which headers deserve belief.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveClient {
    /// The client's address: the real TCP peer, or -- only when that peer is
    /// a trusted proxy -- the left-most valid `X-Forwarded-For` entry.
    pub ip: IpAddr,
    /// True when the client's connection was TLS-protected end to end up to
    /// us or to a trusted terminating proxy. Never true merely because a
    /// header said so.
    pub secure: bool,
}

/// Resolves the effective client identity for one request.
///
/// `tls_here` is whether *this* process terminated TLS on the connection.
/// `forwarded_for` / `forwarded_proto` are the raw header values, consulted
/// only when `peer` is in `trusted`.
///
/// Forwarded-for handling: the header is a comma-separated chain where each
/// hop appends the address it saw. Only the right-most entries were added by
/// infrastructure we trust; everything to the left is client-supplied. We walk
/// from the right and take the first address that is not itself a trusted
/// proxy, which is the standard defence against `X-Forwarded-For` spoofing
/// (a client sending its own `X-Forwarded-For: 1.2.3.4` cannot change the
/// result, because our proxy appended the real address to the right of it).
pub fn resolve_client(
    peer: SocketAddr,
    tls_here: bool,
    trusted: &TrustedProxies,
    forwarded_for: Option<&str>,
    forwarded_proto: Option<&str>,
) -> EffectiveClient {
    let peer_ip = normalize_ip(peer.ip());
    if !trusted.is_trusted(peer_ip) {
        return EffectiveClient { ip: peer_ip, secure: tls_here };
    }

    let ip = forwarded_for
        .and_then(|chain| {
            chain
                .split(',')
                .rev()
                .filter_map(|hop| hop.trim().parse::<IpAddr>().ok())
                .map(normalize_ip)
                .find(|hop| !trusted.is_trusted(*hop))
        })
        .unwrap_or(peer_ip);

    let proxied_https = forwarded_proto
        .map(|p| p.split(',').next_back().unwrap_or("").trim().eq_ignore_ascii_case("https"))
        .unwrap_or(false);

    EffectiveClient { ip, secure: tls_here || proxied_https }
}

/// Allowed `Origin` values for the WebSocket handshake and state-changing
/// HTTP requests.
#[derive(Debug, Clone, Default)]
pub struct OriginPolicy {
    allowed: Vec<String>,
    /// When true, a request with *no* `Origin` header is accepted. Browsers
    /// always send `Origin` on WebSocket handshakes, so a missing header means
    /// a non-browser client (a CLI, a script, an ACP desktop client), which is
    /// not subject to cross-site attacks. Default true; the `Origin` check
    /// exists to stop *browsers* being used as a confused deputy.
    allow_missing: bool,
}

/// The outcome of checking an `Origin` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OriginDecision {
    Allowed,
    /// No `Origin` header and the policy does not accept that.
    MissingRejected,
    /// An `Origin` was present but is not on the allow-list.
    Rejected(String),
}

impl OriginPolicy {
    /// Builds a policy from an explicit allow-list (`https://drift.example.com`).
    /// Entries are normalised (trailing slash and case of scheme/host removed)
    /// so configuration typos don't turn into silent denials or, worse,
    /// partial-match allows.
    pub fn new<I, S>(allowed: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self {
            allowed: allowed
                .into_iter()
                .map(|o| normalize_origin(o.as_ref()))
                .filter(|o| !o.is_empty())
                .collect(),
            allow_missing: true,
        }
    }

    /// Sets whether a request without an `Origin` header is accepted.
    pub fn allow_missing_origin(mut self, allow: bool) -> Self {
        self.allow_missing = allow;
        self
    }

    /// True when at least one origin is configured. With an empty list the
    /// policy is "same host only" -- see [`Self::check`].
    pub fn has_allow_list(&self) -> bool {
        !self.allowed.is_empty()
    }

    /// Checks an `Origin` header value against the policy.
    ///
    /// `host` is the request's own `Host` header, used only when no explicit
    /// allow-list is configured: the origin is then accepted iff its authority
    /// equals the host the client addressed. That is the safe default for a
    /// single-host deployment (the bundled H5 page is served from the same
    /// host it connects back to), and it refuses every cross-site page.
    ///
    /// `Origin: null` (sandboxed iframes, `file://`, some redirects) is
    /// always rejected: it is not a stable identity and a malicious page can
    /// produce it deliberately.
    pub fn check(&self, origin: Option<&str>, host: Option<&str>) -> OriginDecision {
        let Some(origin) = origin.map(str::trim).filter(|o| !o.is_empty()) else {
            return if self.allow_missing {
                OriginDecision::Allowed
            } else {
                OriginDecision::MissingRejected
            };
        };
        if origin.eq_ignore_ascii_case("null") {
            return OriginDecision::Rejected(origin.to_string());
        }
        let normalized = normalize_origin(origin);

        if self.has_allow_list() {
            return if self.allowed.contains(&normalized) {
                OriginDecision::Allowed
            } else {
                OriginDecision::Rejected(origin.to_string())
            };
        }

        match (origin_authority(&normalized), host) {
            (Some(auth), Some(host)) if auth.eq_ignore_ascii_case(host.trim()) => {
                OriginDecision::Allowed
            }
            _ => OriginDecision::Rejected(origin.to_string()),
        }
    }
}

/// Lower-cases scheme and host and strips a trailing slash. The path/query of
/// an `Origin` is always empty by definition, so anything after the authority
/// is dropped rather than compared.
fn normalize_origin(origin: &str) -> String {
    let trimmed = origin.trim().trim_end_matches('/');
    match trimmed.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            format!("{}://{}", scheme.to_ascii_lowercase(), authority.to_ascii_lowercase())
        }
        None => trimmed.to_ascii_lowercase(),
    }
}

fn origin_authority(normalized: &str) -> Option<&str> {
    normalized.split_once("://").map(|(_, auth)| auth).filter(|a| !a.is_empty())
}

/// What a listen configuration looks like, for [`check_listen_safety`].
#[derive(Debug, Clone)]
pub struct ListenConfig {
    pub addr: SocketAddr,
    pub tls: bool,
    pub has_secret: bool,
    pub behind_trusted_proxy: bool,
}

/// Why a listen configuration was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ListenSafetyError {
    #[error(
        "refusing to listen on non-loopback address {0} without TLS: credentials and session \
         traffic would cross the network in clear text. Provide --tls-cert/--tls-key (or \
         --tls-self-signed), or run behind a TLS-terminating reverse proxy and declare it with \
         --trust-proxy"
    )]
    RemoteWithoutTransportSecurity(SocketAddr),
    #[error(
        "refusing to listen on non-loopback address {0} without authentication: anyone who can \
         reach this port could run commands on this machine. Set --listen-secret (or configure \
         the auth chain)"
    )]
    RemoteWithoutAuth(SocketAddr),
}

/// True for addresses that are not reachable from another machine.
pub fn is_loopback(addr: &SocketAddr) -> bool {
    normalize_ip(addr.ip()).is_loopback()
}

/// Decides whether it is safe to start listening with this configuration.
///
/// A loopback-only listener is always allowed -- it cannot be reached from
/// another host, which is the historical `--listen 127.0.0.1:...` use. Any
/// other address must be both encrypted (own TLS, or a declared trusted
/// proxy in front) and authenticated. This returns an error instead of
/// logging a warning because a warning at startup is routinely missed, and the
/// failure mode here is a remotely reachable shell.
pub fn check_listen_safety(cfg: &ListenConfig) -> Result<(), ListenSafetyError> {
    if is_loopback(&cfg.addr) {
        return Ok(());
    }
    if !cfg.tls && !cfg.behind_trusted_proxy {
        return Err(ListenSafetyError::RemoteWithoutTransportSecurity(cfg.addr));
    }
    if !cfg.has_secret {
        return Err(ListenSafetyError::RemoteWithoutAuth(cfg.addr));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }
    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    // ---- TrustedProxies -------------------------------------------------

    #[test]
    fn trusted_proxies_default_trusts_nobody() {
        let t = TrustedProxies::default();
        assert!(t.is_empty());
        assert!(!t.is_trusted(ip("127.0.0.1")));
        assert!(!t.is_trusted(ip("10.0.0.1")));
    }

    #[test]
    fn trusted_proxies_parse_accepts_cidr_and_bare_ips() {
        let t = TrustedProxies::parse(["10.0.0.0/8", "192.168.1.5", "::1"]).unwrap();
        assert!(t.is_trusted(ip("10.20.30.40")));
        assert!(t.is_trusted(ip("192.168.1.5")));
        assert!(!t.is_trusted(ip("192.168.1.6")), "a bare IP is a /32, not a /24");
        assert!(t.is_trusted(ip("::1")));
        assert!(!t.is_trusted(ip("11.0.0.1")));
    }

    #[test]
    fn trusted_proxies_parse_rejects_garbage_and_names_the_entry() {
        let err = TrustedProxies::parse(["10.0.0.0/8", "not-an-ip"]).unwrap_err();
        assert!(err.contains("not-an-ip"), "error must name the bad entry: {err}");
        assert!(TrustedProxies::parse(["10.0.0.0/99"]).is_err());
    }

    #[test]
    fn trusted_proxies_parse_skips_blank_entries() {
        let t = TrustedProxies::parse(["", "  ", "10.0.0.1"]).unwrap();
        assert!(t.is_trusted(ip("10.0.0.1")));
    }

    #[test]
    fn trusted_proxies_match_ipv4_mapped_ipv6_peers() {
        // A dual-stack listener reports an IPv4 client as ::ffff:a.b.c.d.
        let t = TrustedProxies::parse(["10.0.0.0/8"]).unwrap();
        assert!(t.is_trusted(ip("::ffff:10.1.2.3")));
        assert!(!t.is_trusted(ip("::ffff:11.1.2.3")));
    }

    // ---- resolve_client -------------------------------------------------

    #[test]
    fn untrusted_peer_cannot_spoof_address_or_tls() {
        // The core attack: any client may send these headers.
        let t = TrustedProxies::parse(["10.0.0.1"]).unwrap();
        let eff = resolve_client(sa("203.0.113.9:5555"), false, &t, Some("1.2.3.4"), Some("https"));
        assert_eq!(eff.ip, ip("203.0.113.9"), "forwarded-for from an untrusted peer is ignored");
        assert!(!eff.secure, "X-Forwarded-Proto from an untrusted peer must not grant 'secure'");
    }

    #[test]
    fn no_trusted_proxies_means_headers_never_count() {
        let eff = resolve_client(
            sa("127.0.0.1:1"),
            false,
            &TrustedProxies::default(),
            Some("8.8.8.8"),
            Some("https"),
        );
        assert_eq!(eff.ip, ip("127.0.0.1"));
        assert!(!eff.secure);
    }

    #[test]
    fn trusted_proxy_forwards_real_client_and_scheme() {
        let t = TrustedProxies::parse(["10.0.0.1"]).unwrap();
        let eff =
            resolve_client(sa("10.0.0.1:443"), false, &t, Some("198.51.100.7"), Some("https"));
        assert_eq!(eff.ip, ip("198.51.100.7"));
        assert!(eff.secure);
    }

    #[test]
    fn forwarded_for_spoofed_prefix_is_ignored_in_favour_of_proxy_appended_hop() {
        // Client sent "X-Forwarded-For: 1.2.3.4"; our proxy appended the
        // address it really saw. The right-most untrusted hop is the truth.
        let t = TrustedProxies::parse(["10.0.0.1"]).unwrap();
        let eff = resolve_client(
            sa("10.0.0.1:443"),
            false,
            &t,
            Some("1.2.3.4, 198.51.100.7"),
            Some("https"),
        );
        assert_eq!(eff.ip, ip("198.51.100.7"));
    }

    #[test]
    fn forwarded_for_skips_chained_trusted_proxies() {
        let t = TrustedProxies::parse(["10.0.0.0/8"]).unwrap();
        let eff = resolve_client(
            sa("10.0.0.1:443"),
            false,
            &t,
            Some("198.51.100.7, 10.0.0.9, 10.0.0.5"),
            None,
        );
        assert_eq!(eff.ip, ip("198.51.100.7"));
    }

    #[test]
    fn trusted_proxy_with_unparseable_forwarded_for_falls_back_to_peer() {
        let t = TrustedProxies::parse(["10.0.0.1"]).unwrap();
        let eff = resolve_client(sa("10.0.0.1:443"), false, &t, Some("garbage"), None);
        assert_eq!(eff.ip, ip("10.0.0.1"));
    }

    #[test]
    fn proxy_claiming_http_is_not_secure_and_tls_here_is_secure() {
        let t = TrustedProxies::parse(["10.0.0.1"]).unwrap();
        let http = resolve_client(sa("10.0.0.1:80"), false, &t, None, Some("http"));
        assert!(!http.secure);
        let own_tls = resolve_client(sa("203.0.113.9:1"), true, &t, None, None);
        assert!(own_tls.secure, "TLS terminated by this process is secure");
    }

    #[test]
    fn forwarded_proto_uses_the_hop_closest_to_us() {
        // "https, http": the client claimed https, but the last hop (nearest
        // our trusted proxy) says http, so the segment we actually received
        // was plaintext.
        let t = TrustedProxies::parse(["10.0.0.1"]).unwrap();
        let eff = resolve_client(sa("10.0.0.1:80"), false, &t, None, Some("https, http"));
        assert!(!eff.secure);
    }

    // ---- OriginPolicy ---------------------------------------------------

    #[test]
    fn explicit_allow_list_accepts_only_listed_origins() {
        let p = OriginPolicy::new(["https://drift.example.com"]);
        assert_eq!(
            p.check(Some("https://drift.example.com"), Some("drift.example.com")),
            OriginDecision::Allowed
        );
        assert!(matches!(
            p.check(Some("https://evil.example.org"), Some("drift.example.com")),
            OriginDecision::Rejected(_)
        ));
    }

    #[test]
    fn origin_match_is_exact_not_prefix_or_suffix() {
        let p = OriginPolicy::new(["https://drift.example.com"]);
        for evil in [
            "https://drift.example.com.evil.org",
            "https://evil-drift.example.com",
            "http://drift.example.com",
            "https://drift.example.com:8443",
        ] {
            assert!(
                matches!(p.check(Some(evil), None), OriginDecision::Rejected(_)),
                "{evil} must not match"
            );
        }
    }

    #[test]
    fn origin_normalisation_ignores_case_and_trailing_slash() {
        let p = OriginPolicy::new(["HTTPS://Drift.Example.com/"]);
        assert_eq!(p.check(Some("https://drift.example.com"), None), OriginDecision::Allowed);
        assert_eq!(p.check(Some("https://DRIFT.example.COM/"), None), OriginDecision::Allowed);
    }

    #[test]
    fn origin_null_is_always_rejected_even_when_missing_is_allowed() {
        let p = OriginPolicy::new(Vec::<String>::new());
        assert!(matches!(p.check(Some("null"), Some("localhost")), OriginDecision::Rejected(_)));
        assert!(matches!(p.check(Some("NULL"), Some("localhost")), OriginDecision::Rejected(_)));
    }

    #[test]
    fn empty_allow_list_defaults_to_same_host_only() {
        let p = OriginPolicy::new(Vec::<String>::new());
        assert_eq!(
            p.check(Some("https://drift.example.com"), Some("drift.example.com")),
            OriginDecision::Allowed
        );
        assert_eq!(
            p.check(Some("http://localhost:8700"), Some("localhost:8700")),
            OriginDecision::Allowed
        );
        assert!(matches!(
            p.check(Some("https://evil.example.org"), Some("drift.example.com")),
            OriginDecision::Rejected(_)
        ));
    }

    #[test]
    fn same_host_default_requires_a_host_header() {
        let p = OriginPolicy::new(Vec::<String>::new());
        assert!(matches!(
            p.check(Some("https://drift.example.com"), None),
            OriginDecision::Rejected(_)
        ));
    }

    #[test]
    fn missing_origin_is_allowed_by_default_for_non_browser_clients() {
        let p = OriginPolicy::new(["https://drift.example.com"]);
        assert_eq!(p.check(None, Some("drift.example.com")), OriginDecision::Allowed);
        assert_eq!(p.check(Some("   "), Some("drift.example.com")), OriginDecision::Allowed);
    }

    #[test]
    fn missing_origin_can_be_forbidden() {
        let p = OriginPolicy::new(["https://drift.example.com"]).allow_missing_origin(false);
        assert_eq!(p.check(None, None), OriginDecision::MissingRejected);
    }

    // ---- check_listen_safety --------------------------------------------

    fn listen(addr: &str, tls: bool, secret: bool, proxy: bool) -> ListenConfig {
        ListenConfig { addr: sa(addr), tls, has_secret: secret, behind_trusted_proxy: proxy }
    }

    #[test]
    fn loopback_is_always_allowed_even_bare() {
        assert!(check_listen_safety(&listen("127.0.0.1:8700", false, false, false)).is_ok());
        assert!(check_listen_safety(&listen("[::1]:8700", false, false, false)).is_ok());
    }

    #[test]
    fn remote_without_tls_or_proxy_is_refused() {
        assert_eq!(
            check_listen_safety(&listen("0.0.0.0:8700", false, true, false)),
            Err(ListenSafetyError::RemoteWithoutTransportSecurity(sa("0.0.0.0:8700")))
        );
    }

    #[test]
    fn remote_with_tls_but_no_auth_is_refused() {
        assert_eq!(
            check_listen_safety(&listen("0.0.0.0:8700", true, false, false)),
            Err(ListenSafetyError::RemoteWithoutAuth(sa("0.0.0.0:8700")))
        );
    }

    #[test]
    fn remote_with_tls_and_auth_is_allowed() {
        assert!(check_listen_safety(&listen("0.0.0.0:8700", true, true, false)).is_ok());
    }

    #[test]
    fn remote_behind_declared_proxy_with_auth_is_allowed_without_own_tls() {
        assert!(check_listen_safety(&listen("10.0.0.5:8700", false, true, true)).is_ok());
    }

    #[test]
    fn remote_behind_proxy_still_requires_auth() {
        assert_eq!(
            check_listen_safety(&listen("10.0.0.5:8700", false, false, true)),
            Err(ListenSafetyError::RemoteWithoutAuth(sa("10.0.0.5:8700")))
        );
    }

    #[test]
    fn ipv4_mapped_loopback_counts_as_loopback() {
        assert!(is_loopback(&sa("[::ffff:127.0.0.1]:1")));
        assert!(!is_loopback(&sa("[::ffff:10.0.0.1]:1")));
    }

    #[test]
    fn listen_safety_errors_tell_the_operator_how_to_fix_it() {
        let e = check_listen_safety(&listen("0.0.0.0:1", false, true, false)).unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("--tls-cert") && msg.contains("--trust-proxy"), "got: {msg}");
        let e = check_listen_safety(&listen("0.0.0.0:1", true, false, false)).unwrap_err();
        assert!(e.to_string().contains("--listen-secret"));
    }
}
