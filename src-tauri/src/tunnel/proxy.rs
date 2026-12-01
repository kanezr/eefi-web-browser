use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine};
use tauri::{Webview, Wry};
use tokio::{
    io::{copy_bidirectional, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::timeout,
};
use url::Url;
use zeroize::{Zeroize, Zeroizing};

use super::backend::TunnelBackend;

const MAX_REQUEST_HEADER_BYTES: usize = 16 * 1024;
const MAX_PROXY_CONNECTIONS: usize = 128;
const REQUEST_HEADER_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub(crate) struct ProxyCredentials {
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}

impl ProxyCredentials {
    fn generate() -> io::Result<Self> {
        let mut secret = Zeroizing::new([0_u8; 32]);
        getrandom::fill(secret.as_mut()).map_err(|error| {
            io::Error::other(format!("secure random generation failed: {error}"))
        })?;
        let username = Zeroizing::new("eefi".to_string());
        let password = Zeroizing::new(STANDARD.encode(secret.as_ref()));
        Ok(Self { username, password })
    }

    pub(crate) fn username(&self) -> &str {
        self.username.as_str()
    }

    pub(crate) fn password(&self) -> &str {
        self.password.as_str()
    }

    fn matches_authorization(&self, request: &RequestHead) -> bool {
        let mut authorization = None;
        for line in request.lines.iter().skip(1) {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.eq_ignore_ascii_case("proxy-authorization") {
                if authorization.is_some() {
                    return false;
                }
                authorization = Some(value.trim());
            }
        }

        let Some(value) = authorization else {
            return false;
        };
        let Some((scheme, token)) = value.split_once(char::is_whitespace) else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("basic") {
            return false;
        }
        let material = Zeroizing::new(format!("{}:{}", self.username(), self.password()));
        let expected = Zeroizing::new(STANDARD.encode(material.as_bytes()));
        constant_time_eq(token.trim().as_bytes(), expected.as_bytes())
    }
}

pub(crate) struct LocalProxy {
    address: SocketAddr,
    credentials: ProxyCredentials,
    task: tauri::async_runtime::JoinHandle<()>,
}

pub(crate) fn attach_webview_auth(
    webview: &Webview<Wry>,
    address: SocketAddr,
    credentials: ProxyCredentials,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::sync::mpsc;

        use webview2_com::{
            take_pwstr, BasicAuthenticationRequestedEventHandler,
            Microsoft::Web::WebView2::Win32::ICoreWebView2_10,
        };
        use windows::core::{Interface, HSTRING, PWSTR};

        let (sender, receiver) = mpsc::sync_channel(1);
        let callback_sender = sender.clone();
        webview
            .with_webview(move |platform| {
                let result = (|| -> Result<(), String> {
                    unsafe {
                        let core = platform
                            .controller()
                            .CoreWebView2()
                            .map_err(|error| format!("could not access WebView2: {error}"))?;
                        let core = core.cast::<ICoreWebView2_10>().map_err(|_| {
                            "WebView2 Runtime 1.0.1150.38 or newer is required for authenticated proxying"
                                .to_string()
                        })?;
                        let expected_address = address;
                        let handler =
                            BasicAuthenticationRequestedEventHandler::create(Box::new(
                                move |_sender, args| {
                                    let Some(args) = args else {
                                        return Ok(());
                                    };
                                    let mut uri = PWSTR::null();
                                    args.Uri(&mut uri)?;
                                    let uri = take_pwstr(uri);
                                    if !is_proxy_auth_uri(&uri, expected_address) {
                                        return Ok(());
                                    }
                                    let mut challenge = PWSTR::null();
                                    args.Challenge(&mut challenge)?;
                                    let challenge = take_pwstr(challenge);
                                    if !challenge
                                        .eq_ignore_ascii_case("Basic realm=\"Browser Tunnel\"")
                                    {
                                        return Ok(());
                                    }

                                    let response = args.Response()?;
                                    response.SetUserName(&HSTRING::from(credentials.username()))?;
                                    response.SetPassword(&HSTRING::from(credentials.password()))?;
                                    Ok(())
                                },
                            ));
                        let mut token = 0;
                        core.add_BasicAuthenticationRequested(&handler, &mut token)
                            .map_err(|error| {
                                format!("could not register WebView2 proxy authentication: {error}")
                            })?;
                    }
                    Ok(())
                })();
                let _ = callback_sender.send(result);
            })
            .map_err(|error| format!("could not access page WebView: {error}"))?;

        receiver
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "timed out while configuring WebView2 proxy authentication".to_string())?
    }

    #[cfg(not(windows))]
    {
        let _ = (webview, address, credentials);
        Err("authenticated page proxying is only implemented for WebView2 on Windows".to_string())
    }
}

