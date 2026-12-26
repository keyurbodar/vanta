use crate::client::MeshClient;
use crate::protocol::MeshLiveViewOpen;
use quinn::{RecvStream, SendStream};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, Join, ReadBuf};
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::timeout;
use vanta_proto::{ErrorCode, VantaError};

const LOCAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

pub trait LiveViewIo: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> LiveViewIo for T {}

#[derive(Debug)]
pub struct LiveViewTunnel {
    io: Join<RecvStream, SendStream>,

    _client: MeshClient,
}

impl LiveViewTunnel {
    pub(crate) fn new(recv: RecvStream, send: SendStream, client: MeshClient) -> Self {
        Self {
            io: tokio::io::join(recv, send),
            _client: client,
        }
    }
}

impl AsyncRead for LiveViewTunnel {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for LiveViewTunnel {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

pub(crate) async fn connect_local(open: &MeshLiveViewOpen) -> Result<TcpStream, VantaError> {
    let candidates = open.http_ip.into_iter().chain([
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ]);
    let mut last = None;
    for ip in candidates {
        let addr = SocketAddr::new(ip, open.http_port);
        match timeout(LOCAL_CONNECT_TIMEOUT, connect_own(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(error)) => last = Some(error.to_string()),
            Err(_) => last = Some("timed out".to_owned()),
        }
    }
    Err(VantaError::with_detail(
        ErrorCode::NotReady,
        format!(
            "nothing serves live views on this node's port {}",
            open.http_port
        ),
        last.unwrap_or_default(),
    ))
}

async fn connect_own(addr: SocketAddr) -> io::Result<TcpStream> {
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.bind(SocketAddr::new(addr.ip(), 0))?;
    let stream = socket.connect(addr).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_plaintext_leg_stays_on_this_machine() {
        let refused = connect_own("192.0.2.1:80".parse().unwrap()).await;
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::AddrNotAvailable);

        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let open = MeshLiveViewOpen {
            session_id: "s".to_owned(),
            http_ip: Some("192.0.2.1".parse().unwrap()),
            http_port: server.local_addr().unwrap().port(),
        };
        assert!(connect_local(&open).await.is_ok());
        drop(server);
        let error = connect_local(&open).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::NotReady);
    }
}
