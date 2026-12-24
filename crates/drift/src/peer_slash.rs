//! Human-facing peer commands, sharing the model-facing ACP connection manager.
use drift_tools::UserPrompter;
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerCommand {
    List,
    Shared,
    Share {
        id: Option<String>,
        allow: bool,
    },
    Open {
        address: String,
        port: u16,
        auth: String,
        tls: Option<bool>,
        description: Option<String>,
        proxy: Option<String>,
    },
    Reopen(String),
    Close(String),
    Session {
        key: String,
        args: Value,
    },
    Enter {
        key: String,
        id: String,
    },
    Leave,
}

pub const USAGE: &str = "Usage: /peer list | /peer allowed | /peer allow [sid] | /peer deny [sid] | /peer open <address> <port> <auth> [--tls|--no-tls] [--description <label>] [--proxy <url>] | /peer open <key> | /peer close <key> | /peer <key> list [--active|--running] [--cwd <path>] | /peer <key> new <cwd> | /peer <key> <attach|detach|resume|load|enter|abort|cancel|close|delete> <sid> | /peer <key> send <sid> [--notify] <message> | /peer leave";

fn split_word(s: &str) -> (&str, &str) {
    let s = s.trim_start();
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    (&s[..end], s[end..].trim_start())
}

pub fn parse(args: &str) -> Result<PeerCommand, String> {
    let (first, rest) = split_word(args);
    let usage = || USAGE.to_string();
    match first {
        "" => Ok(PeerCommand::List),
        "list" if rest.is_empty() => Ok(PeerCommand::List),
        "allowed" if rest.is_empty() => Ok(PeerCommand::Shared),
        "allow" | "deny" => {
            let (id, extra) = split_word(rest);
            if !extra.is_empty() {
                return Err(usage());
            }
            Ok(PeerCommand::Share {
                id: (!id.is_empty()).then(|| id.to_string()),
                allow: first == "allow",
            })
        }
        "leave" if rest.is_empty() => Ok(PeerCommand::Leave),
        "open" => {
            let argv = crate::input_source::parse_argv(rest)?;
            match argv.as_slice() {
                [key] if is_key(key) => Ok(PeerCommand::Reopen(key.clone())),
                [address, port, auth, options @ ..] => {
                    let port = port.parse::<u16>().ok().filter(|n| *n > 0).ok_or_else(usage)?;
                    if crate::agent_peers::PeerAuth::parse(auth).is_none() {
                        return Err(usage());
                    }
                    let mut tls = None;
                    let mut description = None;
                    let mut proxy = None;
                    let mut opts = options.iter();
                    while let Some(opt) = opts.next() {
                        match opt.as_str() {
                            "--tls" if tls.is_none() => tls = Some(true),
                            "--no-tls" if tls.is_none() => tls = Some(false),
                            "--description" if description.is_none() => {
                                description = Some(opts.next().ok_or_else(usage)?.clone())
                            }
                            "--proxy" if proxy.is_none() => {
                                proxy = Some(opts.next().ok_or_else(usage)?.clone())
                            }
                            _ => return Err(usage()),
                        }
                    }
                    Ok(PeerCommand::Open {
                        address: address.clone(),
                        port,
                        auth: auth.clone(),
                        tls,
                        description,
                        proxy,
                    })
                }
                _ => Err(usage()),
            }
        }
        "close" if is_key(rest) => Ok(PeerCommand::Close(rest.to_string())),
        key if is_key(key) => {
            let (action, tail) = split_word(rest);
            let mut args = json!({"agent_key":key});
            match action {
                "" | "list" => {
                    args["action"] = json!("list");
                    let argv = crate::input_source::parse_argv(tail)?;
                    let mut opts = argv.iter();
                    while let Some(opt) = opts.next() {
                        match opt.as_str() {
                            "--active" | "--running" if args.get("state").is_none() => {
                                args["state"] = json!(opt.trim_start_matches("--"));
                            }
                            "--cwd" if args.get("cwd").is_none() => {
                                args["cwd"] = json!(opts.next().ok_or_else(usage)?);
                            }
                            _ => return Err(usage()),
                        }
                    }
                }
                "new" => {
                    let argv = crate::input_source::parse_argv(tail)?;
                    if argv.len() != 1 || argv[0].is_empty() {
                        return Err(usage());
                    }
                    args["action"] = json!("new");
                    args["cwd"] = json!(argv[0]);
                }
                "send" => {
                    let (id, message) = split_word(tail);
                    let (flag, remaining) = split_word(message);
                    let message = if flag == "--notify" {
                        args["notify"] = json!(true);
                        remaining
                    } else {
                        message
                    };
                    if id.is_empty() || message.trim().is_empty() {
                        return Err(usage());
                    }
                    args["action"] = json!("prompt");
                    args["session_id"] = json!(id);
                    args["prompt"] = json!(message);
                }
                "attach" | "detach" | "resume" | "load" | "enter" | "abort" | "cancel"
                | "close" | "delete" => {
                    let (id, extra) = split_word(tail);
                    if id.is_empty() || !extra.is_empty() {
                        return Err(usage());
                    }
                    if action == "enter" {
                        return Ok(PeerCommand::Enter { key: key.to_string(), id: id.to_string() });
                    }
                    args["action"] = json!(if action == "abort" { "cancel" } else { action });
                    args["session_id"] = json!(id);
                }
                _ => return Err(usage()),
            }
            Ok(PeerCommand::Session { key: key.to_string(), args })
        }
        _ => Err(usage()),
    }
}

