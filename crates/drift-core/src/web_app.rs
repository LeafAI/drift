//! The seam between the WebSocket/HTTP transport and an *optional* bundled
//! web front end.
//!
//! The transport (in the `drift` binary crate) knows nothing about HTML, assets
//! or bundlers. It asks whatever implements [`WebApp`] for a response to a plain
//! `GET`. With none installed it answers nothing, exactly as it always has, so a
//! build without a front end (see the `drift-web` crate) carries no pages, no
//! assets and no bundler dependency.
//!
//! Only vocabulary lives here -- a trait and plain data -- and no behaviour.

use std::borrow::Cow;

/// A plain `GET` for a page or asset.
#[derive(Debug, Clone, Copy)]
pub struct WebRequest<'a> {
    /// The request path, already stripped of any query string.
    pub path: &'a str,
    /// The `Accept-Encoding` header, if the client sent one.
    pub accept_encoding: Option<&'a str>,
    /// The `If-None-Match` header, if the client sent one.
    pub if_none_match: Option<&'a str>,
}

/// A response for the transport to write verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebResponse {
    pub status: u16,
    /// Header names are canonical (`Content-Type`); every value is a single
    /// line. The transport adds `Content-Length` and `Connection` itself.
    pub headers: Vec<(&'static str, String)>,
    /// Empty for a `304`.
    pub body: Cow<'static, [u8]>,
}

/// A bundled web front end.
pub trait WebApp: Send + Sync {
    /// The response for `request`, or `None` when this front end does not own
    /// the path -- the transport then answers as if no front end were installed.
    fn serve(&self, request: &WebRequest<'_>) -> Option<WebResponse>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct OnlyRoot;
    impl WebApp for OnlyRoot {
        fn serve(&self, request: &WebRequest<'_>) -> Option<WebResponse> {
            (request.path == "/").then(|| WebResponse {
                status: 200,
                headers: vec![("Content-Type", "text/html".into())],
                body: Cow::Borrowed(b"<p>hi</p>"),
            })
        }
    }

    #[test]
    fn a_web_app_is_usable_as_a_trait_object_and_may_decline_a_path() {
        let app: Arc<dyn WebApp> = Arc::new(OnlyRoot);
        let req = |path| WebRequest { path, accept_encoding: None, if_none_match: None };
        assert_eq!(app.serve(&req("/")).map(|r| r.status), Some(200));
        assert!(app.serve(&req("/other")).is_none());
    }
}