#[cfg(windows)]
fn is_proxy_auth_uri(uri: &str, address: SocketAddr) -> bool {
    Url::parse(uri).is_ok_and(|uri| {
        uri.scheme() == "http"
            && uri.host_str() == Some("127.0.0.1")
            && uri.port_or_known_default() == Some(address.port())
            && uri.path() == "/"
            && uri.query().is_none()
            && uri.username().is_empty()
            && uri.password().is_none()
    })
}

#[cfg(all(test, windows))]
mod webview_auth_tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use super::is_proxy_auth_uri;

    #[test]
    fn proxy_credentials_are_scoped_to_the_exact_local_proxy_uri() {
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 41237);
        assert!(is_proxy_auth_uri("http://127.0.0.1:41237/", address));
        assert!(!is_proxy_auth_uri("http://127.0.0.1:41238/", address));
        assert!(!is_proxy_auth_uri("https://127.0.0.1:41237/", address));
        assert!(!is_proxy_auth_uri("http://example.test:41237/", address));
    }
}

impl LocalProxy {
    pub(crate) async fn bind(backend: Arc<dyn TunnelBackend>) -> io::Result<Self> {
        let listener =
            TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await?;
        let address = listener.local_addr()?;
        if !address.ip().is_loopback() {
            return Err(io::Error::other(
                "local proxy unexpectedly bound to a non-loopback address",
            ));
        }

        let credentials = ProxyCredentials::generate()?;
        let server_credentials = credentials.clone();
        let task = tauri::async_runtime::spawn(async move {
            let connections = Arc::new(Semaphore::new(MAX_PROXY_CONNECTIONS));
            loop {
                let accepted = listener.accept().await;
                let Ok((mut client, _peer)) = accepted else {
                    break;
                };
                let Ok(permit) = connections.clone().try_acquire_owned() else {
                    let _ = write_response(&mut client, "503 Service Unavailable", "").await;
                    continue;
                };
                let backend = backend.clone();
                let credentials = server_credentials.clone();
                tauri::async_runtime::spawn(async move {
                    let _permit = permit;
                    handle_connection(client, credentials, backend).await;
                });
            }
        });

        Ok(Self {
            address,
            credentials,
            task,
        })
    }

    pub(crate) fn address(&self) -> SocketAddr {
        self.address
    }

    pub(crate) fn credentials(&self) -> ProxyCredentials {
        self.credentials.clone()
    }

    pub(crate) fn proxy_url(&self) -> Result<Url, url::ParseError> {
        Url::parse(&format!("http://{}", self.address))
    }

    pub(crate) fn shutdown(&self) {
        self.task.abort();
    }
}

impl Drop for LocalProxy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct RequestHead {
    lines: Vec<String>,
    method: String,
    target: String,
    version: String,
    initial_data: Vec<u8>,
}

impl Drop for RequestHead {
    fn drop(&mut self) {
        self.clear_authorization();
        self.initial_data.zeroize();
    }
}

impl RequestHead {
    fn clear_authorization(&mut self) {
        for line in &mut self.lines {
            if line
                .split_once(':')
                .is_some_and(|(name, _)| name.eq_ignore_ascii_case("proxy-authorization"))
            {
                line.zeroize();
            }
        }
    }
}

