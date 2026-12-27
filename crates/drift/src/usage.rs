use std::error::Error;

use clap::Parser;
use drift_provider::usage::{UsageRegistry, UsageSnapshot};
use serde::Serialize;

#[derive(Debug, Parser)]
pub(crate) struct UsageArgs {
    /// Named provider from config.yaml; defaults to the configured default provider.
    #[arg(short, long, conflicts_with = "all")]
    provider: Option<String>,
    /// Query every configured provider, retaining per-provider errors.
    #[arg(long)]
    all: bool,
    /// Print structured JSON instead of a table.
    #[arg(long)]
    json: bool,
}

#[derive(Serialize)]
struct Entry {
    provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<UsageSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub(crate) async fn run(args: UsageArgs) -> Result<(), Box<dyn Error>> {
    let config = crate::vault::load_config(crate::vault::NoTerminal::Fail)?;
    let names = if args.all {
        let mut names: Vec<String> = config.providers.keys().cloned().collect();
        names.sort();
        names
    } else {
        vec![config.resolve_provider(args.provider.as_deref())]
    };
    if names.is_empty() {
        return Err("no providers configured".into());
    }
    let registry = UsageRegistry::default();
    let mut entries = Vec::new();
    for name in names {
        let result =
            match config.build_provider_config_for_named_provider(&name, None, None, None, &[]) {
                Ok(provider) => registry.query(&name, &provider).await.map_err(|e| e.to_string()),
                Err(_) => Err("could not resolve provider configuration".into()),
            };
        let entry = match result {
            Ok(usage) => Entry { provider: name, usage: Some(usage), error: None },
            Err(error) => Entry { provider: name, usage: None, error: Some(error) },
        };
        entries.push(entry);
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
    } else {
        for entry in &entries {
            println!("{}", render(entry));
        }
    }
    if entries.iter().any(|e| e.error.is_some()) {
        return Err("one or more usage queries failed; see the per-provider results above".into());
    }
    Ok(())
}

fn render(entry: &Entry) -> String {
    let Some(usage) = &entry.usage else {
        return format!("{}: {}", entry.provider, entry.error.as_deref().unwrap_or("unavailable"));
    };
    let plan = usage.plan.as_deref().map(|p| format!(" ({p})")).unwrap_or_default();
    let windows = usage
        .windows
        .iter()
        .map(|w| {
            let reset = format_reset_in(w.resets_at.as_deref(), &chrono::Local);
            format!("  {}: {:.1}% used; resets {reset}", w.name, w.used_percent)
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("{}{plan}\n{windows}", entry.provider)
}

fn format_reset_in<T: chrono::TimeZone>(timestamp: Option<&str>, zone: &T) -> String
where
    T::Offset: std::fmt::Display,
{
    let Some(timestamp) = timestamp else { return "unknown".into() };
    match chrono::DateTime::parse_from_rfc3339(timestamp) {
        Ok(time) => time.with_timezone(zone).format("%Y-%m-%d %H:%M:%S %:z").to_string(),
        Err(_) => timestamp.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_explicit_and_provider_conflicts_with_all() {
        assert!(UsageArgs::try_parse_from(["usage", "--all", "-p", "x"]).is_err());
        let args = UsageArgs::try_parse_from(["usage", "-p", "work", "--json"]).unwrap();
        assert_eq!(args.provider.as_deref(), Some("work"));
        assert!(args.json);
    }

    #[test]
    fn reset_time_converts_the_instant_and_shows_the_offset() {
        let zone = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
        assert_eq!(
            format_reset_in(Some("2026-10-18T01:00:00.129330+00:00"), &zone),
            "2026-10-18 09:00:00 +08:00"
        );
        let zone = chrono::FixedOffset::west_opt(7 * 3600).unwrap();
        assert_eq!(
            format_reset_in(Some("2026-10-18T01:00:00Z"), &zone),
            "2026-10-17 18:00:00 -07:00"
        );
    }

    #[test]
    fn missing_and_invalid_reset_times_are_not_invented() {
        assert_eq!(format_reset_in(None, &chrono::Utc), "unknown");
        assert_eq!(format_reset_in(Some("invalid"), &chrono::Utc), "invalid");
    }

    #[test]
    fn human_output_uses_local_time_but_json_preserves_the_original() {
        let timestamp = "2026-10-18T01:00:00Z";
        let entry = Entry {
            provider: "work".into(),
            error: None,
            usage: Some(UsageSnapshot {
                provider: "work".into(),
                plan: None,
                credits: None,
                windows: vec![drift_provider::usage::UsageWindow {
                    name: "weekly".into(),
                    used_percent: 20.0,
                    window_seconds: None,
                    resets_at: Some(timestamp.into()),
                }],
            }),
        };
        let expected = format_reset_in(Some(timestamp), &chrono::Local);
        assert!(render(&entry).contains(&format!("resets {expected}")));
        assert_eq!(
            serde_json::to_value(&entry).unwrap()["usage"]["windows"][0]["resets_at"],
            timestamp
        );
    }

    #[test]
    fn errors_are_shown_without_inventing_a_quota() {
        let entry =
            Entry { provider: "work".into(), usage: None, error: Some("unsupported".into()) };
        assert_eq!(render(&entry), "work: unsupported");
        let json = serde_json::to_value(entry).unwrap();
        assert!(json.get("usage").is_none());
    }
}
