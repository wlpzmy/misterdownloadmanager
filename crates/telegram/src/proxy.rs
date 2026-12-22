//! Proxy support for the Telegram module. SOCKS5 is handled natively by grammers; an HTTP
//! proxy is spoken through a local loopback SOCKS5-to-HTTP-CONNECT bridge, so the downloader
//! still receives one SOCKS5 URL and its core code stays untouched. Credentials never appear
//! in Debug output or errors.

use std::fmt;
use std::net::TcpListener as StdTcpListener;

use base64::Engine as _;
use percent_encoding::percent_decode_str;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle;
use tokio::task::{JoinHandle, JoinSet};
use url::Url;

/// A proxy address parsed from settings. `Debug` names only the scheme and endpoint.
#[derive(Clone, PartialEq, Eq)]
pub enum ProxySpec {
    Socks5(String),
    Http {
        host: String,
        port: u16,
        username: String,
        password: String,
    },
}

impl fmt::Debug for ProxySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProxySpec::Socks5(url) => {
                let endpoint = Url::parse(url)
                    .ok()
                    .and_then(|u| {
                        let host = u.host_str()?.to_owned();
                        let port = u.port_or_known_default()?;
                        Some(format!("{host}:{port}"))
                    })
                    .unwrap_or_else(|| "<invalid>".into());
                write!(f, "Socks5({endpoint})")
            }
            ProxySpec::Http { host, port, .. } => write!(f, "Http({host}:{port})"),
        }
    }
}

impl ProxySpec {
    /// Parses a manual proxy URL. Only SOCKS5 and plain HTTP CONNECT are supported for
    /// Telegram; login and password may carry percent-encoded characters.
    pub fn parse(url: &str) -> Result<Self, String> {
        let url = url.trim();
        if url.is_empty() {
            return Err("Proxy address is empty.".into());
        }
        let mut parsed = Url::parse(url).map_err(|_| "Proxy address is not a valid URL.".to_string())?;
        let scheme = parsed.scheme().to_ascii_lowercase();
        let Some(host) = parsed.host_str().map(str::to_owned).filter(|h| !h.is_empty()) else {
            return Err("Proxy host is missing.".into());
        };
        let port = parsed
            .port_or_known_default()
            .filter(|p| *p > 0)
            .ok_or_else(|| "Proxy port is missing.".to_string())?;
        let decode = |raw: &str| percent_decode_str(raw).decode_utf8_lossy().into_owned();
        let username = decode(parsed.username());
        let password = parsed.password().map(decode).unwrap_or_default();
        match scheme.as_str() {
            "http" => Ok(ProxySpec::Http {
                host,
                port,
                username,
                password,
            }),
            "socks5" | "socks5h" => {
                if scheme != "socks5" {
                    parsed.set_scheme("socks5").map_err(|_| "SOCKS5 proxy URL is invalid.".to_string())?;
                }
                Ok(ProxySpec::Socks5(parsed.to_string()))
            }
            "https" => Err("HTTPS proxy is not supported for Telegram; use HTTP or SOCKS5.".into()),
            "socks4" | "socks4a" => {
                Err("SOCKS4 proxy is not supported for Telegram; use HTTP or SOCKS5.".into())
            }
            other => Err(format!("Unsupported proxy type: {other}. Use HTTP or SOCKS5.")),
        }
    }
}

/// A running loopback bridge. Dropping it closes the listener and its connections.
pub struct HttpConnectBridge {
    url: String,
    task: JoinHandle<()>,
}

impl HttpConnectBridge {
    pub fn local_url(&self) -> &str {
        &self.url
    }
}

impl Drop for HttpConnectBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The URL to hand grammers (a local `socks5://` URL for HTTP proxies) and the bridge that
/// must stay alive as long as the connection lives.
pub struct PreparedProxy {
    pub url: Option<String>,
    bridge: Option<HttpConnectBridge>,
}

impl PreparedProxy {
    pub fn none() -> Self {
        Self {
            url: None,
            bridge: None,
        }
    }
}

impl fmt::Debug for PreparedProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedProxy")
            .field("url", &self.url.as_deref().map(redact_url))
            .field("bridge", &self.bridge.is_some())
            .finish()
    }
}

fn redact_url(url: &str) -> String {
    match Url::parse(url) {
        Ok(u) => {
            let host = u.host_str().unwrap_or("<invalid>");
            format!("{}://{}:{}", u.scheme(), host, u.port_or_known_default().unwrap_or(0))
        }
        Err(_) => "<invalid proxy URL>".into(),
    }
}

