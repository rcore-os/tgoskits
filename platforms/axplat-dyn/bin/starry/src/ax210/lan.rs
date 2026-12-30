//! One-shot LAN check. A private smoltcp DHCP client cannot select the wired
//! default route. The resulting address is never published as a system lease.
use alloc::{vec, vec::Vec};

use smoltcp::{
    iface::{Config, Interface, SocketHandle, SocketSet},
    phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken},
    socket::dhcpv4::{Event, Socket},
    time::Instant,
    wire::{ArpOperation, ArpPacket, ArpRepr, EthernetAddress, Ipv4Address},
};

#[derive(Default)]
struct Frames {
    rx: Option<Vec<u8>>,
    tx: Option<Vec<u8>>,
}

struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut Option<Vec<u8>>);

impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}
impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut bytes = vec![0; len];
        let value = f(&mut bytes);
        *self.0 = Some(bytes);
        value
    }
}
impl Device for Frames {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps
    }
    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> {
        Some((Rx(self.rx.take()?), Tx(&mut self.tx)))
    }
    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> {
        self.tx.is_none().then_some(Tx(&mut self.tx))
    }
}
fn now() -> Instant {
    Instant::from_millis(starry::clock::monotonic_time().as_millis() as i64)
}

pub(super) struct Lan {
    local: EthernetAddress,
    interface: Interface,
    sockets: SocketSet<'static>,
    handle: SocketHandle,
    frames: Frames,
    lease: Option<(Ipv4Address, Ipv4Address)>,
    verified: bool,
}

impl Lan {
    pub fn new(local: [u8; 6], seed: u64) -> Self {
        let local = EthernetAddress(local);
        let mut config = Config::new(local.into());
        config.random_seed = seed;
        let mut frames = Frames::default();
        let interface = Interface::new(config, &mut frames, now());
        let mut sockets = SocketSet::new(Vec::new());
        let handle = sockets.add(Socket::new());
        Self {
            local,
            interface,
            frames,
            sockets,
            handle,
            lease: None,
            verified: false,
        }
    }

    pub fn step(&mut self, frame: Option<Vec<u8>>) -> Option<Vec<u8>> {
        if let Some((ip, gateway)) = self.lease {
            let frame = frame?;
            if frame.get(..6)? != self.local.0 || frame.get(12..14)? != [8, 6] {
                return None;
            }
            let packet = ArpPacket::new_checked(frame.get(14..)?).ok()?;
            let ArpRepr::EthernetIpv4 {
                operation,
                source_hardware_addr,
                source_protocol_addr,
                target_hardware_addr,
                target_protocol_addr,
            } = ArpRepr::parse(&packet).ok()?
            else {
                return None;
            };
            if operation == ArpOperation::Reply
                && source_protocol_addr == gateway
                && target_protocol_addr == ip
                && source_hardware_addr.is_unicast()
                && source_hardware_addr.0 == frame[6..12]
                && target_hardware_addr == self.local
            {
                self.verified = true;
                log::info!("AX210 gateway ARP verified");
            }
            return None;
        }
        self.frames.rx = frame;
        self.interface
            .poll(now(), &mut self.frames, &mut self.sockets);
        if let Some(Event::Configured(config)) = self.sockets.get_mut::<Socket>(self.handle).poll()
        {
            let ip = config.address.address();
            log::info!("AX210 DHCP lease: {}", config.address);
            let gateway = config.router?;
            if !config.address.contains_addr(&gateway)
                || gateway == ip
                || gateway.is_unspecified()
                || gateway.is_multicast()
                || gateway.is_broadcast()
            {
                return None;
            }
            self.lease = Some((ip, gateway));
            let request = ArpRepr::EthernetIpv4 {
                operation: ArpOperation::Request,
                source_hardware_addr: self.local,
                source_protocol_addr: ip,
                target_hardware_addr: EthernetAddress([0; 6]),
                target_protocol_addr: gateway,
            };
            let mut eth = vec![0; 14 + request.buffer_len()];
            eth[..6].fill(0xff);
            eth[6..12].copy_from_slice(&self.local.0);
            eth[12..14].copy_from_slice(&[8, 6]);
            request.emit(&mut ArpPacket::new_unchecked(&mut eth[14..]));
            return Some(eth);
        }
        let output = self.frames.tx.take()?;
        log::info!("AX210 DHCP client generated {} bytes", output.len());
        // Restrict this diagnostic to DHCP and the explicit ARP request above.
        (output.get(12..14)? == [8, 0]
            && output.get(23) == Some(&17)
            && output.get(34..38)? == [0, 68, 0, 67])
        .then_some(output)
    }

    pub fn verified(&self) -> bool {
        self.verified
    }
}