async fn handle_connection(
    mut client: TcpStream,
    credentials: ProxyCredentials,
    backend: Arc<dyn TunnelBackend>,
) {
    let mut head = match timeout(REQUEST_HEADER_TIMEOUT, read_request_head(&mut client)).await {
        Ok(Ok(Some(head))) => head,
        Ok(Ok(None)) | Err(_) => return,
        Ok(Err(_)) => {
            let _ = write_response(&mut client, "400 Bad Request", "").await;
            return;
        }
    };

    if !credentials.matches_authorization(&head) {
        let _ = write_response(
            &mut client,
            "407 Proxy Authentication Required",
            "Proxy-Authenticate: Basic realm=\"Browser Tunnel\"\r\n",
        )
        .await;
        return;
    }
    head.clear_authorization();

    if head.method.eq_ignore_ascii_case("CONNECT") {
        handle_connect(client, head, backend).await;
    } else {
        handle_http(client, head, backend).await;
    }
}

async fn read_request_head(client: &mut TcpStream) -> io::Result<Option<RequestHead>> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(1024));
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        let count = client.read(&mut chunk).await?;
        if count == 0 {
            if bytes.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "proxy request headers ended before the header terminator",
            ));
        }
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            if end + 4 > MAX_REQUEST_HEADER_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "proxy request headers exceed size limit",
                ));
            }
            break end;
        }
        if bytes.len() > MAX_REQUEST_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "proxy request headers exceed size limit",
            ));
        }
    };

    let initial_data = bytes[header_end + 4..].to_vec();
    let header = std::str::from_utf8(&bytes[..header_end + 4])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "proxy headers are not UTF-8"))?;
    let mut lines = header[..header.len() - 4]
        .split("\r\n")
        .map(str::to_string)
        .collect::<Vec<_>>();
    if lines.is_empty() || lines.len() > 256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "proxy request has an invalid number of headers",
        ));
    }
    let mut request_line = lines[0].split_whitespace();
    let method = request_line
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request method"))?;
    let target = request_line
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request target"))?;
    let version = request_line
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP version"))?;
    if request_line.next().is_some() || !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "proxy request line is invalid",
        ));
    }
    let method = method.to_string();
    let target = target.to_string();
    let version = version.to_string();
    lines[0] = format!("{method} {target} {version}");
    Ok(Some(RequestHead {
        lines,
        method,
        target,
        version,
        initial_data,
    }))
}

async fn handle_connect(mut client: TcpStream, head: RequestHead, backend: Arc<dyn TunnelBackend>) {
    let Ok((host, port)) = parse_authority(&head.target) else {
        let _ = write_response(&mut client, "400 Bad Request", "").await;
        return;
    };
    let Ok(mut upstream) = backend.dial(&host, port).await else {
        let _ = write_response(&mut client, "502 Bad Gateway", "").await;
        return;
    };
    if client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
    {
        return;
    }
    if upstream.write_all(&head.initial_data).await.is_err() {
        return;
    }
    let _ = copy_bidirectional(&mut client, upstream.as_mut()).await;
}

