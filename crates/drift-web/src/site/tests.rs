use super::*;
use drift_core::web_app::{WebApp, WebRequest, WebResponse};

const INDEX: &[u8] = b"<!doctype html><script type=\"module\" src=\"/assets/app-1.js\"></script>";
const JS: &[u8] = b"console.log('app');";
const JS_GZ: &[u8] = b"GZIPPED-JS";
const CSS: &[u8] = b"body{margin:0}";

fn site() -> StaticSite {
    StaticSite::new(&[
        Asset { path: "/index.html", body: INDEX, gzip: b"GZIPPED-HTML", hash: "h-index" },
        Asset { path: "/assets/app-1.js", body: JS, gzip: JS_GZ, hash: "h-js" },
        Asset { path: "/assets/app-1.css", body: CSS, gzip: b"", hash: "h-css" },
    ])
}

fn get(path: &str) -> Option<WebResponse> {
    site().serve(&WebRequest { path, accept_encoding: None, if_none_match: None })
}

fn get_with(path: &str, enc: Option<&str>, inm: Option<&str>) -> Option<WebResponse> {
    site().serve(&WebRequest { path, accept_encoding: enc, if_none_match: inm })
}

fn header<'a>(r: &'a WebResponse, name: &str) -> Option<&'a str> {
    r.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

// ---- routing ----------------------------------------------------------------

#[test]
fn the_root_is_a_public_home_page_and_the_app_is_elsewhere() {
    let home = get("/").unwrap();
    assert_eq!(home.status, 200);
    let html = String::from_utf8(home.body.to_vec()).unwrap();
    assert!(html.contains("Your workspace."));
    assert!(html.contains("href=\"/privacy\""));
    assert!(html.contains("AI-generated Non-Consensual Intimate Imagery"));
    assert!(!html.contains("<form"));
    assert!(!html.contains("<script"));
    assert!(!html.contains("style="));
    assert!(html.contains("href=\"/app\""));
    assert!(html.contains("href=\"/site.css\""));
    assert_eq!(header(&get("/site.css").unwrap(), "Content-Type"), Some("text/css; charset=utf-8"));
    assert!(html.contains("Application name: drift"));
    assert!(html.contains("Purpose of drift"));
    assert_ne!(html.as_bytes(), INDEX);
    for p in ["/index.html", "/app"] {
        let r = get(p).unwrap();
        assert_eq!((r.status, &*r.body), (200, INDEX), "{p}");
    }
}

#[test]
fn a_known_asset_is_served_with_its_type() {
    let r = get("/assets/app-1.js").unwrap();
    assert_eq!((r.status, &*r.body), (200, JS));
    assert_eq!(header(&r, "Content-Type"), Some("text/javascript; charset=utf-8"));
    assert_eq!(
        header(&get("/assets/app-1.css").unwrap(), "Content-Type"),
        Some("text/css; charset=utf-8")
    );
}

#[test]
fn a_missing_file_is_a_real_404_not_the_shell() {
    // Answering a script URL with an HTML page makes a typo look like a
    // JavaScript syntax error.
    for p in ["/assets/missing.js", "/favicon.ico", "/assets/", "/app.js"] {
        assert_eq!(get(p).unwrap().status, 404, "{p}");
    }
}

#[test]
fn an_extensionless_path_is_a_client_side_route_and_gets_the_shell() {
    for p in ["/chat", "/chat/20261008", "/settings"] {
        let r = get(p).unwrap();
        assert_eq!((r.status, &*r.body), (200, INDEX), "{p}");
    }
}

#[test]
fn privacy_is_a_public_document_not_the_app_shell() {
    let r = get("/privacy").unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(header(&r, "Content-Type"), Some("text/html; charset=utf-8"));
    assert_eq!(header(&r, "Cache-Control"), Some("no-cache"));
    let html = String::from_utf8(r.body.to_vec()).unwrap();
    assert_ne!(html.as_bytes(), INDEX);
    assert!(html.contains("drift privacy policy"));
    assert!(html.contains("How long data is kept"));
    assert!(html.contains("Who Google user data is shared with"));
    assert!(html.contains("Limited Use"));
    assert!(html.contains("sub"));
    assert!(!html.contains("<script"));
    assert!(!html.contains("style="));
    assert!(header(&r, "Content-Security-Policy").is_some());
}

