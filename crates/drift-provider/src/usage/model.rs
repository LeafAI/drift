use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Serialize)]
pub struct UsageSnapshot {
    pub provider: String,
    pub plan: Option<String>,
    pub windows: Vec<UsageWindow>,
    pub credits: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageWindow {
    pub name: String,
    pub used_percent: f64,
    pub window_seconds: Option<u64>,
    pub resets_at: Option<String>,
}

fn percentage(value: &Value) -> Result<f64, String> {
    value
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .ok_or_else(|| "invalid utilization".into())
}

fn snapshot(
    provider: &str,
    plan: Option<String>,
    windows: Vec<UsageWindow>,
    credits: Option<Value>,
) -> Result<UsageSnapshot, String> {
    if windows.is_empty() {
        return Err("no recognized usage windows".into());
    }
    Ok(UsageSnapshot { provider: provider.into(), plan, windows, credits })
}

pub(super) fn parse_claude(provider: &str, value: Value) -> Result<UsageSnapshot, String> {
    let object = value.as_object().ok_or("expected object")?;
    let windows = object
        .iter()
        .filter(|(key, v)| {
            matches!(
                key.as_str(),
                "five_hour"
                    | "seven_day"
                    | "seven_day_oauth_apps"
                    | "seven_day_opus"
                    | "seven_day_sonnet"
                    | "seven_day_cowork"
                    | "seven_day_omelette"
            ) && !v.is_null()
        })
        .map(|(key, v)| {
            Ok(UsageWindow {
                name: key.clone(),
                used_percent: percentage(&v["utilization"])?,
                window_seconds: Some(if key == "five_hour" { 5 * 3600 } else { 7 * 86400 }),
                resets_at: v["resets_at"].as_str().map(str::to_string),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    snapshot(provider, None, windows, None)
}

fn chatgpt_windows(prefix: &str, limits: &Value) -> Result<Vec<UsageWindow>, String> {
    ["primary_window", "secondary_window"]
        .iter()
        .filter_map(|name| {
            let window = limits.get(*name).filter(|v| !v.is_null())?;
            Some((|| {
                let resets_at = match window.get("reset_at") {
                    Some(v) if !v.is_null() => {
                        let timestamp = v.as_i64().ok_or("invalid reset timestamp")?;
                        Some(
                            chrono::DateTime::from_timestamp(timestamp, 0)
                                .ok_or("invalid reset timestamp")?
                                .to_rfc3339(),
                        )
                    }
                    _ => None,
                };
                Ok(UsageWindow {
                    name: format!("{prefix}/{name}"),
                    used_percent: percentage(&window["used_percent"])?,
                    window_seconds: window["limit_window_seconds"].as_u64(),
                    resets_at,
                })
            })())
        })
        .collect()
}

pub(super) fn parse_chatgpt(provider: &str, value: Value) -> Result<UsageSnapshot, String> {
    let mut windows = chatgpt_windows("codex", &value["rate_limit"])?;
    if let Some(additional) = value["additional_rate_limits"].as_array() {
        for entry in additional {
            let name =
                entry["limit_name"].as_str().or(entry["limit_id"].as_str()).unwrap_or("additional");
            windows.extend(chatgpt_windows(name, &entry["rate_limit"])?);
        }
    }
    let credits = value.get("credits").filter(|v| v.is_object()).map(|v| {
        // Only known quota fields; never serialize an arbitrary upstream object.
        serde_json::json!({"has_credits": v.get("has_credits").and_then(Value::as_bool),
            "unlimited": v.get("unlimited").and_then(Value::as_bool),
            "balance": v.get("balance").and_then(Value::as_str)})
    });
    snapshot(provider, value["plan_type"].as_str().map(str::to_string), windows, credits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_windows_preserve_usage_resets_and_scope() {
        let result = parse_claude(
            "work",
            json!({"five_hour":{"utilization":42.5,"resets_at":"2026-10-12T12:00:00Z"},
            "seven_day":null,"seven_day_sonnet":{"utilization":13}}),
        )
        .unwrap();
        assert_eq!(result.windows.len(), 2);
        assert_eq!(result.windows[0].used_percent, 42.5);
        assert_eq!(result.windows[0].window_seconds, Some(18000));
        assert_eq!(result.windows[1].name, "seven_day_sonnet");
    }

    #[test]
    fn claude_weekly_breakdown_is_not_a_quota_window() {
        let result = parse_claude(
            "sonnet55p",
            json!({
                "five_hour": {"utilization": 3},
                "seven_day": {"utilization": 20},
                "seven_day_breakdown": {"as_of": "2026-10-14", "rows": []}
            }),
        )
        .unwrap();
        assert_eq!(result.windows.len(), 2);
        assert!(result.windows.iter().all(|w| w.name != "seven_day_breakdown"));
    }

    #[test]
    fn chatgpt_keeps_multiple_windows_and_additional_limits() {
        let result = parse_chatgpt("pro", json!({"plan_type":"pro","rate_limit":{
            "primary_window":{"used_percent":90,"limit_window_seconds":18000,"reset_at":1800000000}},
            "additional_rate_limits":[{"limit_name":"other","rate_limit":{"secondary_window":{"used_percent":5}}}],
            "credits":{"has_credits":true,"secret":"NEVER-OUTPUT"}})).unwrap();
        assert_eq!(result.windows.len(), 2);
        assert_eq!(result.plan.as_deref(), Some("pro"));
        assert!(result.windows[0].resets_at.is_some());
        assert!(!serde_json::to_string(&result).unwrap().contains("NEVER-OUTPUT"));
    }

    #[test]
    fn unrecognized_or_invalid_data_is_not_reported_as_zero_usage() {
        for v in [
            json!({}),
            json!(null),
            json!({"five_hour":{"utilization":-1}}),
            json!({"five_hour":{"utilization":"50"}}),
        ] {
            assert!(parse_claude("x", v).is_err());
        }
        assert!(
            parse_chatgpt("x", json!({"rate_limit":{"primary_window":{"used_percent":null}}}))
                .is_err()
        );
    }
}
