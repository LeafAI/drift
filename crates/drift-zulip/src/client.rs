use std::time::Duration;

use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ZulipClientError {
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("rate limited by zulip; retry after {retry_after:?}")]
    RateLimited { retry_after: Duration },
    #[error("zulip event queue expired (BAD_EVENT_QUEUE_ID)")]
    BadEventQueueId,
    #[error("zulip api error ({status}): {message}")]
    Api { status: u16, message: String },
}

#[derive(Debug, Clone, Deserialize)]
pub struct RegisterQueueResponse {
    pub queue_id: String,
    pub last_event_id: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EventsResponse {
    #[serde(default)]
    pub events: Vec<ZulipEvent>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ZulipEvent {
    pub id: i64,
    #[serde(rename = "type")]
    pub event_type: String,
    pub message: Option<ZulipMessage>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ZulipMessage {
    pub id: u64,
    #[serde(default)]
    pub sender_id: u64,
    pub sender_email: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub content: String,
    #[serde(rename = "type", default)]
    pub msg_type: String,
    #[serde(default)]
    pub display_recipient: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SendMessageResponse {
    pub id: u64,
}

#[derive(Debug, Clone, Serialize)]
struct RegisterParams<'a> {
    event_types: &'a str,
    apply_markdown: &'a str,
}

#[derive(Debug, Clone)]
pub struct ZulipClient {
    http: reqwest::Client,
    base_url: String,
    bot_email: String,
    api_key: String,
}

impl ZulipClient {
    pub fn new(
        server_url: impl Into<String>,
        bot_email: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(90))
            .build()
            .expect("failed to build reqwest client");
        Self {
            http,
            base_url: server_url.into().trim_end_matches('/').to_string(),
            bot_email: bot_email.into(),
            api_key: api_key.into(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/v1{path}", self.base_url)
    }

    fn parse_retry_after(resp: &reqwest::Response) -> Duration {
        resp.headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<f64>().ok())
            .map(|secs| Duration::from_secs_f64(secs.max(1.0)))
            .unwrap_or_else(|| Duration::from_secs(5))
    }

    async fn check_error(resp: reqwest::Response) -> Result<reqwest::Response, ZulipClientError> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_after = Self::parse_retry_after(&resp);
            return Err(ZulipClientError::RateLimited { retry_after });
        }
        let body = resp.text().await.unwrap_or_default();
        if body.contains("BAD_EVENT_QUEUE_ID") {
            return Err(ZulipClientError::BadEventQueueId);
        }
        Err(ZulipClientError::Api {
            status: status.as_u16(),
            message: body,
        })
    }

    pub async fn register_queue(&self) -> Result<RegisterQueueResponse, ZulipClientError> {
        let resp = self
            .http
            .post(self.url("/register"))
            .basic_auth(&self.bot_email, Some(&self.api_key))
            .form(&RegisterParams {
                event_types: r#"["message"]"#,
                apply_markdown: "false",
            })
            .send()
            .await?;
        let resp = Self::check_error(resp).await?;
        Ok(resp.json::<RegisterQueueResponse>().await?)
    }

    pub async fn get_events(
        &self,
        queue_id: &str,
        last_event_id: i64,
    ) -> Result<EventsResponse, ZulipClientError> {
        let resp = self
            .http
            .get(self.url("/events"))
            .basic_auth(&self.bot_email, Some(&self.api_key))
            .query(&[
                ("queue_id", queue_id),
                ("last_event_id", &last_event_id.to_string()),
                ("apply_markdown", "false"),
            ])
            .send()
            .await?;
        let resp = Self::check_error(resp).await?;
        Ok(resp.json::<EventsResponse>().await?)
    }

    pub async fn send_stream_message(
        &self,
        stream: &str,
        topic: &str,
        content: &str,
    ) -> Result<u64, ZulipClientError> {
        let resp = self
            .http
            .post(self.url("/messages"))
            .basic_auth(&self.bot_email, Some(&self.api_key))
            .form(&[
                ("type", "stream"),
                ("to", stream),
                ("topic", topic),
                ("content", content),
            ])
            .send()
            .await?;
        let resp = Self::check_error(resp).await?;
        let parsed = resp.json::<SendMessageResponse>().await?;
        Ok(parsed.id)
    }

    pub async fn update_message(
        &self,
        message_id: u64,
        content: &str,
    ) -> Result<(), ZulipClientError> {
        let resp = self
            .http
            .patch(self.url(&format!("/messages/{message_id}")))
            .basic_auth(&self.bot_email, Some(&self.api_key))
            .form(&[("content", content)])
            .send()
            .await?;
        let _ = Self::check_error(resp).await?;
        Ok(())
    }
}
