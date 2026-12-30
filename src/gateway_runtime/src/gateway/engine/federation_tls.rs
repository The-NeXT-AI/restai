//! Native TLS registration. After registration both transports use the
//! same HTTP/2 drivers, admission limits and epoch checks.
use super::super::{constant_time_eq, digest};
use super::*;

// ALPN selects this registration protocol, never ordinary HTTPS. All lengths
// are bounded and read exactly; the next byte after ACK belongs to HTTP/2.
// [slot: u8][node_len: u8][token_len: u16 BE][session: 32 hex][node][token]
const CONTROL_SLOT: u8 = 255;
const REGISTERED: u8 = 1;

impl EdgeRun {
    pub(super) async fn connect_tls(
        &self,
        slot: Slot,
        session: &HeaderValue,
    ) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
        let host = self
            .url
            .host_str()
            .ok_or_else(offline)?
            .trim_matches(['[', ']']);
        let name =
            rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(|_| offline())?;
        let socket = match &self.proxy {
            Some(proxy) => proxy.connect(&self.url).await?,
            None => {
                tokio::net::TcpStream::connect((host, self.url.port().ok_or_else(offline)?)).await?
            }
        };
        socket.set_nodelay(true)?;
        let mut tls = tokio_rustls::TlsConnector::from(self.tls.clone())
            .connect(name, socket)
            .await?;
        if tls.get_ref().1.alpn_protocol() != Some(wire::NATIVE_ALPN) {
            return Err(offline());
        }
        let token = self
            .token
            .as_bytes()
            .strip_prefix(b"Bearer ")
            .ok_or_else(unauthorized)?;
        tls.write_u8(match slot {
            Slot::Control => CONTROL_SLOT,
            Slot::Data(i) => i as u8,
        })
        .await?;
        tls.write_u8(self.node.as_bytes().len() as u8).await?;
        tls.write_u16(token.len() as u16).await?;
        tls.write_all(session.as_bytes()).await?;
        tls.write_all(self.node.as_bytes()).await?;
        tls.write_all(token).await?;
        tls.flush().await?;
        if tls.read_u8().await? != REGISTERED {
            return Err(offline());
        }
        Ok(tls)
    }
}

impl PreparedGateway {
    #[doc(hidden)]
    pub fn federation_tls_addr(&self) -> Option<std::net::SocketAddr> {
        self.registry
            .import_policy
            .tls
            .as_ref()
            .map(|(addr, _)| *addr)
    }

    #[doc(hidden)]
    pub async fn accept_federation_tls(
        self: Arc<Self>,
        socket: tokio::net::TcpStream,
    ) -> Result<()> {
        let (io, reservation) = timeout(HANDSHAKE, self.register_tls(socket))
            .await
            .map_err(|_| Error::Timeout("reverse federation TLS registration"))??;
        drop(self);
        tokio::select! {
            _ = reservation.channel.stop.cancelled() => {},
            _ = center_h2(io, &reservation) => {},
        }
        Ok(())
    }

    async fn register_tls(
        &self,
        socket: tokio::net::TcpStream,
    ) -> Result<(
        tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
        Reservation,
    )> {
        let (_, tls) = self
            .registry
            .import_policy
            .tls
            .as_ref()
            .ok_or_else(offline)?;
        socket.set_nodelay(true)?;
        let mut io = tokio_rustls::TlsAcceptor::from(tls.clone())
            .accept(socket)
            .await?;
        if io.get_ref().1.alpn_protocol() != Some(wire::NATIVE_ALPN) {
            return Err(unauthorized());
        }
        let slot = match io.read_u8().await? {
            CONTROL_SLOT => Slot::Control,
            i @ 0..=7 => Slot::Data(i as usize),
            _ => return Err(unauthorized()),
        };
        let node_len = io.read_u8().await? as usize;
        let token_len = io.read_u16().await? as usize;
        if !(1..=128).contains(&node_len) || !(1..=4096).contains(&token_len) {
            return Err(unauthorized());
        }
        let mut session = [0; 32];
        let mut node = vec![0; node_len];
        let mut token = vec![0; token_len];
        io.read_exact(&mut session).await?;
        io.read_exact(&mut node).await?;
        io.read_exact(&mut token).await?;
        let node = std::str::from_utf8(&node).map_err(|_| unauthorized())?;
        let peer = self
            .federation
            .as_ref()
            .ok_or_else(offline)?
            .reverse_peer(node)?;
        if !constant_time_eq(&digest(&token), &peer.token)
            || !session.iter().all(u8::is_ascii_hexdigit)
        {
            return Err(unauthorized());
        }
        let reservation = peer.reserve(
            slot,
            std::str::from_utf8(&session).map_err(|_| unauthorized())?,
        )?;
        io.write_u8(REGISTERED).await?;
        io.flush().await?;
        Ok((io, reservation))
    }
}
