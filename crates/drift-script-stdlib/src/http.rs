//! HTTP module bindings for Drift Script.
//!
//! Provides: `get`, `post`, `fetch` — each returning
//! `{status, headers, body}`.

use std::collections::HashMap;
use std::sync::Arc;

use drift_script::{DriftValue, NativeFn};

use crate::{error_object, require_string};

pub fn all_bindings() -> Vec<(&'static str, NativeFn)> {
    vec![
        ("get", native_http_get()),
        ("post", native_http_post()),
        ("fetch", native_http_fetch()),
    ]
}

fn headers_to_value(headers: &reqwest::header::HeaderMap) -> DriftValue {
    let mut map = HashMap::new();
    for (key, value) in headers {
        let key_str = key.as_str().to_string();
        let val_str = value.to_str().unwrap_or("").to_string();
        map.insert(key_str, DriftValue::String(Arc::new(val_str)));
    }
    DriftValue::Object(map)
}

fn native_http_get() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let url = match require_string(&args, 0, "http.get") {
                Ok(u) => u,
                Err(e) => return e,
            };

            if url.is_empty() {
                return error_object("http.get: url must not be empty");
            }

            let client = reqwest::Client::new();
            match client.get(&url).send().await {
                Ok(response) => {
                    let status = response.status().as_u16() as f64;
                    let headers = headers_to_value(response.headers());
                    match response.text().await {
                        Ok(body) => {
                            let mut map = HashMap::new();
                            map.insert("status".to_string(), DriftValue::Number(status));
                            map.insert("headers".to_string(), headers);
                            map.insert("body".to_string(), DriftValue::String(Arc::new(body)));
                            DriftValue::Object(map)
                        }
                        Err(e) => error_object(&format!(
                            "http.get: failed to read response body: {}",
                            e
                        )),
                    }
                }
                Err(e) => error_object(&format!("http.get: request failed: {}", e)),
            }
        })
    })
}

fn native_http_post() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let url = match require_string(&args, 0, "http.post") {
                Ok(u) => u,
                Err(e) => return e,
            };
            let body = match require_string(&args, 1, "http.post") {
                Ok(b) => b,
                Err(e) => return e,
            };

            if url.is_empty() {
                return error_object("http.post: url must not be empty");
            }

            let content_type = match args.get(2) {
                Some(DriftValue::String(s)) => s.to_string(),
                _ => "application/json".to_string(),
            };

            let client = reqwest::Client::new();
            match client
                .post(&url)
                .header("Content-Type", &content_type)
                .body(body)
                .send()
                .await
            {
                Ok(response) => {
                    let status = response.status().as_u16() as f64;
                    let headers = headers_to_value(response.headers());
                    match response.text().await {
                        Ok(response_body) => {
                            let mut map = HashMap::new();
                            map.insert("status".to_string(), DriftValue::Number(status));
                            map.insert("headers".to_string(), headers);
                            map.insert(
                                "body".to_string(),
                                DriftValue::String(Arc::new(response_body)),
                            );
                            DriftValue::Object(map)
                        }
                        Err(e) => error_object(&format!(
                            "http.post: failed to read response body: {}",
                            e
                        )),
                    }
                }
                Err(e) => error_object(&format!("http.post: request failed: {}", e)),
            }
        })
    })
}