async fn handle_http(mut client: TcpStream, head: RequestHead, backend: Arc<dyn TunnelBackend>) {
    let Ok(url) = Url::parse(&head.target) else {
        let _ = write_response(&mut client, "400 Bad Request", "").await;
        return;
    };
    if url.scheme() != "http" || !url.username().is_empty() || url.password().is_some() {
        let _ = write_response(&mut client, "400 Bad Request", "").await;
        return;
    }
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        let _ = write_response(&mut client, "400 Bad Request", "").await;
        return;
    };
    let Ok(mut upstream) = backend.dial(host, port).await else {
        let _ = write_response(&mut client, "502 Bad Gateway", "").await;
        return;
    };

    let is_upgrade = head.lines.iter().skip(1).any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("connection")
                && value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        })
    }) && head.lines.iter().skip(1).any(|line| {
        line.split_once(':')
            .is_some_and(|(name, _)| name.eq_ignore_ascii_case("upgrade"))
    });
    let mut request = format!(
        "{} {} {}\r\n",
        head.method,
        if url.query().is_some() {
            format!("{}?{}", url.path(), url.query().unwrap_or_default())
        } else {
            url.path().to_string()
        },
        head.version
    );
    for line in head.lines.iter().skip(1) {
        let Some((name, _)) = line.split_once(':') else {
            continue;
        };
        if !name.eq_ignore_ascii_case("proxy-authorization")
            && !name.eq_ignore_ascii_case("proxy-connection")
            && (is_upgrade || !name.eq_ignore_ascii_case("connection"))
            && (is_upgrade || !name.eq_ignore_ascii_case("keep-alive"))
        {
            request.push_str(line);
            request.push_str("\r\n");
        }
    }
    if !is_upgrade {
        request.push_str("Connection: close\r\n");
    }
    request.push_str("\r\n");
    if upstream.write_all(request.as_bytes()).await.is_err() {
        let _ = write_response(&mut client, "502 Bad Gateway", "").await;
        return;
    }
    if upstream.write_all(&head.initial_data).await.is_err() {
        return;
    }
    let _ = copy_bidirectional(&mut client, upstream.as_mut()).await;
}

fn parse_authority(authority: &str) -> Result<(String, u16), ()> {
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, port) = bracketed.split_once("]:").ok_or(())?;
        host.parse::<std::net::Ipv6Addr>().map_err(|_| ())?;
        (host, port)
    } else {
        let (host, port) = authority.rsplit_once(':').ok_or(())?;
        if host.contains(':') {
            return Err(());
        }
        (host, port)
    };
    if host.is_empty()
        || host.contains('/')
        || host.contains('@')
        || host.contains(char::is_whitespace)
    {
        return Err(());
    }
    let port = port.parse::<u16>().map_err(|_| ())?;
    if port == 0 || (host.parse::<IpAddr>().is_err() && url::Host::parse(host).is_err()) {
        return Err(());
    }
    Ok((host.to_string(), port))
}