fn is_key(key: &str) -> bool {
    key.strip_prefix('a').is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
}

/// Only a direct local user may change sharing for their own sessions.
pub async fn execute_local(
    state: &crate::acp_server::ServerState,
    local_session: &str,
    owner: Option<&str>,
    command: PeerCommand,
    prompter: Option<&dyn UserPrompter>,
) -> Result<Value, String> {
    match command {
        PeerCommand::Shared => Ok(json!({"allowed":state.connections.shared_sessions(owner)})),
        PeerCommand::Share { id, allow } => {
            let id = id.as_deref().unwrap_or(local_session);
            let already_shared = state.connections.shared_sessions(owner).iter().any(|s| s == id);
            let active =
                state.session_manager.session_exists(&drift_core::SessionId(id.to_string())).await;
            if !(if allow {
                active && state.connections.may_share(id, owner)
            } else {
                already_shared || (active && state.connections.may_share(id, owner))
            }) {
                return Err("local session not found or not accessible".into());
            }
            let revoked = state.connections.share_session(id, owner, allow).await;
            Ok(json!({"session_id":id,"shared":allow,"revoked_connections":revoked}))
        }
        cmd => execute(local_session, cmd, prompter).await,
    }
}

pub async fn execute(
    local_session: &str,
    command: PeerCommand,
    prompter: Option<&dyn UserPrompter>,
) -> Result<Value, String> {
    use crate::agent_conn as conn;
    match command {
        PeerCommand::List => conn::list_peers().await,
        PeerCommand::Shared | PeerCommand::Share { .. } => Err("Sharing requires local session context".into()),
        PeerCommand::Open { address, port, auth, tls, description, proxy } => {
            let auth = crate::agent_peers::PeerAuth::parse(&auth).ok_or("invalid auth")?;
            conn::open_peer(local_session, crate::agent_peers::PeerDraft { address, port, auth, tls, description, proxy }, prompter).await
        }
        PeerCommand::Reopen(key) => conn::reopen_peer(local_session, &key, prompter).await,
        PeerCommand::Close(key) => conn::close_peer(&key).await,
        PeerCommand::Session { key, mut args } => {
            if args["action"] == "delete" {
                let Some(prompter) = prompter else { return Err("deletion requires interactive confirmation".into()) };
                let question = format!("Permanently delete session {} on {key}? This cannot be undone.", args["session_id"]);
                let options = vec!["Cancel".to_string(), "Delete".to_string()];
                let answer = prompter.ask_question(&question, &options).await;
                if !answer.is_some_and(|a| a.label == "Delete") { return Err("deletion cancelled".into()); }
            }
            // A human-facing list follows all pages, preserving the requested filter.
            if args["action"] == "list" {
                let mut value = conn::talk(&args).await?;
                let mut seen = std::collections::HashSet::new();
                while let Some(cursor) = value.get("next_cursor").and_then(Value::as_str).map(str::to_string) {
                    if !seen.insert(cursor.clone()) { return Err("peer repeated a session list cursor".into()); }
                    args["cursor"] = json!(cursor);
                    let next = conn::talk(&args).await?;
                    if let Some(rows) = next["sessions"].as_array() {
                        value["sessions"].as_array_mut().ok_or("invalid session list")?.extend(rows.iter().cloned());
                    }
                    value.as_object_mut().unwrap().remove("next_cursor");
                    if let Some(cursor) = next.get("next_cursor") { value["next_cursor"] = cursor.clone(); }
                }
                Ok(value)
            } else { conn::talk(&args).await }
        }
        PeerCommand::Enter { .. } | PeerCommand::Leave => Err("Interactive peer mode is available only in terminal chat; use /peer <key> send <sid> [--notify] <message> in ACP clients.".into()),
    }
}