/// Makes a proxy URL usable by grammers. HTTP proxies get a local SOCKS5 bridge that opens an
/// HTTP CONNECT tunnel (with Basic proxy authentication when a login is present).
pub fn prepare_proxy(
    proxy_url: Option<String>,
    rt: &Handle,
) -> Result<PreparedProxy, String> {
    let Some(raw) = proxy_url.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) else {
        return Ok(PreparedProxy::none());
    };
    match ProxySpec::parse(&raw)? {
        ProxySpec::Socks5(url) => Ok(PreparedProxy {
            url: Some(url),
            bridge: None,
        }),
        ProxySpec::Http {
            host,
            port,
            username,
            password,
        } => {
            let bridge = start_http_bridge(&host, port, &username, &password, rt)?;
            let url = bridge.local_url().to_owned();
            Ok(PreparedProxy {
                url: Some(url),
                bridge: Some(bridge),
            })
        }
    }
}

fn start_http_bridge(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    rt: &Handle,
) -> Result<HttpConnectBridge, String> {
    let listener = StdTcpListener::bind(("127.0.0.1", 0))
        .map_err(|_| "Could not open a local proxy bridge port.".to_string())?;
    let local_port = listener
        .local_addr()
        .map_err(|_| "Could not read the local proxy bridge port.".to_string())?
        .port();
    listener
        .set_nonblocking(true)
        .map_err(|_| "Could not configure the local proxy bridge.".to_string())?;
    let upstream = UpstreamHttp {
        host: host.to_owned(),
        port,
        auth: (!username.is_empty()).then(|| {
            let pair = format!("{username}:{password}");
            base64::engine::general_purpose::STANDARD.encode(pair.as_bytes())
        }),
    };
    let task = rt.spawn(async move {
        let Ok(listener) = TcpListener::from_std(listener) else {
            return;
        };
        serve_bridge(listener, upstream).await;
    });
    Ok(HttpConnectBridge {
        url: format!("socks5://127.0.0.1:{local_port}"),
        task,
    })
}

#[derive(Clone)]
struct UpstreamHttp {
    host: String,
    port: u16,
    /// Base64 of `username:password`, only when a username was given.
    auth: Option<String>,
}

async fn serve_bridge(listener: TcpListener, upstream: UpstreamHttp) {
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let upstream = upstream.clone();
                        tasks.spawn(async move {
                            let _ = handle_client(stream, upstream).await;
                        });
                    }
                    Err(_) => break,
                }
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }
    tasks.abort_all();
}

fn socks_reply(code: u8) -> [u8; 10] {
    [5, code, 0, 1, 0, 0, 0, 0, 0, 0]
}

