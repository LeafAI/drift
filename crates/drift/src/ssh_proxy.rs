//! `web.forward.proxy`: the proxy that the SSH tunnel goes through.
//!
//! ssh knows proxies only as a command that connects for it. That command is this program
//! (`drift ssh-proxy`): `nc` is not everywhere, and where it is, its options differ.

use std::str::FromStr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use url::{Host, Url};

/// Where the command finds the proxy's address. Not an argument: it can hold a password.
pub(crate) const URL_VAR: &str = "DRIFT_SSH_PROXY";
const CONNECT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proxy {
    /// Connect directly, whatever the ssh configuration says.
    None,
    Url(Url),
}

impl FromStr for Proxy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        if s.trim() == "none" {
            return Ok(Self::None);
        }
        // The address is not repeated: it can hold a password.
        let url = Url::parse(s.trim()).map_err(|e| format!("not an address: {e}"))?;
        if !matches!(url.scheme(), "socks5" | "socks5h" | "http") || url.host_str().is_none() {
            return Err("use socks5://host:port, http://host:port or none".to_string());
        }
        Ok(Self::Url(url))
    }
}

impl Proxy {
    pub(crate) fn url(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Url(url) => Some(url.as_str()),
        }
    }

    /// The value of ssh's `ProxyCommand`.
    pub(crate) fn command(&self) -> String {
        if *self == Self::None {
            return "none".to_string();
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| "drift".into());
        // Linux says so of a program that was replaced, as by an upgrade: the new one is there.
        let exe = exe.to_string_lossy().trim_end_matches(" (deleted)").to_string();
        let exe = exe.replace('%', "%%").replace('\'', r"'\''");
        // No `exec`: ssh puts one in front itself.
        format!("'{exe}' ssh-proxy %h %p")
    }
}

#[derive(clap::Args, Debug)]
pub(crate) struct ProxyArgs {
    host: String,
    port: u16,
}

/// Connects standard input and output to the host, through the proxy.
pub(crate) async fn run(args: &ProxyArgs) -> Result<(), String> {
    let url = std::env::var(URL_VAR).map_err(|_| format!("{URL_VAR} is not set"))?;
    let Proxy::Url(url) = url.parse()? else { return Err("no proxy".to_string()) };
    let mut stream = tokio::time::timeout(CONNECT, connect(&url, &args.host, args.port))
        .await
        .map_err(|_| "the proxy did not answer in time".to_string())??;
    let (mut from, mut to) = stream.split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    tokio::select! {
        _ = tokio::io::copy(&mut stdin, &mut to) => Ok(()),
        got = tokio::io::copy(&mut from, &mut stdout) => match got {
            // Many proxies accept first and connect afterwards, so this is how a refusal looks.
            Ok(0) => Err(format!(
                "the proxy closed the connection before {}:{} answered: it is refused or cannot \
                 be reached from there",
                args.host, args.port
            )),
            _ => Ok(()),
        },
    }
}

async fn connect(proxy: &Url, host: &str, port: u16) -> Result<TcpStream, String> {
    let default = if proxy.scheme() == "http" { 80 } else { 1080 };
    let at = proxy.host_str().unwrap_or_default().trim_matches(['[', ']']);
    let mut stream = TcpStream::connect((at, proxy.port().unwrap_or(default)))
        .await
        .map_err(|e| format!("cannot connect to the proxy: {e}"))?;
    let _ = stream.set_nodelay(true);
    let decode = |s: &str| percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned();
    let login = (!proxy.username().is_empty())
        .then(|| (decode(proxy.username()), decode(proxy.password().unwrap_or_default())));
    let done = if proxy.scheme() == "http" {
        http(&mut stream, host, port, login).await
    } else {
        socks5(&mut stream, host, port, login).await
    };
    done.map_err(|e| format!("the proxy: {e}"))?;
    Ok(stream)
}

type Login = Option<(String, String)>;

