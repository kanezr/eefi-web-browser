mod backend;
mod proxy;
mod wireguard;
mod wireguard_config;
mod wireguard_device;
mod wireguard_stack;

use std::{io, sync::Arc};

pub(crate) use wireguard_config::{parse_wireguard_config, WireGuardConfig};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Serialize;
use tauri::{State, Webview, Wry};
use zeroize::Zeroize;

use self::{
    backend::{DirectBackend, TunnelBackend},
    proxy::{attach_webview_auth, LocalProxy},
};

pub(crate) struct TunnelRuntime {
    proxy: LocalProxy,
    backend: Arc<dyn TunnelBackend>,
}

impl TunnelRuntime {
    pub(crate) async fn start() -> io::Result<Self> {
        let backend: Arc<dyn TunnelBackend> = Arc::new(DirectBackend);
        backend.connect().await.map_err(io::Error::other)?;
        let proxy = LocalProxy::bind(backend.clone()).await?;
        Ok(Self { proxy, backend })
    }

    pub(crate) fn proxy_url(&self) -> Result<url::Url, url::ParseError> {
        self.proxy.proxy_url()
    }

    pub(crate) fn attach_to_webview(&self, webview: &Webview<Wry>) -> Result<(), String> {
        attach_webview_auth(webview, self.proxy.address(), self.proxy.credentials())
    }

    pub(crate) async fn shutdown(&self) -> Result<(), String> {
        self.proxy.shutdown();
        self.backend.disconnect().await
    }

    async fn status(&self) -> TunnelRuntimeStatus {
        let backend_status = self.backend.status().await;
        let stats = self.backend.stats().await;
        TunnelRuntimeStatus {
            mode: "off",
            connected: backend_status.connected,
            bytes_sent: stats.bytes_sent,
            bytes_received: stats.bytes_received,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TunnelRuntimeStatus {
    mode: &'static str,
    connected: bool,
    bytes_sent: u64,
    bytes_received: u64,
}

#[tauri::command]
pub(crate) async fn tunnel_status(
    tunnel: State<'_, TunnelRuntime>,
) -> Result<TunnelRuntimeStatus, String> {
    Ok(tunnel.status().await)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireGuardConfigPreview {
    private_key_valid: bool,
    address_count: usize,
    dns_servers: Vec<String>,
    mtu: Option<u16>,
    peers: Vec<WireGuardPeerPreview>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireGuardPeerPreview {
    public_key: String,
    preshared_key_configured: bool,
    endpoint: Option<String>,
    allowed_ip_count: usize,
    persistent_keepalive: Option<u16>,
}

impl From<WireGuardConfig> for WireGuardConfigPreview {
    fn from(config: WireGuardConfig) -> Self {
        Self {
            private_key_valid: config.interface.private_key.expose().len() == 32,
            address_count: config.interface.addresses.len(),
            dns_servers: config
                .interface
                .dns
                .iter()
                .map(ToString::to_string)
                .collect(),
            mtu: config.interface.mtu,
            peers: config
                .peers
                .iter()
                .map(|peer| WireGuardPeerPreview {
                    public_key: STANDARD.encode(peer.public_key),
                    preshared_key_configured: peer.preshared_key.is_some(),
                    endpoint: peer
                        .endpoint
                        .as_ref()
                        .map(|endpoint| format!("{}:{}", endpoint.host, endpoint.port)),
                    allowed_ip_count: peer.allowed_ips.len(),
                    persistent_keepalive: peer.persistent_keepalive,
                })
                .collect(),
        }
    }
}

#[tauri::command]
pub(crate) fn tunnel_wireguard_config_validate(
    mut config: String,
) -> Result<WireGuardConfigPreview, String> {
    let result = parse_wireguard_config(&config).map(Into::into);
    config.zeroize();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validation_preview_reports_metadata_without_private_key() {
        let private_key = STANDARD.encode([1u8; 32]);
        let public_key = STANDARD.encode([2u8; 32]);
        let config = format!(
            "[Interface]\nPrivateKey = {private_key}\nAddress = 10.0.0.2/32\n\
             [Peer]\nPublicKey = {public_key}\nAllowedIPs = 0.0.0.0/0\n"
        );

        let preview = tunnel_wireguard_config_validate(config).expect("validate config");

        assert!(preview.private_key_valid);
        assert_eq!(preview.address_count, 1);
        assert_eq!(preview.peers.len(), 1);
        assert!(
            !format!("{preview:?}").contains(&private_key),
            "preview must never contain the private key"
        );
    }
}