async fn handle_client(mut client: TcpStream, upstream: UpstreamHttp) -> std::io::Result<()> {
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await?;
    if head[0] != 5 {
        return Ok(());
    }
    let mut methods = vec![0u8; head[1] as usize];
    client.read_exact(&mut methods).await?;
    if !methods.contains(&0) {
        client.write_all(&[5, 0xff]).await?;
        return Ok(());
    }
    client.write_all(&[5, 0]).await?;

    let mut req = [0u8; 4];
    client.read_exact(&mut req).await?;
    if req[0] != 5 || req[1] != 1 {
        client.write_all(&socks_reply(7)).await?;
        return Ok(());
    }
    let host = match req[3] {
        1 => {
            let mut ip = [0u8; 4];
            client.read_exact(&mut ip).await?;
            std::net::Ipv4Addr::from(ip).to_string()
        }
        3 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut name = vec![0u8; len[0] as usize];
            client.read_exact(&mut name).await?;
            let Ok(name) = String::from_utf8(name) else {
                client.write_all(&socks_reply(8)).await?;
                return Ok(());
            };
            if name.is_empty()
                || name
                    .bytes()
                    .any(|b| b.is_ascii_control() || b == b' ' || b == b':')
            {
                client.write_all(&socks_reply(8)).await?;
                return Ok(());
            }
            name
        }
        4 => {
            let mut ip = [0u8; 16];
            client.read_exact(&mut ip).await?;
            format!("[{}]", std::net::Ipv6Addr::from(ip))
        }
        _ => {
            client.write_all(&socks_reply(8)).await?;
            return Ok(());
        }
    };
    let mut port = [0u8; 2];
    client.read_exact(&mut port).await?;
    let target_port = u16::from_be_bytes(port);
    if target_port == 0 {
        client.write_all(&socks_reply(1)).await?;
        return Ok(());
    }
    let authority = if host.starts_with('[') {
        format!("{host}:{target_port}")
    } else {
        format!("{host}:{target_port}")
    };

    let mut upstream_stream = match tokio::time::timeout(
        std::time::Duration::from_secs(20),
        TcpStream::connect((upstream.host.as_str(), upstream.port)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        _ => {
            let _ = client.write_all(&socks_reply(5)).await;
            return Ok(());
        }
    };

    let mut request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: keep-alive\r\n"
    );
    if let Some(auth) = &upstream.auth {
        request.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    request.push_str("\r\n");
    if upstream_stream.write_all(request.as_bytes()).await.is_err() {
        let _ = client.write_all(&socks_reply(5)).await;
        return Ok(());
    }

    let mut response = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if response.len() >= 16 * 1024 {
            let _ = client.write_all(&socks_reply(1)).await;
            return Ok(());
        }
        match tokio::time::timeout_at(deadline, upstream_stream.read_exact(&mut byte)).await {
            Ok(Ok(_)) => {
                response.push(byte[0]);
                if response.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            _ => {
                let _ = client.write_all(&socks_reply(5)).await;
                return Ok(());
            }
        }
    }
    let head = String::from_utf8_lossy(&response);
    let first = head.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let version = parts.next().unwrap_or("");
    let code = parts.next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    if !version.starts_with("HTTP/1.") || code != 200 {
        let reply = match code {
            407 => 2,
            403 => 2,
            _ => 5,
        };
        let _ = client.write_all(&socks_reply(reply)).await;
        return Ok(());
    }
    client.write_all(&socks_reply(0)).await?;
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream_stream).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_urls_are_classified_without_leaking_login() {
        let http = ProxySpec::parse("http://user:p%40ss@127.0.0.1:8080").unwrap();
        match &http {
            ProxySpec::Http {
                host,
                port,
                username,
                password,
            } => {
                assert_eq!(host, "127.0.0.1");
                assert_eq!(*port, 8080);
                assert_eq!(username, "user");
                assert_eq!(password, "p@ss");
            }
            _ => panic!("not http"),
        }
        let shown = format!("{http:?}");
        assert!(!shown.contains("p@ss"));
        assert!(!shown.contains("user"));
        let socks = ProxySpec::parse("socks5://u:p@127.0.0.1:1080").unwrap();
        match socks {
            ProxySpec::Socks5(url) => assert!(url.starts_with("socks5://")),
            _ => panic!("not socks5"),
        }
        let h = ProxySpec::parse("socks5h://127.0.0.1:1080").unwrap();
        assert!(matches!(h, ProxySpec::Socks5(ref u) if u.starts_with("socks5://")));
        assert!(ProxySpec::parse("https://127.0.0.1:443").is_err());
        assert!(ProxySpec::parse("socks4://127.0.0.1:1080").is_err());
        assert!(ProxySpec::parse("").is_err());
    }

    async fn socks_connect(proxy_port: u16, host: &str, port: u16) -> std::io::Result<TcpStream> {
        let mut s = TcpStream::connect(("127.0.0.1", proxy_port)).await?;
        s.write_all(&[5, 1, 0]).await?;
        let mut rep = [0u8; 2];
        s.read_exact(&mut rep).await?;
        assert_eq!(rep, [5, 0]);
        let mut req = vec![5, 1, 0, 3, host.len() as u8];
        req.extend_from_slice(host.as_bytes());
        req.extend_from_slice(&port.to_be_bytes());
        s.write_all(&req).await?;
        let mut r = [0u8; 10];
        s.read_exact(&mut r).await?;
        if r[1] != 0 {
            return Err(std::io::Error::other(format!("socks reply {}", r[1])));
        }
        Ok(s)
    }

    #[tokio::test]
    async fn http_connect_bridge_tunnels_with_basic_auth() {
        // A tiny echo target.
        let echo = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let echo_port = echo.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = echo.accept().await {
                let mut buf = [0u8; 32];
                if let Ok(n) = s.read(&mut buf).await {
                    let _ = s.write_all(&buf[..n]).await;
                }
            }
        });
        // A tiny HTTP CONNECT proxy that demands Basic dXNlcjpwYXNz (user:p@ss).
        let http = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let http_port = http.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = http.accept().await.unwrap();
            let mut req = Vec::new();
            let mut b = [0u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                s.read_exact(&mut b).await.unwrap();
                req.push(b[0]);
            }
            let text = String::from_utf8(req).unwrap();
            assert!(text.starts_with("CONNECT 127.0.0.1:"), "{text}");
            assert!(text.contains("Proxy-Authorization: Basic dXNlcjpwQHNz"), "{text}");
            let authority = text.split_whitespace().nth(1).unwrap();
            let mut up = TcpStream::connect(authority).await.unwrap();
            s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.unwrap();
            let _ = tokio::io::copy_bidirectional(&mut s, &mut up).await;
        });
        let prepared = prepare_proxy(
            Some(format!("http://user:p%40ss@127.0.0.1:{http_port}")),
            &Handle::current(),
        )
        .unwrap();
        let local = prepared.url.clone().unwrap();
        let local_port = Url::parse(&local).unwrap().port().unwrap();
        let mut client = socks_connect(local_port, "127.0.0.1", echo_port)
            .await
            .unwrap();
        client.write_all(b"hello-connect").await.unwrap();
        let mut got = [0u8; 13];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello-connect");
        drop(prepared);
    }

    #[tokio::test]
    async fn http_bridge_reports_auth_failure() {
        let http = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let http_port = http.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = http.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                .await;
        });
        let prepared = prepare_proxy(
            Some(format!("http://user:wrong@127.0.0.1:{http_port}")),
            &Handle::current(),
        )
        .unwrap();
        let local_port = Url::parse(prepared.url.as_deref().unwrap())
            .unwrap()
            .port()
            .unwrap();
        assert!(socks_connect(local_port, "127.0.0.1", 443).await.is_err());
    }
}