async fn http(s: &mut TcpStream, host: &str, port: u16, login: Login) -> std::io::Result<()> {
    use base64::Engine;
    let to = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let mut head = format!("CONNECT {to} HTTP/1.1\r\nHost: {to}\r\n");
    if let Some((user, password)) = login {
        let both = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        head.push_str(&format!("Proxy-Authorization: Basic {both}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes()).await?;
    let mut answer = Vec::new();
    // Byte by byte: what follows the head is already the SSH server's.
    while !answer.ends_with(b"\r\n\r\n") {
        if answer.len() > 16 * 1024 {
            return Err(std::io::Error::other("its answer is too long"));
        }
        answer.push(s.read_u8().await?);
    }
    let answer = String::from_utf8_lossy(&answer);
    match answer.split_whitespace().nth(1) {
        Some("200") => Ok(()),
        status => Err(std::io::Error::other(format!("answered {}", status.unwrap_or("nonsense")))),
    }
}

async fn socks5(s: &mut TcpStream, host: &str, port: u16, login: Login) -> std::io::Result<()> {
    let fail = |why: String| Err(std::io::Error::other(why));
    s.write_all(&[5, 1, if login.is_some() { 2 } else { 0 }]).await?;
    let mut chosen = [0; 2];
    s.read_exact(&mut chosen).await?;
    match (chosen, login) {
        ([5, 0], _) => {}
        ([5, 2], Some((user, password))) if user.len() < 256 && password.len() < 256 => {
            let mut ask = vec![1, user.len() as u8];
            ask.extend(user.as_bytes());
            ask.push(password.len() as u8);
            ask.extend(password.as_bytes());
            s.write_all(&ask).await?;
            let mut answer = [0; 2];
            s.read_exact(&mut answer).await?;
            if answer[1] != 0 {
                return fail("refused the user name or password".into());
            }
        }
        _ => return fail("is not SOCKS5, or wants another way to log in".into()),
    }
    let mut ask = vec![5, 1, 0];
    match Host::parse(host).or_else(|_| Host::parse(&format!("[{host}]"))) {
        Ok(Host::Ipv4(ip)) => {
            ask.push(1);
            ask.extend(ip.octets());
        }
        Ok(Host::Ipv6(ip)) => {
            ask.push(4);
            ask.extend(ip.octets());
        }
        // The proxy looks the name up.
        _ if host.len() < 256 => {
            ask.extend([3, host.len() as u8]);
            ask.extend(host.as_bytes());
        }
        _ => return fail("the host name is too long".into()),
    }
    ask.extend(port.to_be_bytes());
    s.write_all(&ask).await?;
    let mut answer = [0; 4];
    s.read_exact(&mut answer).await?;
    let why = match answer[1] {
        0 => None,
        2 => Some("does not allow it"),
        3 | 4 => Some("cannot reach the host"),
        5 => Some("says the connection was refused"),
        6 => Some("says the host did not answer"),
        _ => Some("could not connect"),
    };
    if let Some(why) = why {
        return fail(why.into());
    }
    let rest = match answer[3] {
        1 => 4,
        4 => 16,
        3 => s.read_u8().await? as usize,
        _ => return fail("answered nonsense".into()),
    };
    s.read_exact(&mut vec![0; rest + 2]).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn only_proxies_that_are_spoken_are_taken_and_no_password_is_repeated() {
        assert_eq!("none".parse(), Ok(Proxy::None));
        for ok in ["socks5://127.0.0.1:1080", "socks5h://p", "http://u:p@proxy:3128"] {
            assert!(ok.parse::<Proxy>().is_ok(), "{ok}");
        }
        for bad in ["https://u:hunter2@p:1", "127.0.0.1:1080", "socks4://hunter2", ""] {
            assert!(!bad.parse::<Proxy>().unwrap_err().contains("hunter2"), "{bad}");
        }
    }

    /// What the proxy was sent, given what it answers, and what comes after the handshake.
    async fn talk(
        scheme: &str,
        host: &str,
        steps: Vec<(usize, Vec<u8>)>,
    ) -> (Vec<u8>, Result<String, String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("{scheme}@{}", listener.local_addr().unwrap()).parse().unwrap();
        let proxy = async {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut got = Vec::new();
            for (read, answer) in steps {
                let mut buf = vec![0; read];
                s.read_exact(&mut buf).await.unwrap();
                got.extend(buf);
                s.write_all(&answer).await.unwrap();
            }
            got
        };
        let client = async {
            let mut s = connect(&url, host, 22).await?;
            let mut said = String::new();
            s.read_to_string(&mut said).await.map_err(|e| e.to_string())?;
            Ok(said)
        };
        tokio::join!(proxy, client)
    }

    #[tokio::test]
    async fn socks5_logs_in_leaves_names_to_the_proxy_and_eats_none_of_the_answer() {
        let mut ok = vec![5, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        ok.extend(b"SSH-2.0-x");
        let steps = vec![(3, vec![5, 2]), (6, vec![1, 0]), (12, ok)];
        let (sent, got) = talk("socks5://u:p%40", "relay", steps).await;
        assert_eq!(got.unwrap(), "SSH-2.0-x");
        assert_eq!(sent, b"\x05\x01\x02\x01\x01u\x02p@\x05\x01\0\x03\x05relay\0\x16");
    }

    #[tokio::test]
    async fn a_refusal_is_said_as_one() {
        let steps = vec![(3, vec![5, 0]), (10, vec![5, 5, 0, 1])];
        let (_, got) = talk("socks5://", "10.0.0.1", steps).await;
        assert!(got.unwrap_err().contains("refused"));
    }

    #[tokio::test]
    async fn http_connect_eats_none_of_the_answer() {
        let ask = "CONNECT relay:22 HTTP/1.1\r\nHost: relay:22\r\nProxy-Authorization: Basic dTpw\r\n\r\n";
        let steps = vec![(ask.len(), b"HTTP/1.1 200 OK\r\n\r\nSSH-2.0-x".to_vec())];
        let (sent, got) = talk("http://u:p", "relay", steps).await;
        assert_eq!(got.unwrap(), "SSH-2.0-x");
        assert_eq!(String::from_utf8(sent).unwrap(), ask);
    }
}