#[test]
fn the_transports_own_paths_are_never_answered_with_the_shell() {
    for p in ["/acp", "/status", "/auth/login", "/auth/logout", "/auth/anything"] {
        assert!(get(p).is_none(), "{p} belongs to the transport");
    }
}

#[test]
fn a_bundle_with_no_shell_serves_404_not_a_panic() {
    let s = StaticSite::new(&[Asset { path: "/a.js", body: b"x", gzip: b"", hash: "h" }]);
    let r = s.serve(&WebRequest { path: "/chat", accept_encoding: None, if_none_match: None });
    assert_eq!(r.unwrap().status, 404);
}

// ---- path safety --------------------------------------------------------------

#[test]
fn traversal_and_odd_paths_are_refused_not_normalised() {
    for p in [
        "/../etc/passwd",
        "/assets/../index.html",
        "/assets/..%2f..%2fetc/passwd",
        "/%2e%2e/secret",
        "/assets/%2e%2e/x",
        "//evil.example/x",
        "/assets//app-1.js",
        "/assets\\app-1.js",
        "/a\0b",
        "/with space",
        "/caf\u{e9}",
        "no-leading-slash",
        "",
    ] {
        let r = get(p).unwrap_or_else(|| panic!("{p:?} must be answered, not passed through"));
        assert_eq!(r.status, 400, "{p:?} was not refused");
    }
}

#[test]
fn an_overlong_path_is_refused() {
    assert_eq!(get(&format!("/{}", "a".repeat(600))).unwrap().status, 400);
}

#[test]
fn a_refused_path_never_reveals_which_files_exist() {
    let a = get("/../index.html").unwrap();
    let b = get("/../nope").unwrap();
    assert_eq!((a.status, &*a.body), (b.status, &*b.body));
}

// ---- security headers -----------------------------------------------------------

#[test]
fn every_response_carries_the_security_headers() {
    for p in ["/", "/assets/app-1.js", "/chat", "/missing.js", "/../x"] {
        let r = get(p).unwrap();
        for (name, want) in [
            ("X-Content-Type-Options", "nosniff"),
            ("Referrer-Policy", "no-referrer"),
            ("X-Frame-Options", "DENY"),
            ("Cross-Origin-Opener-Policy", "same-origin"),
            ("Cross-Origin-Resource-Policy", "same-origin"),
        ] {
            assert_eq!(header(&r, name), Some(want), "{name} missing on {p}");
        }
        assert!(header(&r, "Content-Security-Policy").is_some(), "no CSP on {p}");
        assert_eq!(
            header(&r, "Permissions-Policy"),
            Some("camera=(), microphone=(self), geolocation=()"),
            "unexpected Permissions-Policy on {p}"
        );
    }
}

#[test]
fn a_304_still_carries_the_security_headers() {
    let r = get_with("/index.html", None, Some("\"h-index\"")).unwrap();
    assert_eq!(r.status, 304);
    assert!(header(&r, "Content-Security-Policy").is_some());
}

#[test]
fn the_csp_forbids_inline_script_remote_origins_framing_and_plugins() {
    let csp = CONTENT_SECURITY_POLICY;
    assert!(csp.contains("default-src 'none'"));
    assert!(csp.contains("script-src 'self'"));
    assert!(csp.contains("connect-src 'self'"));
    assert!(csp.contains("frame-ancestors 'none'"));
    assert!(csp.contains("object-src 'none'"));
    assert!(csp.contains("base-uri 'none'"));
    for loosening in ["unsafe-inline", "unsafe-eval", "http:", "https:", "*", "data: ", "blob:"] {
        let directive_with_script =
            csp.split(';').find(|d| d.trim().starts_with("script-src")).unwrap();
        assert!(
            !directive_with_script.contains(loosening),
            "script-src must not contain {loosening:?}: {directive_with_script}"
        );
    }
    assert!(!csp.contains("unsafe-inline"), "no directive may allow inline");
    assert!(!csp.contains("unsafe-eval"));
}

#[test]
fn only_images_may_use_data_uris() {
    let csp = CONTENT_SECURITY_POLICY;
    let with_data: Vec<&str> =
        csp.split(';').map(str::trim).filter(|d| d.contains("data:")).collect();
    assert_eq!(with_data.len(), 1);
    assert!(with_data[0].starts_with("img-src"));
}

