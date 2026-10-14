use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Client, Url};
use serde_json::Value;

use super::{UsageAdapter, UsageError, UsageSnapshot, model};
use crate::{DriftProviderConfig, chatgpt_auth, effective_anthropic_auth_type};

pub(super) struct Claude;
pub(super) struct ChatGpt;

fn client(config: &DriftProviderConfig) -> Result<Client, UsageError> {
    let builder = Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none());
    let builder = match &config.http_proxy {
        Some(p) => builder.proxy(reqwest::Proxy::http(p).map_err(|_| UsageError::Transport)?),
        None => builder,
    };
    let builder = match &config.https_proxy {
        Some(p) => builder.proxy(reqwest::Proxy::https(p).map_err(|_| UsageError::Transport)?),
        None => builder,
    };
    builder.build().map_err(|_| UsageError::Transport)
}

fn endpoint(base: Option<&str>, default: &str, path: &str) -> Result<Url, UsageError> {
    let mut url = Url::parse(base.unwrap_or(default)).map_err(|_| UsageError::Endpoint)?;
    let loopback = url.host_str().is_some_and(|h| {
        h == "localhost" || h.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    });
    if (url.scheme() != "https" && !(url.scheme() == "http" && loopback))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(UsageError::Endpoint);
    }
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

async fn response(request: reqwest::RequestBuilder) -> Result<Value, UsageError> {
    let reply = request.send().await.map_err(|_| UsageError::Transport)?;
    if !reply.status().is_success() {
        return Err(UsageError::Http(reply.status().as_u16()));
    }
    let mut reply = reply;
    let mut body = Vec::new();
    while let Some(chunk) = reply.chunk().await.map_err(|_| UsageError::Transport)? {
        if body.len().saturating_add(chunk.len()) > 1024 * 1024 {
            return Err(UsageError::Response);
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| UsageError::Response)
}

#[async_trait]
impl UsageAdapter for Claude {
    fn supports(&self, c: &DriftProviderConfig) -> bool {
        matches!(c.provider_type.as_str(), "anthropic" | "anthropic-compatible")
            && c.api_key.as_deref().is_some_and(|k| {
                effective_anthropic_auth_type(c.auth_type.as_deref(), k).as_deref()
                    == Some("bearer")
            })
    }

    async fn query(
        &self,
        name: &str,
        c: &DriftProviderConfig,
    ) -> Result<UsageSnapshot, UsageError> {
        let token =
            c.api_key.as_deref().filter(|t| !t.is_empty()).ok_or(UsageError::Credentials)?;
        let url = endpoint(c.base_url.as_deref(), "https://api.anthropic.com", "/api/oauth/usage")?;
        let request = client(c)?
            .get(url)
            .bearer_auth(token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("anthropic-version", "2023-06-01");
        let value = response(request).await?;
        model::parse_claude(name, value).map_err(|_| UsageError::Response)
    }
}

#[async_trait]
impl UsageAdapter for ChatGpt {
    fn supports(&self, c: &DriftProviderConfig) -> bool {
        c.provider_type == "openai-chatgpt"
    }

    async fn query(
        &self,
        name: &str,
        c: &DriftProviderConfig,
    ) -> Result<UsageSnapshot, UsageError> {
        let http = client(c)?;
        let path = match &c.chatgpt_auth_path {
            Some(p) => chatgpt_auth::expand_tilde(std::path::Path::new(p)),
            None => chatgpt_auth::default_auth_path().map_err(|_| UsageError::Credentials)?,
        };
        let credential = chatgpt_auth::load_or_refresh_credential(&path, &http)
            .await
            .map_err(|_| UsageError::Credentials)?;
        let url =
            endpoint(c.base_url.as_deref(), "https://chatgpt.com", "/backend-api/wham/usage")?;
        let request =
            http.get(url).bearer_auth(&credential.access_token).header("User-Agent", "codex-cli");
        let request = match credential.account_id {
            Some(id) => request.header("ChatGPT-Account-Id", id),
            None => request,
        };
        let value = response(request).await?;
        model::parse_chatgpt(name, value).map_err(|_| UsageError::Response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_strip_generation_paths_and_queries() {
        let url = endpoint(
            Some("https://chatgpt.com/backend-api/codex?secret=x"),
            "",
            "/backend-api/wham/usage",
        )
        .unwrap();
        assert_eq!(url.as_str(), "https://chatgpt.com/backend-api/wham/usage");
        assert!(endpoint(Some("http://example.com"), "", "/usage").is_err());
        assert!(endpoint(Some("https://u:p@example.com"), "", "/usage").is_err());
        assert!(endpoint(Some("http://127.0.0.1:1/v1"), "", "/usage").is_ok());
    }

    #[test]
    fn api_keys_do_not_claim_subscription_limits() {
        let c = DriftProviderConfig::new("anthropic", "m").with_api_key("sk-ant-api03-test");
        assert!(!Claude.supports(&c));
        assert!(!ChatGpt.supports(&DriftProviderConfig::new("openai", "m")));
        assert!(Claude.supports(&c.with_auth_type("bearer")));
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn server(status: u16, body: &str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let body = body.to_string();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            loop {
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&buf[..n]);
                if bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let reply = format!(
                "HTTP/1.1 {status} Result\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
            String::from_utf8(bytes).unwrap()
        });
        (url, task)
    }

    #[tokio::test]
    async fn claude_uses_get_oauth_headers_and_not_a_generation_request() {
        let (url, request) = server(200, r#"{"five_hour":{"utilization":23}}"#).await;
        let c = DriftProviderConfig::new("anthropic", "unused")
            .with_api_key("sk-ant-oat01-test")
            .with_base_url(url);
        let result = super::super::UsageRegistry::default().query("work", &c).await.unwrap();
        assert_eq!(result.windows[0].used_percent, 23.0);
        let request = request.await.unwrap().to_lowercase();
        assert!(request.starts_with("get /api/oauth/usage "));
        assert!(request.contains("authorization: bearer sk-ant-oat01-test"));
        assert!(request.contains("anthropic-beta: oauth-2025-04-20"));
        assert!(!request.contains("x-api-key:"));
    }

    #[tokio::test]
    async fn chatgpt_uses_the_named_auth_file_and_account_header() {
        use base64::Engine;
        let (url, request) =
            server(200, r#"{"rate_limit":{"primary_window":{"used_percent":7}}}"#).await;
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("auth.json");
        let claims =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"exp":4102444800}"#);
        let token = format!("header.{claims}.signature");
        std::fs::write(&file, serde_json::json!({"access_token":token,"refresh_token":"unused","id_token":"unused","account_id":"account-test","last_refresh":"unused"}).to_string()).unwrap();
        let c = DriftProviderConfig::new("openai-chatgpt", "unused")
            .with_chatgpt_auth_path(file.to_string_lossy())
            .with_base_url(url);
        let result = super::super::UsageRegistry::default().query("pro", &c).await.unwrap();
        assert_eq!(result.windows[0].used_percent, 7.0);
        let request = request.await.unwrap().to_lowercase();
        assert!(request.starts_with("get /backend-api/wham/usage "));
        assert!(request.contains("chatgpt-account-id: account-test"));
        assert!(request.contains(&format!("authorization: bearer {}", token.to_lowercase())));
    }

    #[tokio::test]
    async fn upstream_errors_do_not_echo_sensitive_body_text() {
        let (url, request) = server(401, "TOKEN-CANARY").await;
        let c = DriftProviderConfig::new("anthropic", "unused")
            .with_auth_type("bearer")
            .with_api_key("test")
            .with_base_url(url);
        let error = Claude.query("work", &c).await.unwrap_err();
        assert!(matches!(error, UsageError::Http(401)));
        assert!(!error.to_string().contains("TOKEN-CANARY"));
        request.await.unwrap();
    }
}
