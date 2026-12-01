use std::{collections::HashSet, fmt, net::IpAddr};

use base64::{engine::general_purpose::STANDARD, Engine};
use zeroize::Zeroize;

#[derive(PartialEq, Eq)]
pub(crate) struct WireGuardSecret([u8; 32]);

impl fmt::Debug for WireGuardSecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WireGuardSecret([REDACTED])")
    }
}

impl WireGuardSecret {
    fn parse(value: &str, line: usize, field: &str) -> Result<Self, String> {
        let mut decoded = Vec::new();
        if STANDARD.decode_vec(value, &mut decoded).is_err() {
            decoded.zeroize();
            return Err(config_error(line, field, "must be a 32-byte base64 key"));
        }
        if decoded.len() != 32 {
            decoded.zeroize();
            return Err(config_error(line, field, "must be a 32-byte base64 key"));
        }
        let mut bytes = [0; 32];
        bytes.copy_from_slice(&decoded);
        decoded.zeroize();
        Ok(Self(bytes))
    }

    pub(crate) fn expose(&self) -> &[u8; 32] {
        &self.0
    }
}

impl Drop for WireGuardSecret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WireGuardConfig {
    pub(crate) interface: WireGuardInterface,
    pub(crate) peers: Vec<WireGuardPeer>,
}

pub(crate) struct WireGuardRoutingTable {
    peers: Vec<Vec<IpNetwork>>,
}

impl WireGuardRoutingTable {
    pub(crate) fn new(config: &WireGuardConfig) -> Self {
        Self {
            peers: config
                .peers
                .iter()
                .map(|peer| peer.allowed_ips.clone())
                .collect(),
        }
    }

