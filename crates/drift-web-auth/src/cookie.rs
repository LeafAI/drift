//! The session cookie: building `Set-Cookie` values and reading the token back.

use crate::session::SessionToken;
use std::time::Duration;

/// Name of the session cookie.
pub const SESSION_COOKIE: &str = "drift_session";

/// Builds the `Set-Cookie` value that establishes a session.
///
/// `secure` should be true whenever the client reached us over TLS (directly or
/// via a trusted proxy). It is a parameter, not hard-wired, because a browser
/// silently discards a `Secure` cookie set over plain `http://`, which would
/// make local loopback development impossible to log in to.
pub fn session_cookie(token: &SessionToken, max_age: Duration, secure: bool) -> String {
    let mut c = format!(
        "{SESSION_COOKIE}={}; Path=/; Max-Age={}; HttpOnly; SameSite=Strict",
        token.as_str(),
        max_age.as_secs()
    );
    if secure {
        c.push_str("; Secure");
    }
    c
}

/// `Set-Cookie` value that makes the browser drop the session cookie.
pub fn clear_cookie(secure: bool) -> String {
    let mut c = format!("{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict");
    if secure {
        c.push_str("; Secure");
    }
    c
}

/// Extracts the session token from a `Cookie` request header, if present.
pub fn token_from_cookie_header(header: &str) -> Option<SessionToken> {
    header
        .split(';')
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == SESSION_COOKIE)
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
        .map(SessionToken::from_client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_has_httponly_samesite_strict_and_path() {
        let tok = SessionToken::generate();
        let c = session_cookie(&tok, Duration::from_secs(3600), false);
        for attr in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age=3600"] {
            assert!(c.contains(attr), "missing {attr} in {c}");
        }
        assert!(c.starts_with(&format!("drift_session={}", tok.as_str())));
    }

    #[test]
    fn secure_attribute_follows_the_secure_flag() {
        let tok = SessionToken::generate();
        assert!(session_cookie(&tok, Duration::from_secs(1), true).contains("; Secure"));
        assert!(!session_cookie(&tok, Duration::from_secs(1), false).contains("Secure"));
        assert!(clear_cookie(true).contains("; Secure"));
        assert!(clear_cookie(true).contains("Max-Age=0"));
    }

    #[test]
    fn token_is_found_among_other_cookies() {
        let t = token_from_cookie_header("a=1; drift_session=abc123; b=2").unwrap();
        assert_eq!(t.as_str(), "abc123");
        assert!(token_from_cookie_header("a=1; b=2").is_none());
        assert!(token_from_cookie_header("drift_session=").is_none());
        assert!(token_from_cookie_header("").is_none());
    }

    #[test]
    fn cookie_name_must_match_exactly() {
        assert!(token_from_cookie_header("xdrift_session=abc").is_none());
        assert!(token_from_cookie_header("drift_session2=abc").is_none());
    }
}
