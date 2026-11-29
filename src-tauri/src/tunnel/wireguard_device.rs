use std::{
    collections::VecDeque,
    io,
    sync::atomic::{AtomicU64, Ordering},
};

use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};

const MAX_QUEUED_PACKETS: usize = 256;

#[allow(dead_code)]
pub(crate) struct WireGuardIpDevice {
    inbound: VecDeque<Vec<u8>>,
    outbound: VecDeque<Vec<u8>>,
    mtu: usize,
    transmit_errors: AtomicU64,
}

#[allow(dead_code)]
pub(crate) struct IpRxToken(Vec<u8>);

#[allow(dead_code)]
pub(crate) struct IpTxToken<'a> {
    queue: &'a mut VecDeque<Vec<u8>>,
    errors: &'a AtomicU64,
    mtu: usize,
}

#[allow(dead_code)]
impl WireGuardIpDevice {
    pub(crate) fn new(mtu: usize) -> io::Result<Self> {
        if !(576..=9000).contains(&mtu) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "userspace IP device MTU must be between 576 and 9000 bytes",
            ));
        }
        Ok(Self {
            inbound: VecDeque::new(),
            outbound: VecDeque::new(),
            mtu,
            transmit_errors: AtomicU64::new(0),
        })
    }

    pub(crate) fn inject(&mut self, packet: Vec<u8>) -> io::Result<()> {
        if packet.is_empty() || packet.len() > self.mtu {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "inbound IP packet exceeds the configured MTU",
            ));
        }
        if self.inbound.len() >= MAX_QUEUED_PACKETS {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "userspace IP receive queue is full",
            ));
        }
        self.inbound.push_back(packet);
        Ok(())
    }

    pub(crate) fn take_transmitted(&mut self) -> Option<Vec<u8>> {
        self.outbound.pop_front()
    }

    pub(crate) fn take_transmit_errors(&self) -> u64 {
        self.transmit_errors.swap(0, Ordering::Relaxed)
    }
}

impl Device for WireGuardIpDevice {
    type RxToken<'a>
        = IpRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = IpTxToken<'a>
    where
        Self: 'a;

    fn receive(
        &mut self,
        _timestamp: smoltcp::time::Instant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let mtu = self.mtu;
        let errors = &self.transmit_errors;
        let (inbound, outbound) = (&mut self.inbound, &mut self.outbound);
        let packet = inbound.pop_front()?;
        Some((
            IpRxToken(packet),
            IpTxToken {
                queue: outbound,
                errors,
                mtu,
            },
        ))
    }

    fn transmit(&mut self, _timestamp: smoltcp::time::Instant) -> Option<Self::TxToken<'_>> {
        if self.outbound.len() >= MAX_QUEUED_PACKETS {
            return None;
        }
        Some(IpTxToken {
            queue: &mut self.outbound,
            errors: &self.transmit_errors,
            mtu: self.mtu,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ip;
        capabilities.max_transmission_unit = self.mtu;
        capabilities
    }
}

impl RxToken for IpRxToken {
    fn consume<R, F>(self, receive: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        receive(&self.0)
    }
}

impl TxToken for IpTxToken<'_> {
    fn consume<R, F>(self, length: usize, transmit: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut packet = vec![0; length];
        let result = transmit(&mut packet);
        if length > self.mtu || self.queue.len() >= MAX_QUEUED_PACKETS {
            self.errors.fetch_add(1, Ordering::Relaxed);
        } else {
            self.queue.push_back(packet);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use smoltcp::{
        iface::{Config, Interface, SocketSet},
        wire::{HardwareAddress, IpAddress, IpCidr, Ipv4Address},
    };

    use super::*;

    fn packet() -> Vec<u8> {
        vec![
            0x45, 0, 0, 20, 0, 0, 0, 0, 64, 1, 0, 0, 10, 0, 0, 1, 10, 0, 0, 2,
        ]
    }

    #[test]
    fn device_queues_inner_ip_packets_for_smoltcp_and_wireguard() {
        let mut device = WireGuardIpDevice::new(1420).expect("create IP device");
        let expected = packet();

        device
            .inject(expected.clone())
            .expect("inject decrypted packet");
        let (rx, _tx) = device
            .receive(smoltcp::time::Instant::from_millis(0))
            .expect("receive token");
        rx.consume(|received| assert_eq!(received, expected));

        let tx = device
            .transmit(smoltcp::time::Instant::from_millis(0))
            .expect("transmit token");
        tx.consume(expected.len(), |buffer| buffer.copy_from_slice(&expected));
        assert_eq!(device.take_transmitted(), Some(expected));
    }

    #[test]
    fn device_bounds_receive_queue_and_rejects_invalid_mtu() {
        assert!(WireGuardIpDevice::new(575).is_err());
        assert!(WireGuardIpDevice::new(9001).is_err());
        let mut device = WireGuardIpDevice::new(1420).expect("create IP device");
        for _ in 0..MAX_QUEUED_PACKETS {
            device.inject(packet()).expect("fill receive queue");
        }

        assert_eq!(
            device.inject(packet()).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            device.inject(vec![0; 1421]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn oversized_smoltcp_transmissions_are_counted_and_not_queued() {
        let mut device = WireGuardIpDevice::new(576).expect("create IP device");
        let tx = device
            .transmit(smoltcp::time::Instant::from_millis(0))
            .expect("transmit token");
        tx.consume(577, |_| ());

        assert!(device.take_transmitted().is_none());
        assert_eq!(device.take_transmit_errors(), 1);
        assert_eq!(device.take_transmit_errors(), 0);
    }

    #[test]
    fn smoltcp_ip_interface_uses_configured_inner_address_and_device_mtu() {
        let mut device = WireGuardIpDevice::new(1420).expect("create IP device");
        let mut interface = Interface::new(
            Config::new(HardwareAddress::Ip),
            &mut device,
            smoltcp::time::Instant::from_millis(0),
        );
        interface.update_ip_addrs(|addresses| {
            addresses
                .push(IpCidr::new(
                    IpAddress::Ipv4(Ipv4Address::new(10, 0, 0, 1)),
                    32,
                ))
                .expect("set interface address");
        });
        let mut sockets = SocketSet::new(Vec::new());

        interface.poll(
            smoltcp::time::Instant::from_millis(1),
            &mut device,
            &mut sockets,
        );

        assert_eq!(interface.ip_addrs().len(), 1);
        assert_eq!(device.capabilities().max_transmission_unit, 1420);
    }
}
