//! The rules for serving a bundled single-page app.
//!
//! Pure: a [`StaticSite`] maps a [`WebRequest`] to a [`WebResponse`] over a list
//! of in-memory [`Asset`]s. Nothing here touches the filesystem or a socket, so
//! each rule -- the security headers above all -- is testable with fake assets.
//!
//! # Rules
//!
//! - **Only `GET` / `HEAD`-shaped reads of known files.** The path is matched
//!   against the asset table by exact string; it is never turned into a
//!   filesystem path, so there is no traversal to get wrong. A path containing
//!   `..`, `\`, NUL, `//` or a percent-escape is refused outright rather than
//!   normalised, because a normaliser is where such bugs live.
//! - **Every response carries the same strict headers**, including a CSP that
//!   forbids inline script, remote origins and framing. The page is built to
//!   need nothing looser; a loosened CSP would be a regression, not a fix.
//! - **`index.html` is never cached; hashed assets always are**, and an `ETag`
//!   lets a client revalidate cheaply.
//! - **A path with no extension falls back to the app shell** (client-side
//!   routes); a missing *file* is a real 404, so a typo in an asset URL is not
//!   masked by an HTML page that fails to parse as script.

use drift_core::web_app::{WebApp, WebRequest, WebResponse};
use std::borrow::Cow;

/// One file of the bundle.
#[derive(Debug, Clone, Copy)]
pub struct Asset {
    /// Absolute URL path, e.g. `/assets/index-abc123.js` or `/index.html`.
    pub path: &'static str,
    /// The file as built.
    pub body: &'static [u8],
    /// The gzipped file, or empty when compression did not make it smaller.
    pub gzip: &'static [u8],
    /// Content hash, used for the `ETag`.
    pub hash: &'static str,
}

/// The CSP sent with every response.
///
/// `connect-src 'self'` covers the WebSocket to the same origin (a `ws:`/`wss:`
/// scheme is matched by `'self'` in current browsers); `style-src 'self'` and no
/// `unsafe-inline` mean the bundle must ship its CSS as a file, which it does.
/// `frame-ancestors 'none'` stops the page being embedded for clickjacking,
/// which matters most for an approval dialog.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; \
     style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; \
     base-uri 'none'; form-action 'self'; frame-ancestors 'none'; object-src 'none'";

/// Serves a fixed bundle.
#[derive(Debug, Clone)]
pub struct StaticSite {
    assets: Vec<Asset>,
}

impl StaticSite {
    pub fn new(assets: &[Asset]) -> Self {
        Self { assets: assets.to_vec() }
    }

    fn find(&self, path: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.path == path)
    }

    /// The app shell (`index.html`), if the bundle has one.
    fn shell(&self) -> Option<&Asset> {
        self.find("/index.html")
    }

    fn respond(&self, asset: &Asset, request: &WebRequest<'_>) -> WebResponse {
        let is_shell = asset.path == "/index.html";
        let etag = format!("\"{}\"", asset.hash);
        let mut headers = base_headers();
        headers.push(("ETag", etag.clone()));
        headers.push(("Vary", "Accept-Encoding".to_string()));
        headers.push((
            "Cache-Control",
            if is_shell {
                // Always revalidate the shell: it names the hashed bundles, so a
                // stale one would point at files that no longer exist.
                "no-cache".to_string()
            } else {
                "public, max-age=31536000, immutable".to_string()
            },
        ));

        if if_none_match_hits(request.if_none_match, &etag) {
            return WebResponse { status: 304, headers, body: Cow::Borrowed(&[]) };
        }

        headers.push(("Content-Type", content_type(asset.path).to_string()));
        let use_gzip = !asset.gzip.is_empty() && accepts_gzip(request.accept_encoding);
        if use_gzip {
            headers.push(("Content-Encoding", "gzip".to_string()));
        }
        WebResponse {
            status: 200,
            headers,
            body: Cow::Borrowed(if use_gzip { asset.gzip } else { asset.body }),
        }
    }
}