    pub(crate) fn peer_index_for_address(&self, address: IpAddr) -> Option<usize> {
        let mut selected = None;
        for (index, networks) in self.peers.iter().enumerate() {
            for network in networks {
                let more_specific = match selected {
                    None => true,
                    Some((_, prefix)) => network.prefix > prefix,
                };
                if network.contains(address) && more_specific {
                    selected = Some((index, network.prefix));
                }
            }
        }
        selected.map(|(index, _)| index)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WireGuardInterface {
    pub(crate) private_key: WireGuardSecret,
    pub(crate) addresses: Vec<IpNetwork>,
    pub(crate) dns: Vec<IpAddr>,
    pub(crate) mtu: Option<u16>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WireGuardPeer {
    pub(crate) public_key: [u8; 32],
    pub(crate) preshared_key: Option<WireGuardSecret>,
    pub(crate) endpoint: Option<WireGuardEndpoint>,
    pub(crate) allowed_ips: Vec<IpNetwork>,
    pub(crate) persistent_keepalive: Option<u16>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WireGuardEndpoint {
    pub(crate) host: String,
    pub(crate) port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IpNetwork {
    pub(crate) address: IpAddr,
    pub(crate) prefix: u8,
}

impl IpNetwork {
    fn parse(value: &str, line: usize, field: &str) -> Result<Self, String> {
        let (address, prefix) = value
            .trim()
            .split_once('/')
            .ok_or_else(|| config_error(line, field, "must use address/prefix notation"))?;
        let address: IpAddr = address
            .parse()
            .map_err(|_| config_error(line, field, "contains an invalid IP address"))?;
        let prefix: u8 = prefix
            .parse()
            .map_err(|_| config_error(line, field, "contains an invalid prefix length"))?;
        let max_prefix = if address.is_ipv4() { 32 } else { 128 };
        if prefix > max_prefix {
            return Err(config_error(
                line,
                field,
                "prefix length exceeds the address family limit",
            ));
        }
        Ok(Self { address, prefix })
    }

    pub(crate) fn contains(&self, address: IpAddr) -> bool {
        let (network, address, bits) = match (self.address, address) {
            (IpAddr::V4(network), IpAddr::V4(address)) => {
                (u32::from(network) as u128, u32::from(address) as u128, 32)
            }
            (IpAddr::V6(network), IpAddr::V6(address)) => {
                (u128::from(network), u128::from(address), 128)
            }
            _ => return false,
        };
        if self.prefix == 0 {
            return true;
        }
        let mask = u128::MAX << (bits - u32::from(self.prefix));
        network & mask == address & mask
    }
}

#[derive(Default)]
struct RawInterface {
    private_key: Option<(String, usize)>,
    addresses: Option<(String, usize)>,
    dns: Option<(String, usize)>,
    mtu: Option<(String, usize)>,
}

#[derive(Default)]
struct RawPeer {
    public_key: Option<(String, usize)>,
    preshared_key: Option<(String, usize)>,
    endpoint: Option<(String, usize)>,
    allowed_ips: Option<(String, usize)>,
    persistent_keepalive: Option<(String, usize)>,
}

impl Drop for RawInterface {
    fn drop(&mut self) {
        if let Some((private_key, _)) = &mut self.private_key {
            private_key.zeroize();
        }
    }
}

impl Drop for RawPeer {
    fn drop(&mut self) {
        if let Some((preshared_key, _)) = &mut self.preshared_key {
            preshared_key.zeroize();
        }
    }
}

#[derive(Clone, Copy)]
enum Section {
    Interface,
    Peer(usize),
}

pub(crate) fn parse_wireguard_config(input: &str) -> Result<WireGuardConfig, String> {
    if input.len() > 64 * 1024 {
        return Err("WireGuard configuration exceeds the 64 KiB limit.".to_string());
    }

    let mut interface = RawInterface::default();
    let mut peers = Vec::<RawPeer>::new();
    let mut section = None;
    let mut interface_seen = false;
    for (index, raw_line) in input.lines().enumerate() {
        let line_number = index + 1;
        let line = raw_line
            .split_once('#')
            .map_or(raw_line, |(before_comment, _)| before_comment)
            .trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = match line[1..line.len() - 1].trim().to_ascii_lowercase().as_str() {
                "interface" => {
                    if interface_seen {
                        return Err(config_error(line_number, "Interface", "duplicate section"));
                    }
                    interface_seen = true;
                    Some(Section::Interface)
                }
                "peer" => {
                    peers.push(RawPeer::default());
                    Some(Section::Peer(peers.len() - 1))
                }
                _ => {
                    return Err(config_error(
                        line_number,
                        "section",
                        "expected [Interface] or [Peer]",
                    ))
                }
            };
            continue;
        }

        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| config_error(line_number, "setting", "expected key = value"))?;
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        if value.is_empty() {
            return Err(config_error(line_number, &key, "value cannot be empty"));
        }
        match section {
            Some(Section::Interface) => {
                let target = match key.as_str() {
                    "privatekey" => &mut interface.private_key,
                    "address" => &mut interface.addresses,
                    "dns" => &mut interface.dns,
                    "mtu" => &mut interface.mtu,
                    _ => return Err(unsupported_setting(line_number, &key)),
                };
                set_once(target, value, line_number, &key)?;
            }
            Some(Section::Peer(peer_index)) => {
                let peer = &mut peers[peer_index];
                let target = match key.as_str() {
                    "publickey" => &mut peer.public_key,
                    "presharedkey" => &mut peer.preshared_key,
                    "endpoint" => &mut peer.endpoint,
                    "allowedips" => &mut peer.allowed_ips,
                    "persistentkeepalive" => &mut peer.persistent_keepalive,
                    _ => return Err(unsupported_setting(line_number, &key)),
                };
                set_once(target, value, line_number, &key)?;
            }
            None => {
                return Err(config_error(
                    line_number,
                    "setting",
                    "must appear inside a section",
                ))
            }
        }
    }

    let private_key = interface
        .private_key
        .take()
        .ok_or_else(|| "WireGuard configuration is missing Interface.PrivateKey.".to_string())?;
    let (mut private_key, private_key_line) = private_key;
    let parsed_private_key = WireGuardSecret::parse(&private_key, private_key_line, "PrivateKey");
    private_key.zeroize();
    let private_key = parsed_private_key?;
    let addresses = interface
        .addresses
        .take()
        .ok_or_else(|| "WireGuard configuration is missing Interface.Address.".to_string())?;
    let (addresses, addresses_line) = addresses;
    let addresses = parse_list(&addresses, addresses_line, "Address", IpNetwork::parse)?;
    if addresses.is_empty() {
        return Err(config_error(
            addresses_line,
            "Address",
            "must contain at least one address",
        ));
    }
    let dns = interface
        .dns
        .take()
        .map(|(value, line)| parse_list(&value, line, "DNS", parse_ip))
        .transpose()?
        .unwrap_or_default();
    let mtu = interface
        .mtu
        .take()
        .map(|(value, line)| {
            let mtu = value
                .parse::<u16>()
                .map_err(|_| config_error(line, "MTU", "must be an integer from 576 to 9000"))?;
            if !(576..=9000).contains(&mtu) {
                return Err(config_error(line, "MTU", "must be from 576 to 9000"));
            }
            Ok(mtu)
        })
        .transpose()?;

    if peers.is_empty() {
        return Err("WireGuard configuration must contain at least one [Peer].".to_string());
    }
    let mut seen_public_keys = HashSet::new();
    let mut parsed_peers = Vec::with_capacity(peers.len());
    for mut peer in peers {
        let (public_key, public_key_line) = peer
            .public_key
            .take()
            .ok_or_else(|| "A [Peer] section is missing PublicKey.".to_string())?;
        let public_key = WireGuardSecret::parse(&public_key, public_key_line, "PublicKey")?;
        if !seen_public_keys.insert(*public_key.expose()) {
            return Err(config_error(
                public_key_line,
                "PublicKey",
                "duplicates another peer",
            ));
        }
        let (allowed_ips, allowed_ips_line) = peer
            .allowed_ips
            .take()
            .ok_or_else(|| "A [Peer] section is missing AllowedIPs.".to_string())?;
        let allowed_ips = parse_list(
            &allowed_ips,
            allowed_ips_line,
            "AllowedIPs",
            IpNetwork::parse,
        )?;
        if allowed_ips.is_empty() {
            return Err(config_error(
                allowed_ips_line,
                "AllowedIPs",
                "must contain at least one network",
            ));
        }
        let preshared_key = peer
            .preshared_key
            .take()
            .map(|(mut value, line)| {
                let parsed = WireGuardSecret::parse(&value, line, "PresharedKey");
                value.zeroize();
                parsed
            })
            .transpose()?;
        let endpoint = peer
            .endpoint
            .take()
            .map(|(value, line)| parse_endpoint(&value, line))
            .transpose()?;
        let persistent_keepalive = peer
            .persistent_keepalive
            .take()
            .map(|(value, line)| {
                value.parse::<u16>().map_err(|_| {
                    config_error(
                        line,
                        "PersistentKeepalive",
                        "must be an integer from 0 to 65535",
                    )
                })
            })
            .transpose()?
            .filter(|value| *value != 0);

        parsed_peers.push(WireGuardPeer {
            public_key: *public_key.expose(),
            preshared_key,
            endpoint,
            allowed_ips,
            persistent_keepalive,
        });
    }

    Ok(WireGuardConfig {
        interface: WireGuardInterface {
            private_key,
            addresses,
            dns,
            mtu,
        },
        peers: parsed_peers,
    })
}

fn set_once(
    target: &mut Option<(String, usize)>,
    mut value: String,
    line: usize,
    key: &str,
) -> Result<(), String> {
    if target.is_some() {
        value.zeroize();
        return Err(config_error(line, key, "setting is repeated"));
    }
    *target = Some((value, line));
    Ok(())
}

fn parse_list<T>(
    value: &str,
    line: usize,
    field: &str,
    parse: impl Fn(&str, usize, &str) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    value
        .split(',')
        .map(str::trim)
        .map(|item| {
            if item.is_empty() {
                return Err(config_error(line, field, "contains an empty list item"));
            }
            parse(item, line, field)
        })
        .collect()
}

fn parse_ip(value: &str, line: usize, field: &str) -> Result<IpAddr, String> {
    value
        .parse()
        .map_err(|_| config_error(line, field, "must contain IP addresses"))
}

fn parse_endpoint(value: &str, line: usize) -> Result<WireGuardEndpoint, String> {
    let (host, port) = if let Ok(address) = value.parse::<std::net::SocketAddr>() {
        (address.ip().to_string(), address.port())
    } else {
        if value.contains('/') || value.contains('@') || value.contains(char::is_whitespace) {
            return Err(config_error(line, "Endpoint", "contains an invalid host"));
        }
        let (host, port) = value
            .rsplit_once(':')
            .ok_or_else(|| config_error(line, "Endpoint", "must be host:port"))?;
        let port = port
            .parse::<u16>()
            .map_err(|_| config_error(line, "Endpoint", "port must be from 1 to 65535"))?;
        if host.is_empty() {
            return Err(config_error(line, "Endpoint", "contains an invalid host"));
        }
        if host.starts_with('[') && host.ends_with(']') {
            host[1..host.len() - 1]
                .parse::<std::net::Ipv6Addr>()
                .map_err(|_| config_error(line, "Endpoint", "contains an invalid IPv6 host"))?;
        } else if host.parse::<IpAddr>().is_err() && url::Host::parse(host).is_err() {
            return Err(config_error(line, "Endpoint", "contains an invalid host"));
        }
        (host.trim_matches(['[', ']']).to_string(), port)
    };
    if port == 0 {
        return Err(config_error(
            line,
            "Endpoint",
            "port must be from 1 to 65535",
        ));
    }
    Ok(WireGuardEndpoint { host, port })
}

fn unsupported_setting(line: usize, key: &str) -> String {
    config_error(
        line,
        key,
        "is not supported; remove it or use a standard client configuration",
    )
}

fn config_error(line: usize, field: &str, reason: &str) -> String {
    format!("WireGuard configuration line {line}: {field} {reason}.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> String {
        STANDARD.encode([byte; 32])
    }

    fn minimal_config() -> String {
        format!(
            "[Interface]\nPrivateKey = {}\nAddress = 10.64.0.2/32, fd00::2/128\nDNS = 10.64.0.1\n\n[Peer]\nPublicKey = {}\nAllowedIPs = 0.0.0.0/0, ::/0\n",
            key(1),
            key(2)
        )
    }

    #[test]
    fn parses_interface_peer_keys_addresses_and_defaults() {
        let config = parse_wireguard_config(&minimal_config()).expect("parse config");
        assert_eq!(config.interface.addresses.len(), 2);
        assert_eq!(
            config.interface.dns,
            vec!["10.64.0.1".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(config.interface.mtu, None);
        assert_eq!(config.peers.len(), 1);
        assert_eq!(config.peers[0].allowed_ips.len(), 2);
        assert_eq!(config.peers[0].endpoint, None);
        assert_eq!(config.peers[0].persistent_keepalive, None);
        assert_eq!(config.interface.private_key.expose(), &[1; 32]);
    }

    #[test]
    fn parses_optional_peer_secrets_endpoint_mtu_and_keepalive() {
        let config = minimal_config()
            .replace("DNS = 10.64.0.1", "DNS = 10.64.0.1, 2001:4860:4860::8888\nMTU = 1420")
            .replace(
                "AllowedIPs = 0.0.0.0/0, ::/0",
                &format!(
                    "PresharedKey = {}\nEndpoint = [2001:db8::1]:51820\nPersistentKeepalive = 25\nAllowedIPs = 0.0.0.0/0, ::/0",
                    key(3)
                ),
            );
        let config = parse_wireguard_config(&config).expect("parse extended config");
        assert_eq!(config.interface.mtu, Some(1420));
        assert_eq!(config.interface.dns.len(), 2);
        assert_eq!(
            config.peers[0].endpoint,
            Some(WireGuardEndpoint {
                host: "2001:db8::1".to_string(),
                port: 51820,
            })
        );
        assert_eq!(config.peers[0].persistent_keepalive, Some(25));
        assert_eq!(
            config.peers[0]
                .preshared_key
                .as_ref()
                .expect("preshared key")
                .expose(),
            &[3; 32]
        );
    }

    #[test]
    fn routes_to_the_most_specific_allowed_ip_peer() {
        let config = format!(
            "[Interface]\nPrivateKey = {}\nAddress = 10.64.0.2/32, fd00::2/128\n\
             [Peer]\nPublicKey = {}\nAllowedIPs = 0.0.0.0/0, ::/0\n\
             [Peer]\nPublicKey = {}\nAllowedIPs = 10.64.0.0/16, 2001:db8:64::/48\n",
            key(1),
            key(2),
            key(3),
        );
        let config = parse_wireguard_config(&config).expect("parse config");
        let routes = WireGuardRoutingTable::new(&config);

        assert_eq!(
            routes.peer_index_for_address("10.64.12.3".parse().unwrap()),
            Some(1)
        );
        assert_eq!(
            routes.peer_index_for_address("8.8.8.8".parse().unwrap()),
            Some(0)
        );
        assert_eq!(
            routes.peer_index_for_address("2001:db8:64::1".parse().unwrap()),
            Some(1)
        );
        assert_eq!(
            routes.peer_index_for_address("2001:4860::1".parse().unwrap()),
            Some(0)
        );
    }

    #[test]
    fn allowed_ip_route_rejects_addresses_outside_all_peer_prefixes() {
        let config = minimal_config().replace("0.0.0.0/0, ::/0", "10.64.0.0/16");
        let config = parse_wireguard_config(&config).expect("parse config");
        let routes = WireGuardRoutingTable::new(&config);

        assert_eq!(
            routes.peer_index_for_address("10.64.5.6".parse().unwrap()),
            Some(0)
        );
        assert_eq!(
            routes.peer_index_for_address("10.65.5.6".parse().unwrap()),
            None
        );
        assert_eq!(
            routes.peer_index_for_address("fd00::2".parse().unwrap()),
            None
        );
    }

    #[test]
    fn rejects_missing_or_invalid_required_values() {
        assert!(parse_wireguard_config("")
            .unwrap_err()
            .contains("PrivateKey"));
        assert!(parse_wireguard_config(
            "[Interface]\nPrivateKey = invalid\nAddress = 10.0.0.1/24\n[Peer]\nPublicKey = key\nAllowedIPs = 0.0.0.0/0"
        )
        .unwrap_err()
        .contains("32-byte base64 key"));
        assert!(
            parse_wireguard_config(&minimal_config().replace("10.64.0.2/32", "10.64.0.2/33"))
                .unwrap_err()
                .contains("prefix length")
        );
        assert!(parse_wireguard_config(
            &minimal_config().replace("DNS = 10.64.0.1", "DNS = router.local")
        )
        .unwrap_err()
        .contains("IP addresses"));
    }

    #[test]
    fn rejects_ambiguous_or_unsupported_configuration() {
        let duplicate_private_key =
            minimal_config().replace("Address =", &format!("PrivateKey = {}\nAddress =", key(4)));
        assert!(parse_wireguard_config(&duplicate_private_key)
            .unwrap_err()
            .contains("repeated"));
        assert!(parse_wireguard_config(&minimal_config().replace(
            "AllowedIPs =",
            "Endpoint = https://not-an-endpoint\nAllowedIPs ="
        ))
        .unwrap_err()
        .contains("invalid host"));
        assert!(parse_wireguard_config(
            &minimal_config().replace("[Interface]", "[Interface]\nPostUp = run-command")
        )
        .unwrap_err()
        .contains("not supported"));
    }

    #[test]
    fn enforces_input_size_limit_without_echoing_secrets() {
        let error = parse_wireguard_config(&"x".repeat(64 * 1024 + 1)).unwrap_err();
        assert!(error.contains("64 KiB"));
        assert!(!error.contains(&key(1)));
    }
}
