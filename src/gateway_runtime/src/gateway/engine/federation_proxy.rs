//! Establish a byte tunnel to the center before starting TLS or WebSocket.
use crate::{Error, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use http::{HeaderValue, Method, Request, header, uri::Authority};
use http_body_util::Empty;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use reqwest::Url;
use std::net::IpAddr;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

pub(super) struct Proxy {
    url: Url,
    credentials: Option<(String, String)>,
}

impl Proxy {
    pub(super) fn new(url: Url, credentials: Option<(String, String)>) -> Self {
        Self { url, credentials }
    }

    pub(super) async fn connect(&self, center: &Url) -> Result<TcpStream> {
        let proxy_host = self.url.host_str().expect("validated proxy host");
        let proxy_port = self.url.port_or_known_default().unwrap_or(1080);
        let mut socket =
            TcpStream::connect((proxy_host.trim_matches(['[', ']']), proxy_port)).await?;
        socket.set_nodelay(true)?;
        let host = center.host_str().expect("validated center host");
        let port = center
            .port_or_known_default()
            .expect("validated center port");
        if self.url.scheme() == "http" {
            self.http_connect(socket, host, port).await
        } else {
            self.socks_connect(&mut socket, host, port).await?;
            Ok(socket)
        }
    }

    async fn http_connect(&self, socket: TcpStream, host: &str, port: u16) -> Result<TcpStream> {
        let authority = Authority::try_from(format!("{host}:{port}")).map_err(Error::http)?;
        let mut request = Request::builder()
            .method(Method::CONNECT)
            .header(header::HOST, authority.as_str())
            .uri(authority);
        if let Some((user, password)) = &self.credentials {
            let mut auth = HeaderValue::from_str(&format!(
                "Basic {}",
                STANDARD.encode(format!("{user}:{password}"))
            ))
            .map_err(Error::http)?;
            auth.set_sensitive(true);
            request = request.header(header::PROXY_AUTHORIZATION, auth);
        }
        let request = request
            .body(Empty::<bytes::Bytes>::new())
            .map_err(Error::http)?;
        let (mut sender, connection) = http1::Builder::new()
            .max_buf_size(16 * 1024)
            .handshake(TokioIo::new(socket))
            .await
            .map_err(Error::http)?;
        let send = async {
            let status = sender
                .send_request(request)
                .await
                .map_err(Error::http)?
                .status();
            if !status.is_success() {
                return Err(Error::Protocol(format!(
                    "HTTP CONNECT proxy returned {}",
                    status.as_u16()
                )));
            }
            Ok(())
        };
        let receive = async { connection.without_shutdown().await.map_err(Error::http) };
        let ((), parts) = tokio::try_join!(send, receive)?;
        // The next protocol starts with a client message (TLS or WS).
        if !parts.read_buf.is_empty() {
            return Err(Error::Protocol(
                "unexpected data after HTTP CONNECT response".into(),
            ));
        }
        Ok(parts.io.into_inner())
    }

    async fn socks_connect(&self, socket: &mut TcpStream, host: &str, port: u16) -> Result<()> {
        let method = if self.credentials.is_some() { 2 } else { 0 };
        socket.write_all(&[5, 1, method]).await?;
        let mut reply = [0; 2];
        socket.read_exact(&mut reply).await?;
        if reply != [5, method] {
            return Err(Error::Protocol(
                "SOCKS5 proxy rejected authentication method".into(),
            ));
        }
        if let Some((user, password)) = &self.credentials {
            let mut request = Vec::with_capacity(3 + user.len() + password.len());
            request.extend([1, user.len() as u8]);
            request.extend(user.bytes());
            request.push(password.len() as u8);
            request.extend(password.bytes());
            socket.write_all(&request).await?;
            socket.read_exact(&mut reply).await?;
            if reply != [1, 0] {
                return Err(Error::Protocol("SOCKS5 proxy rejected credentials".into()));
            }
        }

        let mut request = vec![5, 1, 0]; // CONNECT
        match host.trim_matches(['[', ']']).parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) => {
                request.push(1);
                request.extend(ip.octets());
            }
            Ok(IpAddr::V6(ip)) => {
                request.push(4);
                request.extend(ip.octets());
            }
            Err(_) => {
                let length = u8::try_from(host.len()).map_err(|_| {
                    Error::Protocol("SOCKS5 destination name exceeds 255 bytes".into())
                })?;
                request.extend([3, length]);
                request.extend(host.bytes());
            }
        }
        request.extend(port.to_be_bytes());
        socket.write_all(&request).await?;
        let mut reply = [0; 4];
        socket.read_exact(&mut reply).await?;
        let address_length = match reply {
            [5, 0, 0, 1] => 4,
            [5, 0, 0, 3] => usize::from(socket.read_u8().await?),
            [5, 0, 0, 4] => 16,
            [5, status, 0, _] if status != 0 => {
                return Err(Error::Protocol(format!(
                    "SOCKS5 CONNECT failed with status {status}"
                )));
            }
            _ => return Err(Error::Protocol("invalid SOCKS5 CONNECT response".into())),
        };
        // Consume exactly the bound address and port, leaving subsequent bytes for TLS.
        socket
            .read_exact(&mut [0; 257][..address_length + 2])
            .await?;
        Ok(())
    }
}