impl WebApp for StaticSite {
    fn serve(&self, request: &WebRequest<'_>) -> Option<WebResponse> {
        let path = request.path;
        if !is_servable_path(path) {
            return Some(plain(400, "bad request"));
        }
        // Public documents. `/` must not be the signed-in app: the OAuth
        // review fetches the home page with no session and rejects a login wall.
        if path == "/" {
            return Some(document(HOME_HTML));
        }
        if path == "/privacy" {
            return Some(document(PRIVACY_HTML));
        }
        if path == "/site.css" {
            let mut headers = base_headers();
            headers.push(("Content-Type", "text/css; charset=utf-8".to_string()));
            headers.push(("Cache-Control", "no-cache".to_string()));
            return Some(WebResponse {
                status: 200,
                headers,
                body: Cow::Borrowed(SITE_CSS.as_bytes()),
            });
        }
        if let Some(asset) = self.find(path) {
            return Some(self.respond(asset, request));
        }
        // The transport owns these; never answer them with the shell.
        if path == "/acp" || path == "/status" || path.starts_with("/auth/") {
            return None;
        }
        if has_extension(path) || path.starts_with("/assets/") {
            return Some(plain(404, "not found"));
        }
        // A client-side route: hand back the shell and let the app route.
        match self.shell() {
            Some(shell) => Some(self.respond(shell, request)),
            None => Some(plain(404, "not found")),
        }
    }
}

/// Headers every response carries, errors included.
fn base_headers() -> Vec<(&'static str, String)> {
    vec![
        ("Content-Security-Policy", CONTENT_SECURITY_POLICY.to_string()),
        ("X-Content-Type-Options", "nosniff".to_string()),
        ("Referrer-Policy", "no-referrer".to_string()),
        ("X-Frame-Options", "DENY".to_string()),
        ("Cross-Origin-Opener-Policy", "same-origin".to_string()),
        ("Cross-Origin-Resource-Policy", "same-origin".to_string()),
        ("Permissions-Policy", "camera=(), microphone=(self), geolocation=()".to_string()),
    ]
}

/// Public home and its same-origin stylesheet: no script or credential form.
const HOME_HTML: &str = include_str!("home.html");
const SITE_CSS: &str = include_str!("site.css");

