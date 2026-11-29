use std::io;

use async_trait::async_trait;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
};

pub(crate) trait TunnelStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> TunnelStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

pub(crate) type BoxedTunnelStream = Box<dyn TunnelStream>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BackendStatus {
    pub(crate) connected: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TunnelStats {
    pub(crate) bytes_sent: u64,
    pub(crate) bytes_received: u64,
}

#[async_trait]
pub(crate) trait TunnelBackend: Send + Sync {
    async fn connect(&self) -> Result<(), String>;
    async fn disconnect(&self) -> Result<(), String>;
    async fn status(&self) -> BackendStatus;
    async fn stats(&self) -> TunnelStats;
    async fn dial(&self, host: &str, port: u16) -> io::Result<BoxedTunnelStream>;
}

pub(crate) struct DirectBackend;

#[async_trait]
impl TunnelBackend for DirectBackend {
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

    async fn dial(&self, host: &str, port: u16) -> io::Result<BoxedTunnelStream> {
        let stream = TcpStream::connect((host, port)).await?;
        Ok(Box::new(stream))
    }
}