pub fn render(result: Result<Value, String>, structured: bool) -> String {
    let value = match result {
        Ok(v) => v,
        Err(e) => return format!("Peer error: {e}"),
    };
    if structured {
        return serde_json::to_string(&value).unwrap_or_default();
    }
    if let Some(ids) = value["allowed"].as_array() {
        if ids.is_empty() {
            return "No local sessions are shared with peer clients.".into();
        }
        return format!(
            "Shared local sessions:\n{}",
            ids.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")
        );
    }
    if let Some(shared) = value["shared"].as_bool() {
        let id = field(&value, "session_id");
        return if shared {
            format!("Session {id} allowed for peer access.")
        } else {
            format!(
                "Session {id} denied; {} peer connection(s) detached.",
                value["revoked_connections"]
            )
        };
    }
    if let Some(peers) = value["peers"].as_array() {
        if peers.is_empty() {
            return "No remembered peers. Use /peer open <address> <port> <auth>.".into();
        }
        let mut out = String::from(
            "PEER   STATE          ADDRESS                     AUTH       DESCRIPTION",
        );
        for p in peers {
            out.push_str(&format!(
                "\n{:<6} {:<14} {:<27} {:<10} {}",
                field(p, "agent_key"),
                if p["connected"] == true { "Connected" } else { "Disconnected" },
                format!("{}:{}", field(p, "address"), p["port"]),
                field(p, "auth"),
                field(p, "description")
            ));
        }
        return clean_terminal(&out);
    }
    if let Some(sessions) = value["sessions"].as_array() {
        if sessions.is_empty() {
            return "No matching remote sessions.".into();
        }
        let mut out = String::from("SESSION ID             STATE       CONNECTIONS  TITLE");
        for s in sessions {
            let m = &s["_meta"];
            let state = if m["running"] == true {
                "Running"
            } else if m["active"] == true {
                "Idle"
            } else if m["active"] == false {
                "Closed"
            } else {
                "Unknown"
            };
            out.push_str(&format!(
                "\n{:<22} {:<11} {:<12} {}",
                field(s, "sessionId"),
                state,
                m["connectionCount"].as_u64().map(|v| v.to_string()).unwrap_or("-".into()),
                field(s, "title")
            ));
        }
        return clean_terminal(&out);
    }
    if let Some(text) = value["text"].as_str() {
        return clean_terminal(text);
    }
    if value["action"] == "load" {
        let history = value["result"]["history"].as_str().unwrap_or("");
        if history.is_empty() {
            return "Session loaded. No text history was returned (the peer may replay after its response).".into();
        }
        return clean_terminal(history);
    }
    serde_json::to_string_pretty(&value).unwrap_or_default()
}

fn clean_terminal(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect()
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("-")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn share_commands_default_to_current_session() {
        assert_eq!(parse("allow").unwrap(), PeerCommand::Share { id: None, allow: true });
        assert_eq!(
            parse("deny 123").unwrap(),
            PeerCommand::Share { id: Some("123".into()), allow: false }
        );
        assert_eq!(parse("allowed").unwrap(), PeerCommand::Shared);
        assert!(parse("allow a b").is_err());
    }

    #[test]
    fn aliases_and_filters() {
        assert_eq!(parse("").unwrap(), parse("list").unwrap());
        assert_eq!(parse("a1").unwrap(), parse("a1 list").unwrap());
        let PeerCommand::Session { args, .. } =
            parse("a1 list --running --cwd '/remote/a b'").unwrap()
        else {
            panic!()
        };
        assert_eq!(
            args,
            json!({"agent_key":"a1","action":"list","state":"running","cwd":"/remote/a b"})
        );
        assert!(parse("a1 list --active --running").is_err());
    }
    #[test]
    fn open_reconnect_and_messages() {
        assert_eq!(parse("open a1").unwrap(), PeerCommand::Reopen("a1".into()));
        let PeerCommand::Open { tls, description, proxy, .. } =
            parse("open remote.test 443 github --tls --description 'test peer' --proxy http://127.0.0.1:1080").unwrap()
        else {
            panic!()
        };
        assert_eq!(tls, Some(true));
        assert_eq!(description.as_deref(), Some("test peer"));
        assert_eq!(proxy.as_deref(), Some("http://127.0.0.1:1080"));
        let PeerCommand::Session { args, .. } =
            parse("a1 send sid don't touch this\nsecond line").unwrap()
        else {
            panic!()
        };
        assert_eq!(args["prompt"], "don't touch this\nsecond line");
        assert!(parse("a1 send sid").is_err());
        assert!(parse("a1 delete sid extra").is_err());
        assert!(parse("open remote 0 github").is_err());
    }
    #[test]
    fn notify_send_and_abort_are_parsed() {
        let PeerCommand::Session { args, .. } = parse("a1 send sid --notify hello world").unwrap()
        else {
            panic!()
        };
        assert_eq!(args["notify"], true);
        assert_eq!(args["prompt"], "hello world");
        let PeerCommand::Session { args, .. } = parse("a1 abort sid").unwrap() else { panic!() };
        assert_eq!(args["action"], "cancel");
    }

    #[test]
    fn all_session_actions_parse() {
        for action in ["attach", "detach", "resume", "load", "cancel", "close", "delete"] {
            assert!(matches!(parse(&format!("a1 {action} sid")), Ok(PeerCommand::Session { .. })));
        }
        assert!(matches!(parse("a1 enter sid"), Ok(PeerCommand::Enter { .. })));
        assert!(matches!(parse("a1 new '/remote path'"), Ok(PeerCommand::Session { .. })));
        assert!(parse("a1 enter").is_err());
    }
}