async fn write_response(client: &mut TcpStream, status: &str, headers: &str) -> io::Result<()> {
    client
        .write_all(
            format!("HTTP/1.1 {status}\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut difference = left.len() ^ right.len();
    let max_len = left.len().max(right.len());
    for index in 0..max_len {
        let left_byte = left.get(index).copied().unwrap_or_default();
        let right_byte = right.get(index).copied().unwrap_or_default();
        difference |= usize::from(left_byte ^ right_byte);
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        io,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    use super::*;
    use crate::tunnel::backend::{
        BackendStatus, BoxedTunnelStream, DirectBackend, TunnelBackend, TunnelStats,
    };

    struct CountingBackend(AtomicUsize);

    #[async_trait::async_trait]
    impl TunnelBackend for CountingBackend {
        async fn connect(&self) -> Result<(), String> {
            Ok(())
        }

        async fn disconnect(&self) -> Result<(), String> {
            Ok(())
        }

        async fn status(&self) -> BackendStatus {
            BackendStatus { connected: false }
        }

        async fn stats(&self) -> TunnelStats {
            TunnelStats::default()
        }

        async fn dial(&self, _host: &str, _port: u16) -> io::Result<BoxedTunnelStream> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::other("test backend"))
        }
    }

    fn run<F: Future<Output = ()>>(future: F) {
        tauri::async_runtime::block_on(future);
    }

    async fn response(proxy: &LocalProxy, auth: bool) -> String {
        let mut client = TcpStream::connect(proxy.address()).await.unwrap();
        let credentials = proxy.credentials();
        let authorization = if auth {
            format!(
                "Proxy-Authorization: Basic {}\r\n",
                STANDARD.encode(format!(
                    "{}:{}",
                    credentials.username(),
                    credentials.password()
                ))
            )
        } else {
            String::new()
        };
        client
            .write_all(
                format!("CONNECT example.invalid:443 HTTP/1.1\r\n{authorization}\r\n").as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        response
    }

    fn authorization_header(proxy: &LocalProxy) -> String {
        let credentials = proxy.credentials();
        format!(
            "Proxy-Authorization: Basic {}\r\n",
            STANDARD.encode(format!(
                "{}:{}",
                credentials.username(),
                credentials.password()
            ))
        )
    }

    async fn read_header(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut byte = [0];
        loop {
            stream.read_exact(&mut byte).await?;
            bytes.push(byte[0]);
            if bytes.ends_with(b"\r\n\r\n") {
                return Ok(bytes);
            }
        }
    }

    #[test]
    fn proxy_binds_only_to_loopback_and_rejects_missing_credentials() {
        run(async {
            let backend = Arc::new(CountingBackend(AtomicUsize::new(0)));
            let proxy = LocalProxy::bind(backend.clone()).await.unwrap();
            assert!(proxy.address().ip().is_loopback());
            assert_ne!(proxy.address().port(), 0);

            let response = response(&proxy, false).await;
            assert!(response.starts_with("HTTP/1.1 407 Proxy Authentication Required"));
            assert_eq!(backend.0.load(Ordering::SeqCst), 0);
        });
    }

    #[test]
    fn authenticated_proxy_requests_reach_only_the_selected_backend() {
        run(async {
            let backend = Arc::new(CountingBackend(AtomicUsize::new(0)));
            let proxy = LocalProxy::bind(backend.clone()).await.unwrap();

            let response = response(&proxy, true).await;
            assert!(response.starts_with("HTTP/1.1 502 Bad Gateway"));
            assert_eq!(backend.0.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn authenticated_connect_uses_the_backend_stream() {
        run(async {
            let destination = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = destination.local_addr().unwrap();
            tauri::async_runtime::spawn(async move {
                let (mut stream, _) = destination.accept().await.unwrap();
                let mut payload = [0_u8; 5];
                stream.read_exact(&mut payload).await.unwrap();
                stream.write_all(&payload).await.unwrap();
            });
            let backend: Arc<dyn TunnelBackend> = Arc::new(DirectBackend);
            let proxy = LocalProxy::bind(backend).await.unwrap();
            let mut client = TcpStream::connect(proxy.address()).await.unwrap();
            let request = format!(
                "CONNECT {address} HTTP/1.1\r\n{}\r\n",
                authorization_header(&proxy)
            );
            client.write_all(request.as_bytes()).await.unwrap();
            let response = read_header(&mut client).await.unwrap();
            assert!(response.starts_with(b"HTTP/1.1 200 Connection Established"));

            client.write_all(b"hello").await.unwrap();
            let mut echoed = [0_u8; 5];
            client.read_exact(&mut echoed).await.unwrap();
            assert_eq!(&echoed, b"hello");
        });
    }

    #[test]
    fn authenticated_http_requests_are_rewritten_and_credentials_removed() {
        run(async {
            let destination = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = destination.local_addr().unwrap();
            let server = tauri::async_runtime::spawn(async move {
                let (mut stream, _) = destination.accept().await.unwrap();
                let request = read_header(&mut stream).await.unwrap();
                let request = String::from_utf8(request).unwrap();
                assert!(request.starts_with("GET /path?q=1 HTTP/1.1\r\n"));
                assert!(!request.contains("Proxy-Authorization"));
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await
                    .unwrap();
            });
            let backend: Arc<dyn TunnelBackend> = Arc::new(DirectBackend);
            let proxy = LocalProxy::bind(backend).await.unwrap();
            let mut client = TcpStream::connect(proxy.address()).await.unwrap();
            let request = format!(
                "GET http://{address}/path?q=1 HTTP/1.1\r\nHost: {address}\r\n{}\r\n",
                authorization_header(&proxy)
            );
            client.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200 OK"));
            assert!(response.ends_with("ok"));
            server.await.unwrap();
        });
    }
}