// ---- caching and compression ----------------------------------------------------

#[test]
fn the_shell_is_always_revalidated_and_hashed_assets_are_cached_forever() {
    assert_eq!(header(&get("/").unwrap(), "Cache-Control"), Some("no-cache"));
    assert_eq!(header(&get("/chat").unwrap(), "Cache-Control"), Some("no-cache"));
    assert_eq!(
        header(&get("/assets/app-1.js").unwrap(), "Cache-Control"),
        Some("public, max-age=31536000, immutable")
    );
}

#[test]
fn an_etag_is_sent_and_a_matching_if_none_match_gets_304_with_no_body() {
    let r = get("/assets/app-1.js").unwrap();
    assert_eq!(header(&r, "ETag"), Some("\"h-js\""));
    let hit = get_with("/assets/app-1.js", None, Some("\"h-js\"")).unwrap();
    assert_eq!(hit.status, 304);
    assert!(hit.body.is_empty());
    assert_eq!(header(&hit, "ETag"), Some("\"h-js\""));
}

#[test]
fn if_none_match_handles_lists_weak_validators_and_star() {
    for inm in ["\"x\", \"h-js\"", "W/\"h-js\"", "*", "\"h-js\" , \"y\""] {
        assert_eq!(get_with("/assets/app-1.js", None, Some(inm)).unwrap().status, 304, "{inm}");
    }
    for inm in ["\"other\"", "", "h-js"] {
        assert_eq!(get_with("/assets/app-1.js", None, Some(inm)).unwrap().status, 200, "{inm:?}");
    }
}

#[test]
fn gzip_is_sent_only_to_clients_that_accept_it() {
    let plain = get_with("/assets/app-1.js", None, None).unwrap();
    assert_eq!(&*plain.body, JS);
    assert!(header(&plain, "Content-Encoding").is_none());

    let gz = get_with("/assets/app-1.js", Some("gzip, deflate, br"), None).unwrap();
    assert_eq!(&*gz.body, JS_GZ);
    assert_eq!(header(&gz, "Content-Encoding"), Some("gzip"));
    assert_eq!(header(&gz, "Vary"), Some("Accept-Encoding"));
}

#[test]
fn gzip_q_zero_and_lookalikes_do_not_count_as_acceptance() {
    for enc in ["gzip;q=0", "gzip; q=0.0", "identity", "br", "xgzip", "gzipx", ""] {
        let r = get_with("/assets/app-1.js", Some(enc), None).unwrap();
        assert_eq!(&*r.body, JS, "{enc:?} must not select gzip");
    }
    for enc in ["GZIP", "gzip;q=0.5", " gzip ", "deflate, gzip;q=1"] {
        assert_eq!(&*get_with("/assets/app-1.js", Some(enc), None).unwrap().body, JS_GZ, "{enc:?}");
    }
}

#[test]
fn an_asset_with_no_gzip_form_is_sent_plain_even_to_a_gzip_client() {
    let r = get_with("/assets/app-1.css", Some("gzip"), None).unwrap();
    assert_eq!(&*r.body, CSS);
    assert!(header(&r, "Content-Encoding").is_none());
}

#[test]
fn the_304_does_not_depend_on_the_encoding_the_client_asked_for() {
    assert_eq!(get_with("/assets/app-1.js", Some("gzip"), Some("\"h-js\"")).unwrap().status, 304);
    assert_eq!(get_with("/assets/app-1.js", None, Some("\"h-js\"")).unwrap().status, 304);
}

#[test]
fn error_responses_are_never_cached() {
    assert_eq!(header(&get("/missing.js").unwrap(), "Cache-Control"), Some("no-store"));
    assert_eq!(header(&get("/../x").unwrap(), "Cache-Control"), Some("no-store"));
}

#[test]
fn unknown_extensions_get_a_safe_generic_type_and_nosniff() {
    let s = StaticSite::new(&[Asset { path: "/x.weird", body: b"?", gzip: b"", hash: "h" }]);
    let r = s
        .serve(&WebRequest { path: "/x.weird", accept_encoding: None, if_none_match: None })
        .unwrap();
    assert_eq!(header(&r, "Content-Type"), Some("application/octet-stream"));
    assert_eq!(header(&r, "X-Content-Type-Options"), Some("nosniff"));
}