fn native_http_fetch() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let url = match require_string(&args, 0, "http.fetch") {
                Ok(u) => u,
                Err(e) => return e,
            };

            if url.is_empty() {
                return error_object("http.fetch: url must not be empty");
            }

            let method = match args.get(1) {
                Some(DriftValue::String(s)) => s.to_uppercase(),
                _ => "GET".to_string(),
            };

            let body_str = match args.get(2) {
                Some(DriftValue::String(s)) => Some(s.to_string()),
                _ => None,
            };

            let client = reqwest::Client::new();
            let request = match method.as_str() {
                "GET" => client.get(&url),
                "POST" => client.post(&url),
                "PUT" => client.put(&url),
                "DELETE" => client.delete(&url),
                "PATCH" => client.patch(&url),
                "HEAD" => client.head(&url),
                _ => {
                    return error_object(&format!(
                        "http.fetch: unsupported method '{}'",
                        method
                    ))
                }
            };

            let request = match body_str {
                Some(b) => request
                    .header("Content-Type", "application/json")
                    .body(b),
                None => request,
            };

            match request.send().await {
                Ok(response) => {
                    let status = response.status().as_u16() as f64;
                    let headers = headers_to_value(response.headers());
                    match response.text().await {
                        Ok(response_body) => {
                            let mut map = HashMap::new();
                            map.insert("status".to_string(), DriftValue::Number(status));
                            map.insert("headers".to_string(), headers);
                            map.insert(
                                "body".to_string(),
                                DriftValue::String(Arc::new(response_body)),
                            );
                            DriftValue::Object(map)
                        }
                        Err(e) => error_object(&format!(
                            "http.fetch: failed to read response body: {}",
                            e
                        )),
                    }
                }
                Err(e) => error_object(&format!("http.fetch: request failed: {}", e)),
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn call_native(fn_: &NativeFn, args: Vec<DriftValue>) -> DriftValue {
        fn_(args).await
    }

    #[tokio::test]
    async fn test_http_get_success() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/hello"))
            .respond_with(ResponseTemplate::new(200).set_body_string("hello world"))
            .mount(&mock_server)
            .await;

        let url = format!("{}/hello", mock_server.uri());
        let result = call_native(
            &native_http_get(),
            vec![DriftValue::String(Arc::new(url))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("status"), Some(DriftValue::Number(200.0))));
            if let Some(DriftValue::String(body)) = map.get("body") {
                assert_eq!(body.as_str(), "hello world");
            } else {
                panic!("expected body string");
            }
            assert!(map.contains_key("headers"));
        } else {
            panic!("expected object, got {:?}", result);
        }
    }

    #[tokio::test]
    async fn test_http_get_missing_url() {
        let result = call_native(&native_http_get(), vec![]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_http_get_empty_url() {
        let result = call_native(
            &native_http_get(),
            vec![DriftValue::String(Arc::new("".to_string()))],
        )
        .await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_http_get_wrong_type() {
        let result = call_native(
            &native_http_get(),
            vec![DriftValue::Number(42.0)],
        )
        .await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_http_get_non_2xx_status() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/notfound"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&mock_server)
            .await;

        let url = format!("{}/notfound", mock_server.uri());
        let result = call_native(
            &native_http_get(),
            vec![DriftValue::String(Arc::new(url))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("status"), Some(DriftValue::Number(404.0))));
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_http_post_success() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/data"))
            .respond_with(ResponseTemplate::new(201).set_body_string("created"))
            .mount(&mock_server)
            .await;

        let url = format!("{}/data", mock_server.uri());
        let result = call_native(
            &native_http_post(),
            vec![
                DriftValue::String(Arc::new(url)),
                DriftValue::String(Arc::new("{\"key\":\"value\"}".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("status"), Some(DriftValue::Number(201.0))));
            if let Some(DriftValue::String(body)) = map.get("body") {
                assert_eq!(body.as_str(), "created");
            } else {
                panic!("expected body string");
            }
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_http_post_missing_body() {
        let result = call_native(
            &native_http_post(),
            vec![DriftValue::String(Arc::new("http://localhost".to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_http_post_with_custom_content_type() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/upload"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&mock_server)
            .await;

        let url = format!("{}/upload", mock_server.uri());
        let result = call_native(
            &native_http_post(),
            vec![
                DriftValue::String(Arc::new(url)),
                DriftValue::String(Arc::new("raw data".to_string())),
                DriftValue::String(Arc::new("text/plain".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("status"), Some(DriftValue::Number(200.0))));
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_http_fetch_get_method() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/resource"))
            .respond_with(ResponseTemplate::new(200).set_body_string("resource data"))
            .mount(&mock_server)
            .await;

        let url = format!("{}/resource", mock_server.uri());
        let result = call_native(
            &native_http_fetch(),
            vec![
                DriftValue::String(Arc::new(url)),
                DriftValue::String(Arc::new("GET".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("status"), Some(DriftValue::Number(200.0))));
            if let Some(DriftValue::String(body)) = map.get("body") {
                assert_eq!(body.as_str(), "resource data");
            } else {
                panic!("expected body string");
            }
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_http_fetch_delete_method() {
        let mock_server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/item/1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&mock_server)
            .await;

        let url = format!("{}/item/1", mock_server.uri());
        let result = call_native(
            &native_http_fetch(),
            vec![
                DriftValue::String(Arc::new(url)),
                DriftValue::String(Arc::new("DELETE".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("status"), Some(DriftValue::Number(204.0))));
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_http_fetch_unsupported_method() {
        let result = call_native(
            &native_http_fetch(),
            vec![
                DriftValue::String(Arc::new("http://localhost".to_string())),
                DriftValue::String(Arc::new("CONNECT".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_http_fetch_missing_url() {
        let result = call_native(&native_http_fetch(), vec![]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_http_fetch_empty_url() {
        let result = call_native(
            &native_http_fetch(),
            vec![DriftValue::String(Arc::new("".to_string()))],
        )
        .await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_http_post_empty_url() {
        let result = call_native(
            &native_http_post(),
            vec![
                DriftValue::String(Arc::new("".to_string())),
                DriftValue::String(Arc::new("body".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_http_fetch_post_with_body() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/submit"))
            .respond_with(ResponseTemplate::new(200).set_body_string("submitted"))
            .mount(&mock_server)
            .await;

        let url = format!("{}/submit", mock_server.uri());
        let result = call_native(
            &native_http_fetch(),
            vec![
                DriftValue::String(Arc::new(url)),
                DriftValue::String(Arc::new("POST".to_string())),
                DriftValue::String(Arc::new("{\"data\":true}".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("status"), Some(DriftValue::Number(200.0))));
            if let Some(DriftValue::String(body)) = map.get("body") {
                assert_eq!(body.as_str(), "submitted");
            } else {
                panic!("expected body string");
            }
        } else {
            panic!("expected object");
        }
    }
}