/// Public sign-in privacy policy, using the same local stylesheet.
const PRIVACY_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>drift privacy policy</title>
<link rel="stylesheet" href="/site.css">
</head>
<body class="document">
<h1>drift privacy policy</h1>
<p>Application name: drift. This is the privacy policy for the drift application served at this site. It states what Google user data drift accesses, how that data is used, with whom it is shared, how it is protected, how long it is kept, and how to delete it. Reading this page does not require credentials. This page has no form.</p>
<h2>Google user data the application accesses</h2>
<p>When a person chooses Google, drift uses the OAuth authorization-code flow with PKCE. The requested scopes are exactly openid and email. drift then calls https://openidconnect.googleapis.com/v1/userinfo. The userinfo response can include sub and, because the email scope was requested, an email address. drift reads only the sub field. sub is the stable identifier of the Google user. drift does not read, log, copy, or store the email address, the account name, the locale, or the profile photo. The Google access token is held in memory only long enough to make that one userinfo request and is then discarded. drift does not keep a Google refresh token for ordinary use of this website. drift does not access Google Drive, Gmail, Calendar, Photos, or any other Google product.</p>
<h2>Data drift does not collect from Google</h2>
<ul>
<li>Email address</li>
<li>Name</li>
<li>Profile photo</li>
<li>Google access token, after the one userinfo request</li>
<li>Google refresh token, for ordinary use of this website</li>
<li>Contents of any Google product such as Drive, Gmail, Calendar, or Photos</li>
<li>Contacts, files, or messages</li>
</ul>
<h2>How Google user data is used</h2>
<p>sub is compared with an allow-list the operator configured in advance. If it matches, drift creates a local session for the local username on that list. The session is an HttpOnly cookie named drift_session. sub is not used for advertising, is not sold, is not used to train a model, and is not sent to a language model. drift does not use Google user data to generate images or any other content, and it does not use Google APIs for non-consensual intimate imagery.</p>
<p>drift's use and transfer of information received from Google APIs adheres to the <a href="https://developers.google.com/terms/api-services-user-data-policy">Google API Services User Data Policy</a>, including the Limited Use requirements.</p>
<h2>Who Google user data is shared with</h2>
<p>drift does not sell Google user data and does not transfer it to third parties, advertisers, or data brokers. The only disclosure is the sign-in request you start, which your browser sends to Google. The operator of this server can see that a local session exists for the mapped local username. The operator does not receive your email address from drift, because drift does not store it.</p>
<h2>How the data is protected</h2>
<p>The authorization code is bound to a PKCE verifier and to a short-lived state cookie. The session cookie is HttpOnly. The Google access token is not written to disk and is not placed in the session. The allow-list comparison happens on the server. Google user data is not written into the agent transcript.</p>
<h2>How long data is kept, and how to delete it</h2>
<p>The userinfo response is not stored. The local session stays in the server's memory until you sign out, until it is idle for the lifetime the operator configured, or until the server process restarts. Restarting the server drops every in-memory session. Signing out deletes the session. You can revoke drift's access from your Google Account permissions at any time. The operator can remove your sub from the allow-list, which stops later sign-ins. There is no separate copy of your Google profile to delete, because none is kept.</p>
<h2>GitHub, GitLab, and local accounts</h2>
<p>GitHub sign-in requests the read:user scope and keeps only the numeric user id. GitLab sign-in requests the read_user scope and keeps only the numeric user id. A local account stores only a username and a password hash that the operator created. The same session cookie is used. Those identifiers are not sent to a language model.</p>
<h2>Outbound connections</h2>
<p>If this drift process connects to another drift process, a refresh token for that connection may be stored in the operator's local agent-oauth.json file. That file is not sent to a language model and is not a copy of a Google profile.</p>
<h2>Contact</h2>
<p>Questions about this server, and requests to delete a session or an allow-list entry, should be directed to the server operator. For Google sign-in, use the user-support email shown on the Google consent screen.</p>
<p><a href="/">drift home page</a></p>
</body>
</html>
"#;

fn document(body: &'static str) -> WebResponse {
    let mut headers = base_headers();
    headers.push(("Content-Type", "text/html; charset=utf-8".to_string()));
    headers.push(("Cache-Control", "no-cache".to_string()));
    WebResponse { status: 200, headers, body: Cow::Borrowed(body.as_bytes()) }
}

fn plain(status: u16, body: &'static str) -> WebResponse {
    let mut headers = base_headers();
    headers.push(("Content-Type", "text/plain; charset=utf-8".to_string()));
    headers.push(("Cache-Control", "no-store".to_string()));
    WebResponse { status, headers, body: Cow::Borrowed(body.as_bytes()) }
}

/// Whether `path` is acceptable at all. Refusing rather than normalising keeps
/// every accepted path one the asset table can match literally.
fn is_servable_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 512
        && !path.contains("..")
        && !path.contains("//")
        && !path.contains('\\')
        && !path.contains('%')
        && !path.contains('\0')
        && path.bytes().all(|b| (0x21..0x7f).contains(&b))
}

fn has_extension(path: &str) -> bool {
    path.rsplit('/').next().is_some_and(|last| last.contains('.'))
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "webmanifest" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn accepts_gzip(header: Option<&str>) -> bool {
    header.is_some_and(|h| {
        h.split(',').any(|part| {
            let mut it = part.trim().split(';');
            let coding = it.next().unwrap_or("").trim();
            if !coding.eq_ignore_ascii_case("gzip") {
                return false;
            }
            // `gzip;q=0` means "not acceptable".
            it.find_map(|p| p.trim().strip_prefix("q="))
                .is_none_or(|q| q.trim().parse::<f32>().map_or(true, |q| q > 0.0))
        })
    })
}

fn if_none_match_hits(header: Option<&str>, etag: &str) -> bool {
    header.is_some_and(|h| {
        h.split(',')
            .map(str::trim)
            .any(|candidate| candidate == "*" || candidate.trim_start_matches("W/") == etag)
    })
}

#[cfg(test)]
mod tests;
