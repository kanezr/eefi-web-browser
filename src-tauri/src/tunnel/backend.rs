use std::{io, sync::Arc};

use async_trait::async_trait;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::RwLock,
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

pub(crate) struct BlockedBackend;

struct ActiveBackend {
    backend: Arc<dyn TunnelBackend>,
    mode: &'static str,
}

pub(crate) struct SwitchableBackend {
    active: RwLock<ActiveBackend>,
}

impl SwitchableBackend {
    pub(crate) fn new(backend: Arc<dyn TunnelBackend>, mode: &'static str) -> Self {
        Self {
            active: RwLock::new(ActiveBackend { backend, mode }),
        }
    }

    pub(crate) async fn replace(
        &self,
        backend: Arc<dyn TunnelBackend>,
        mode: &'static str,
    ) -> Result<(), String> {
        backend.connect().await?;
        let previous = {
            let mut active = self.active.write().await;
            std::mem::replace(&mut *active, ActiveBackend { backend, mode })
        };
        previous.backend.disconnect().await
    }

    pub(crate) async fn set_mode(&self, mode: &'static str) {
        self.active.write().await.mode = mode;
    }

    pub(crate) async fn mode(&self) -> &'static str {
        self.active.read().await.mode
    }

    async fn active_backend(&self) -> Arc<dyn TunnelBackend> {
        self.active.read().await.backend.clone()
    }
}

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

#[async_trait]
impl TunnelBackend for BlockedBackend {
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
        Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "network traffic is blocked while the tunnel is unavailable",
        ))
    }
}

#[async_trait]
impl TunnelBackend for SwitchableBackend {
    async fn connect(&self) -> Result<(), String> {
        self.active_backend().await.connect().await
    }

    async fn disconnect(&self) -> Result<(), String> {
        self.active_backend().await.disconnect().await
    }

    async fn status(&self) -> BackendStatus {
        self.active_backend().await.status().await
    }

    async fn stats(&self) -> TunnelStats {
        self.active_backend().await.stats().await
    }

    async fn dial(&self, host: &str, port: u16) -> io::Result<BoxedTunnelStream> {
        self.active_backend().await.dial(host, port).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switchable_backend_does_not_fall_back_while_blocked() {
        tauri::async_runtime::block_on(async {
            let backend = SwitchableBackend::new(Arc::new(DirectBackend), "off");
            backend
                .replace(Arc::new(BlockedBackend), "error")
                .await
                .expect("activate blocked backend");

            let error = match backend.dial("127.0.0.1", 443).await {
                Ok(_) => panic!("blocked backend allowed a direct connection"),
                Err(error) => error,
            };
            assert_eq!(error.kind(), io::ErrorKind::NotConnected);
            assert_eq!(backend.mode().await, "error");
        });
    }
}
