//! Distinguish an idle TCP stream from orderly EOF and transport failure.
use smoltcp::socket::tcp::{RecvError, Socket};

pub(crate) fn read(socket: &mut Socket<'_>, buf: &mut [u8]) -> Result<Option<usize>, RecvError> {
    match socket.recv_slice(buf) {
        Ok(0) => Ok(None),
        Ok(count) => Ok(Some(count)),
        Err(RecvError::Finished) => Ok(Some(0)),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use smoltcp::{
        iface::{Config, Interface, SocketSet},
        phy::{Loopback, Medium},
        socket::tcp::SocketBuffer,
        time::Instant,
        wire::{EthernetAddress, IpCidr, Ipv4Address},
    };

    use super::*;

    #[test]
    fn partial_upload_distinguishes_fin_and_rst() {
        for reset in [false, true] {
            let mut device = Loopback::new(Medium::Ethernet);
            let mut iface = Interface::new(
                Config::new(EthernetAddress([2, 0, 0, 0, 0, 1]).into()),
                &mut device,
                Instant::ZERO,
            );
            let addr = Ipv4Address::new(10, 0, 0, 1);
            iface.update_ip_addrs(|ips| ips.push(IpCidr::new(addr.into(), 24)).unwrap());
            let mut sockets = SocketSet::new(vec![]);
            let socket = || {
                Socket::new(
                    SocketBuffer::new(vec![0; 256]),
                    SocketBuffer::new(vec![0; 256]),
                )
            };
            let server = sockets.add(socket());
            let client = sockets.add(socket());
            sockets.get_mut::<Socket>(server).listen(2999).unwrap();
            sockets
                .get_mut::<Socket>(client)
                .connect(iface.context(), (addr, 2999), 50000)
                .unwrap();
            let mut tick = 0i64;
            let mut pump = |sockets: &mut SocketSet<'_>| {
                for _ in 0..8 {
                    tick += 10;
                    iface.poll(Instant::from_millis(tick), &mut device, sockets);
                }
            };
            pump(&mut sockets);
            let mut buf = [0; 8];
            assert_eq!(read(sockets.get_mut(server), &mut buf), Ok(None));
            sockets
                .get_mut::<Socket>(client)
                .send_slice(b"body")
                .unwrap();
            pump(&mut sockets);
            assert_eq!(read(sockets.get_mut(server), &mut buf), Ok(Some(4)));
            let peer = sockets.get_mut::<Socket>(client);
            if reset {
                peer.abort();
            } else {
                peer.close();
            }
            pump(&mut sockets);
            let expected = if reset {
                Err(RecvError::InvalidState)
            } else {
                Ok(Some(0))
            };
            assert_eq!(read(sockets.get_mut(server), &mut buf), expected);
        }
    }
}
