//! A locked `drift acp` waits, starts once it is unlocked, and sends the real key.
#![cfg(all(unix, feature = "vault"))]

use drift_vault::{Vault, unlock};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const PASS: &str = "correct horse battery";
const LIMIT: Duration = Duration::from_secs(60);

struct Drift(Child);

impl Drop for Drift {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(home: &Path) -> (Drift, mpsc::Receiver<serde_json::Value>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .arg("acp")
        .env("HOME", home)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let out = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in out.lines().map_while(Result::ok) {
            if let Ok(message) = serde_json::from_str(&line) {
                let _ = tx.send(message);
            }
        }
    });
    (Drift(child), rx)
}

fn send(drift: &mut Drift, id: u32, method: &str, params: serde_json::Value) {
    let line = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    writeln!(drift.0.stdin.as_mut().unwrap(), "{line}").unwrap();
}

fn answer(rx: &mpsc::Receiver<serde_json::Value>, id: u32) -> serde_json::Value {
    loop {
        let message = rx.recv_timeout(LIMIT).expect("an answer");
        if message["id"] == id && message.get("method").is_none() {
            return message;
        }
    }
}

fn write_config(home: &Path, port: u16) {
    std::fs::create_dir_all(home.join(".drift")).unwrap();
    let config = format!(
        "default_provider: p\nproviders:\n  p:  # mine\n    type: openai-compatible\n    \
         model: m\n    base_url: http://127.0.0.1:{port}/v1\n    api_key: sk-real-key\n"
    );
    std::fs::write(home.join(".drift/config.yaml"), config).unwrap();
}

#[test]
fn a_locked_process_waits_then_converts_the_config_and_uses_the_key() {
    let home = tempfile::tempdir().unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    write_config(home.path(), server.local_addr().unwrap().port());
    let dir = home.path().join(".drift");
    Vault::create(&dir.join("vault.json"), PASS).unwrap();

    let (mut drift, rx) = start(home.path());
    send(&mut drift, 1, "initialize", serde_json::json!({"protocolVersion": 1}));
    let socket = (0..600)
        .find_map(|_| {
            std::thread::sleep(Duration::from_millis(100));
            unlock::waiting(&dir.join("unlock")).pop()
        })
        .expect("it waits")
        .1;
    assert!(rx.try_recv().is_err(), "nothing is served while locked");
    unlock::send(&socket, PASS).unwrap();
    assert!(answer(&rx, 1).get("result").is_some());

    let config = std::fs::read_to_string(dir.join("config.yaml")).unwrap();
    assert!(config.contains("api_key: vault:providers/p") && config.contains("# mine"));
    assert!(!config.contains("sk-real-key"));

    let new = serde_json::json!({"cwd": home.path(), "mcpServers": []});
    send(&mut drift, 2, "session/new", new);
    let session = answer(&rx, 2)["result"]["sessionId"].clone();
    let prompt = serde_json::json!({
        "sessionId": session, "prompt": [{"type": "text", "text": "hi"}]
    });
    send(&mut drift, 3, "session/prompt", prompt);
    let (tx, request) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = server.accept().unwrap();
        let mut head = [0u8; 4096];
        let n = stream.read(&mut head).unwrap();
        let _ = tx.send(String::from_utf8_lossy(&head[..n]).into_owned());
    });
    let request = request.recv_timeout(LIMIT).expect("a model request");
    assert!(request.contains("Bearer sk-real-key"), "the key is resolved");
}

#[test]
fn without_a_vault_nothing_changes() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), 9);
    let before = std::fs::read_to_string(home.path().join(".drift/config.yaml")).unwrap();
    let (mut drift, rx) = start(home.path());
    send(&mut drift, 1, "initialize", serde_json::json!({"protocolVersion": 1}));
    assert!(answer(&rx, 1).get("result").is_some());
    let after = std::fs::read_to_string(home.path().join(".drift/config.yaml")).unwrap();
    assert_eq!(before, after);
    assert!(!home.path().join(".drift/vault.json").exists());
    assert!(!home.path().join(".drift/unlock").exists());
}

#[test]
fn a_waiting_process_ends_with_its_client() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), 9);
    Vault::create(&home.path().join(".drift/vault.json"), PASS).unwrap();
    let (mut drift, _rx) = start(home.path());
    drop(drift.0.stdin.take());
    let ended = (0..300).any(|_| {
        std::thread::sleep(Duration::from_millis(100));
        drift.0.try_wait().unwrap().is_some()
    });
    assert!(ended);
}
