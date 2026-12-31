//! Ownership transfer between the boot thread, interface workers and callers.
//!
//! Each worker keeps its own list of namespaces and owns their assigned links.
//! Registration moves the service once. Neither commands nor packet delivery
//! lend callers the router, a device port or its DHCP state.

use concurrent_queue::ConcurrentQueue;

use super::*;
use crate::command::Commands;

struct Egress {
    dev: usize,
    hop: IpAddr,
    packet: Vec<u8>,
}

pub(super) struct Port {
    index: usize,
    commands: Commands<Service>,
    // Loopback-only namespaces never need a physical egress FIFO.
    egress: OnceLock<ConcurrentQueue<Egress>>,
}

impl Port {
    pub(super) fn new(index: usize) -> Self {
        Self {
            index,
            commands: Commands::new(),
            egress: OnceLock::new(),
        }
    }

    pub(super) fn submit<R: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Service) -> NetResult<R> + Send + 'static,
    ) -> NetResult<R> {
        if SHUTDOWN_STARTED.load(Ordering::Acquire) {
            return Err(NetError::BadState);
        }
        self.commands.submit(operation, || schedule(self.index))
    }

    pub(super) fn transmit(&self, dev: usize, hop: IpAddr, packet: Vec<u8>) -> bool {
        let queue = self.egress.call_once(|| ConcurrentQueue::bounded(128));
        if queue.push(Egress { dev, hop, packet }).is_err() {
            return false;
        }
        schedule(self.index);
        true
    }

    fn dispatch(&self, service: &mut Service) -> bool {
        let more = self.commands.dispatch(service, POLL_BATCH);
        let Some(queue) = self.egress.get() else {
            return more;
        };
        for _ in 0..POLL_BATCH {
            let Ok(packet) = queue.pop() else { break };
            service
                .router
                .enqueue_on_device(packet.dev, packet.hop, packet.packet);
        }
        more || !queue.is_empty()
    }

    fn close(&self) {
        self.commands.close();
    }
}

struct OwnedSpace {
    ns: Weak<NetworkNamespace>,
    service: Service,
    index: usize,
}

impl Drop for OwnedSpace {
    fn drop(&mut self) {
        if let Some(ns) = self.ns.upgrade() {
            ns.ports[self.index].close();
        }
    }
}

static INCOMING: OnceLock<Vec<ConcurrentQueue<OwnedSpace>>> = OnceLock::new();

pub(super) fn prepare(count: usize) {
    INCOMING.call_once(|| (0..count).map(|_| ConcurrentQueue::unbounded()).collect());
}

pub(super) fn register(ns: &Arc<NetworkNamespace>, service: Service) {
    let Some(incoming) = INCOMING.get() else {
        // A build without networking may still expose namespace metadata.
        // There is no worker to service requests in that configuration.
        for port in &ns.ports {
            port.close();
        }
        return;
    };
    for (index, service) in service
        .partition(&ns.owners, ns.shards.len())
        .into_iter()
        .enumerate()
    {
        let space = OwnedSpace {
            ns: Arc::downgrade(ns),
            service,
            index,
        };
        if incoming[index].push(space).is_ok() {
            schedule(index);
        }
    }
}

pub(crate) fn spawn(
    index: usize,
    cpu: usize,
    worker: &'static ProtocolPollRuntime,
) -> ax_task::thread::ThreadHandle {
    let mut set = ax_task::sched::CpuSet::empty(ax_percpu::cpu_num());
    assert!(set.insert(ax_task::sched::CpuId::new(cpu as u32)));
    let name = if index == 0 {
        "net-protocol".to_owned()
    } else {
        format!("net-flow-{cpu}")
    };
    let (ready, affinity) = async_channel::bounded(1);
    let thread = ax_task::thread::ThreadBuilder::new(name)
        .affinity(set)
        .spawn(move || {
            let actual = ax_percpu::this_cpu_id();
            if ready.try_send(actual).is_ok() && actual == cpu {
                run(index, worker);
            }
        })
        .expect("spawn network protocol owner");
    assert_eq!(
        ax_task::executor::block_on(affinity.recv()).expect("protocol owner exited"),
        cpu,
        "network protocol owner ran on the wrong CPU"
    );
    thread
}

fn run(index: usize, worker: &ProtocolPollRuntime) {
    let incoming = &INCOMING.get().expect("network workers initialized")[index];
    let mut spaces = Vec::new();
    let mut budget = ProtocolPollBudget::new(ax_time::monotonic_time_nanos());
    loop {
        worker.begin_cycle();
        while let Ok(space) = incoming.pop() {
            spaces.push(space);
        }
        let mut next = None;
        let mut more = false;
        spaces.retain_mut(|space| {
            let Some(ns) = space.ns.upgrade() else {
                return false;
            };
            let service = &mut space.service;
            more |= ns.ports[index].dispatch(service);
            more |= service.poll(|id, bytes| ns.receive(id, Cow::Borrowed(bytes)));
            let fragments = if index == 0 {
                let mut stack = ns.fragments.lock();
                stack.advance(service::now(), 0);
                stack.next_deadline()
            } else {
                None
            };
            let flow = ns.drive(index);
            next = next
                .into_iter()
                .chain(fragments)
                .chain(flow)
                .chain(service.deadline())
                .min();
            true
        });
        if index == 0 {
            drain_deferred_poll_wakes();
        }
        if worker.stopped() {
            // Close before draining so concurrent registrations are either
            // observed here or rejected by the queue. Both paths drop them.
            incoming.close();
            while incoming.pop().is_ok() {}
            return;
        }
        if let Some(reason) = budget.consume(ax_time::monotonic_time_nanos()) {
            observe::PROTO_YIELD.report(|| observe::ProtoYieldReport {
                owner_cpu: ax_percpu::this_cpu_id(),
                reason,
                work_pending: more,
            });
            yield_network_thread();
            budget.reset(ax_time::monotonic_time_nanos());
        }
        if !more {
            worker.wait(next);
        }
    }
}
