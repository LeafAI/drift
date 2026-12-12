//! The real bundle, built by `build.rs` with bun and compiled in.

use crate::site::StaticSite;

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

/// The bundled front end.
pub fn site() -> StaticSite {
    StaticSite::new(ASSETS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use drift_core::web_app::{WebApp, WebRequest};

    fn get(path: &str, enc: Option<&str>) -> drift_core::web_app::WebResponse {
        site().serve(&WebRequest { path, accept_encoding: enc, if_none_match: None }).unwrap()
    }

    #[test]
    fn the_built_bundle_has_a_shell_that_names_only_bundled_files() {
        let shell = get("/index.html", None);
        assert_eq!(shell.status, 200);
        let html = String::from_utf8(shell.body.to_vec()).unwrap();
        assert!(html.contains("<div id=\"root\">"), "{html}");
        // Every script and stylesheet the shell references must exist.
        let refs: Vec<&str> =
            html.split(['"', '\'']).filter(|s| s.starts_with("/assets/")).collect();
        assert!(!refs.is_empty(), "the shell references no bundled files: {html}");
        for r in refs {
            assert_eq!(get(r, None).status, 200, "the shell references {r}, which is not served");
        }
    }

    #[test]
    fn the_shell_has_no_inline_script_so_the_strict_csp_can_hold() {
        let html = String::from_utf8(get("/index.html", None).body.to_vec()).unwrap();
        assert!(!html.contains("<script>"), "an inline script would be blocked by the CSP");
        assert!(!html.contains("onclick=") && !html.contains("javascript:"));
        assert!(!html.contains("style=\""), "inline styles would be blocked by the CSP");
    }

    #[test]
    fn source_maps_are_not_shipped() {
        for a in ASSETS {
            assert!(!a.path.ends_with(".map"), "{} would ship the source", a.path);
        }
    }

    #[test]
    fn the_bundle_is_compressed_where_it_helps() {
        let js = ASSETS.iter().find(|a| a.path.ends_with(".js")).expect("a script");
        assert!(!js.gzip.is_empty() && js.gzip.len() < js.body.len());
        assert_eq!(get(js.path, Some("gzip")).body.len(), js.gzip.len());
    }
}
