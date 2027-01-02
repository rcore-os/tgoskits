//! Reuse idle HTTP sockets without dropping a pending reset immediately.

use smoltcp::{
    iface::{SocketHandle, SocketSet},
    socket::tcp,
    time::{Duration, Instant},
};

pub(crate) const HTTP_PORT: u16 = 2999;

pub(crate) struct Listeners {
    handles: [SocketHandle; 2],
    reset_deadlines: [Option<Instant>; 2],
}

impl Listeners {
    pub(crate) fn new(handles: [SocketHandle; 2]) -> Self {
        Self {
            handles,
            reset_deadlines: [None; 2],
        }
    }

    pub(crate) fn handles(&self) -> [SocketHandle; 2] {
        self.handles
    }

    pub(crate) fn listen(
        &mut self,
        sockets: &mut SocketSet<'_>,
        active_tcp: Option<SocketHandle>,
        now: Instant,
    ) -> Result<(), tcp::ListenError> {
        for (handle, deadline) in self.handles.iter_mut().zip(&mut self.reset_deadlines) {
            // Resetting the current transaction would erase unacknowledged
            // response bytes and could assign its handle to a different peer.
            if Some(*handle) == active_tcp {
                continue;
            }
            let socket = sockets.get_mut::<tcp::Socket>(*handle);
            // A peer may close without sending a request. Release the listener
            // but keep queued requests from half-closed peers for HTTP.
            if socket.state() == tcp::State::CloseWait && !socket.can_recv() {
                socket.close();
            }
            rearm(sockets, handle, deadline, now)?;
        }
        if active_tcp.is_none()
            && sockets.get::<tcp::Socket>(self.handles[0]).is_listening()
            && sockets
                .get::<tcp::Socket>(self.handles[1])
                .remote_endpoint()
                .is_some()
        {
            // A listener also accepts a retransmitted SYN for another socket.
            // Prefer the existing peer tuple before falling back to a listener.
            self.promote(sockets, self.handles[1]);
        }
        Ok(())
    }

    pub(crate) fn promote(
        &mut self,
        sockets: &mut SocketSet<'_>,
        handle: SocketHandle,
    ) -> SocketHandle {
        if handle != self.handles[0] {
            // There is no borrowed Connection when slots are reordered. Moving
            // complete sockets retains their TCP state and owned packet buffers;
            // add() rebuilds only per-slot neighbor scheduling metadata.
            let first = sockets.remove(self.handles[0]);
            let second = sockets.remove(self.handles[1]);
            self.handles = [sockets.add(second), sockets.add(first)];
            self.reset_deadlines.swap(0, 1);
        }
        self.handles[0]
    }
}

fn rearm(
    sockets: &mut SocketSet<'_>,
    handle: &mut SocketHandle,
    deadline: &mut Option<Instant>,
    now: Instant,
) -> Result<(), tcp::ListenError> {
    let socket = sockets.get_mut::<tcp::Socket>(*handle);
    // Allow a neighbor discovery retry before abandoning an unsent RST.
    // Repeated ingress polls must not extend the original deadline.
    let pending = socket.state() == tcp::State::Closed && socket.remote_endpoint().is_some();
    if pending {
        let until = deadline.get_or_insert_with(|| now + Duration::from_secs(2));
        if now < *until {
            return Ok(());
        }
    }
    *deadline = None;
    if matches!(socket.state(), tcp::State::TimeWait | tcp::State::Closed) {
        socket.listen(HTTP_PORT)?;
        if pending {
            // listen() resets TCP, but SocketSet still suppresses egress
            // for the old neighbor. Reinsert the socket with fresh metadata.
            let listener = sockets.remove(*handle);
            *handle = sockets.add(listener);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use smoltcp::{
        iface::{Config, Interface},
        phy::{Loopback, Medium},
        wire::{EthernetAddress, IpCidr, Ipv4Address},
    };

    use super::*;

    #[test]
    fn unreachable_peer_does_not_pin_the_listener() {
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
            tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; 256]),
                tcp::SocketBuffer::new(vec![0; 256]),
            )
        };
        let server = sockets.add(socket());
        let spare = sockets.add(socket());
        sockets
            .get_mut::<tcp::Socket>(spare)
            .listen(HTTP_PORT)
            .unwrap();
        let mut listeners = Listeners::new([server, spare]);
        // Seed a real TCP tuple with no route to the old peer. An aborted
        // socket keeps this tuple while RST dispatch fails.
        let old = sockets.get_mut::<tcp::Socket>(server);
        old.connect(
            iface.context(),
            (Ipv4Address::new(10, 1, 0, 2), 50000),
            (addr, HTTP_PORT),
        )
        .unwrap();
        old.abort();
        iface.poll_egress(Instant::ZERO, &mut device, &mut sockets);
        listeners.listen(&mut sockets, None, Instant::ZERO).unwrap();

        // A request on the spare listener is promoted while the old RST
        // is still pending. The peer half-closes after sending its request.
        let peer = sockets.add(socket());
        sockets
            .get_mut::<tcp::Socket>(peer)
            .connect(iface.context(), (addr, HTTP_PORT), 50002)
            .unwrap();
        for ms in (10..=80).step_by(10) {
            iface.poll(Instant::from_millis(ms), &mut device, &mut sockets);
        }
        let request = sockets.get_mut::<tcp::Socket>(peer);
        assert_eq!(request.send_slice(b"x"), Ok(1));
        request.close();
        for ms in (90..=160).step_by(10) {
            iface.poll(Instant::from_millis(ms), &mut device, &mut sockets);
        }
        let active = listeners.promote(&mut sockets, spare);
        let [first, server] = listeners.handles();
        assert_eq!(active, first);
        let transaction = sockets.get_mut::<tcp::Socket>(active);
        assert_eq!(transaction.recv_slice(&mut [0; 1]), Ok(1));
        assert_eq!(transaction.state(), tcp::State::CloseWait);

        for ms in [1000, 1999, 2000] {
            let now = Instant::from_millis(ms);
            iface.poll_egress(now, &mut device, &mut sockets);
            assert!(
                sockets
                    .get::<tcp::Socket>(server)
                    .remote_endpoint()
                    .is_some()
            );
            listeners.listen(&mut sockets, Some(active), now).unwrap();
            assert_eq!(
                sockets.get::<tcp::Socket>(active).state(),
                tcp::State::CloseWait
            );
            assert_eq!(
                sockets.get::<tcp::Socket>(server).is_listening(),
                ms == 2000
            );
        }
        let client = sockets.add(socket());
        sockets
            .get_mut::<tcp::Socket>(client)
            .connect(iface.context(), (addr, HTTP_PORT), 50001)
            .unwrap();
        for ms in (2010..=2080).step_by(10) {
            iface.poll(Instant::from_millis(ms), &mut device, &mut sockets);
        }
        assert_eq!(
            sockets.get::<tcp::Socket>(server).state(),
            tcp::State::Established
        );
    }
}
