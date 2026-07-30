use crate::config::{FIRST_WORKER_PORT, MAX_WORKERS_COUNT};
use crate::load_balancer::strategy::LoadBalancingPolicy;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, SocketAddr};

pub type WorkerId = u64;
pub type NodeId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerLifecycle {
    Active,
    Draining,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerKind {
    /// An `lb_worker` process started and stopped by the node `owner`.
    /// Every other node only routes traffic to it.
    Managed { owner: NodeId },
    /// An endpoint started by someone else; no node manages its process.
    External,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSpec {
    pub name: String,
    pub addr: SocketAddr,
    pub num_threads: u8,
    pub kind: WorkerKind,
    pub lifecycle: WorkerLifecycle,
}

impl WorkerSpec {
    pub fn is_owned_by(&self, node: NodeId) -> bool {
        self.kind == WorkerKind::Managed { owner: node }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LbState {
    pub policy: LoadBalancingPolicy,
    pub auto_strategy: bool,
    pub workers: BTreeMap<WorkerId, WorkerSpec>,
    next_worker_id: WorkerId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    SetStrategy(LoadBalancingPolicy),
    AutoStrategy(LoadBalancingPolicy),
    EnableAutoStrategy,
    /// For managed workers `host` is the owner node's address and `port` may be
    /// omitted (the lowest free port on that host is assigned). External
    /// workers need an explicit port.
    AddWorker {
        name: String,
        num_threads: u8,
        kind: WorkerKind,
        host: IpAddr,
        port: Option<u16>,
    },
    CloseWorker(WorkerId),
    RemoveWorker(WorkerId),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandResponse {
    Done,
    WorkerAdded { id: WorkerId, addr: SocketAddr },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandError {
    NoFreePort,
    AddressInUse(SocketAddr),
    InvalidPort(u16),
    PortRequired,
    InvalidThreadCount(u8),
    UnknownWorker(WorkerId),
    WorkerNotDraining(WorkerId),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommandError::NoFreePort => write!(f, "no free worker ports left"),
            CommandError::AddressInUse(addr) => write!(f, "{addr} is already in use"),
            CommandError::InvalidPort(port) => write!(f, "port {port} cannot be used"),
            CommandError::PortRequired => write!(f, "external workers need a port"),
            CommandError::InvalidThreadCount(n) => write!(f, "invalid thread count: {n}"),
            CommandError::UnknownWorker(id) => write!(f, "unknown worker {id}"),
            CommandError::WorkerNotDraining(id) => {
                write!(f, "worker {id} must be closed before it can be removed")
            }
        }
    }
}

impl std::error::Error for CommandError {}

/// Short form for logs (required by openraft for log payloads).
impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::SetStrategy(policy) => write!(f, "SetStrategy({policy})"),
            Command::AutoStrategy(policy) => write!(f, "AutoStrategy({policy})"),
            Command::EnableAutoStrategy => write!(f, "EnableAutoStrategy"),
            Command::AddWorker {
                name, kind, host, port, ..
            } => {
                let port = port.map_or("auto".to_string(), |p| p.to_string());
                write!(f, "AddWorker({name}, {kind:?}, {host}:{port})")
            }
            Command::CloseWorker(id) => write!(f, "CloseWorker({id})"),
            Command::RemoveWorker(id) => write!(f, "RemoveWorker({id})"),
        }
    }
}

impl LbState {
    pub fn new(policy: LoadBalancingPolicy) -> Self {
        Self {
            policy,
            auto_strategy: true,
            workers: BTreeMap::new(),
            next_worker_id: 1,
        }
    }

    pub fn active_workers(&self) -> impl Iterator<Item = (&WorkerId, &WorkerSpec)> {
        self.workers
            .iter()
            .filter(|(_, spec)| spec.lifecycle == WorkerLifecycle::Active)
    }

    pub fn apply(&mut self, command: Command) -> Result<CommandResponse, CommandError> {
        match command {
            Command::SetStrategy(policy) => {
                self.policy = policy;
                self.auto_strategy = false;
            }
            Command::AutoStrategy(policy) => {
                if self.auto_strategy {
                    self.policy = policy;
                }
            }
            Command::EnableAutoStrategy => self.auto_strategy = true,
            Command::AddWorker {
                name,
                num_threads,
                kind,
                host,
                port,
            } => return self.add_worker(name, num_threads, kind, host, port),
            Command::CloseWorker(id) => {
                let spec = self
                    .workers
                    .get_mut(&id)
                    .ok_or(CommandError::UnknownWorker(id))?;
                spec.lifecycle = WorkerLifecycle::Draining;
            }
            Command::RemoveWorker(id) => {
                let spec = self.workers.get(&id).ok_or(CommandError::UnknownWorker(id))?;
                if spec.lifecycle != WorkerLifecycle::Draining {
                    return Err(CommandError::WorkerNotDraining(id));
                }
                self.workers.remove(&id);
            }
        }

        Ok(CommandResponse::Done)
    }

    fn add_worker(
        &mut self,
        name: String,
        num_threads: u8,
        kind: WorkerKind,
        host: IpAddr,
        port: Option<u16>,
    ) -> Result<CommandResponse, CommandError> {
        if num_threads == 0 {
            return Err(CommandError::InvalidThreadCount(num_threads));
        }

        let port = match (kind, port) {
            // Ports used by the balancer nodes themselves are per-node settings,
            // so they are checked by the proposing node, not here.
            (_, Some(0)) => return Err(CommandError::InvalidPort(0)),
            (_, Some(port)) => port,
            (WorkerKind::Managed { .. }, None) => {
                self.lowest_free_port(host).ok_or(CommandError::NoFreePort)?
            }
            (WorkerKind::External, None) => return Err(CommandError::PortRequired),
        };

        let addr = SocketAddr::new(host, port);
        if self.addr_in_use(addr) {
            return Err(CommandError::AddressInUse(addr));
        }

        let id = self.next_worker_id;
        self.next_worker_id += 1;
        self.workers.insert(
            id,
            WorkerSpec {
                name,
                addr,
                num_threads,
                kind,
                lifecycle: WorkerLifecycle::Active,
            },
        );

        Ok(CommandResponse::WorkerAdded { id, addr })
    }

    fn addr_in_use(&self, addr: SocketAddr) -> bool {
        self.workers.values().any(|spec| spec.addr == addr)
    }

    fn lowest_free_port(&self, host: IpAddr) -> Option<u16> {
        (FIRST_WORKER_PORT..FIRST_WORKER_PORT.saturating_add(MAX_WORKERS_COUNT))
            .find(|&port| !self.addr_in_use(SocketAddr::new(host, port)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const HOST_A: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    const HOST_B: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

    fn managed(owner: NodeId, host: IpAddr, port: Option<u16>) -> Command {
        Command::AddWorker {
            name: "w".into(),
            num_threads: 4,
            kind: WorkerKind::Managed { owner },
            host,
            port,
        }
    }

    fn external(host: IpAddr, port: Option<u16>) -> Command {
        Command::AddWorker {
            name: "ext".into(),
            num_threads: 4,
            kind: WorkerKind::External,
            host,
            port,
        }
    }

    fn added(id: WorkerId, host: IpAddr, port: u16) -> Result<CommandResponse, CommandError> {
        Ok(CommandResponse::WorkerAdded { id, addr: SocketAddr::new(host, port) })
    }

    #[test]
    fn same_commands_give_same_state() {
        let commands = vec![
            managed(1, HOST_A, None),
            managed(2, HOST_B, Some(5000)),
            external(HOST_B, Some(8080)),
            Command::SetStrategy(LoadBalancingPolicy::LeastLoad),
            Command::CloseWorker(1),
            Command::RemoveWorker(1),
            managed(1, HOST_A, None),
        ];

        let mut a = LbState::new(LoadBalancingPolicy::RoundRobin);
        let mut b = LbState::new(LoadBalancingPolicy::RoundRobin);
        for command in commands {
            assert_eq!(a.apply(command.clone()), b.apply(command));
        }
        assert_eq!(a, b);
    }

    #[test]
    fn assigns_lowest_free_port_per_host_and_reuses_freed_ports() {
        let mut state = LbState::new(LoadBalancingPolicy::RoundRobin);
        assert_eq!(state.apply(managed(1, HOST_A, None)), added(1, HOST_A, FIRST_WORKER_PORT));
        assert_eq!(state.apply(managed(1, HOST_A, None)), added(2, HOST_A, FIRST_WORKER_PORT + 1));
        // Another host has its own port range.
        assert_eq!(state.apply(managed(2, HOST_B, None)), added(3, HOST_B, FIRST_WORKER_PORT));

        state.apply(Command::CloseWorker(1)).unwrap();
        state.apply(Command::RemoveWorker(1)).unwrap();

        // Port is reused, id is not.
        assert_eq!(state.apply(managed(1, HOST_A, None)), added(4, HOST_A, FIRST_WORKER_PORT));
    }

    #[test]
    fn rejects_bad_addresses_and_thread_counts() {
        let mut state = LbState::new(LoadBalancingPolicy::RoundRobin);
        state.apply(managed(1, HOST_A, Some(4000))).unwrap();

        let taken = SocketAddr::new(HOST_A, 4000);
        assert_eq!(state.apply(managed(1, HOST_A, Some(4000))), Err(CommandError::AddressInUse(taken)));
        assert_eq!(state.apply(external(HOST_A, Some(4000))), Err(CommandError::AddressInUse(taken)));
        assert_eq!(state.apply(managed(1, HOST_A, Some(0))), Err(CommandError::InvalidPort(0)));
        assert_eq!(state.apply(external(HOST_A, None)), Err(CommandError::PortRequired));
        assert_eq!(
            state.apply(Command::AddWorker {
                name: "w".into(),
                num_threads: 0,
                kind: WorkerKind::External,
                host: HOST_B,
                port: Some(1),
            }),
            Err(CommandError::InvalidThreadCount(0))
        );
        assert_eq!(state.workers.len(), 1);

        // Same port on a different host is fine.
        assert!(state.apply(managed(2, HOST_B, Some(4000))).is_ok());
    }

    #[test]
    fn ownership() {
        let mut state = LbState::new(LoadBalancingPolicy::RoundRobin);
        state.apply(managed(1, HOST_A, None)).unwrap();
        state.apply(external(HOST_B, Some(8080))).unwrap();

        assert!(state.workers[&1].is_owned_by(1));
        assert!(!state.workers[&1].is_owned_by(2));
        assert!(!state.workers[&2].is_owned_by(1));
    }

    #[test]
    fn remove_requires_draining() {
        let mut state = LbState::new(LoadBalancingPolicy::RoundRobin);
        state.apply(managed(1, HOST_A, None)).unwrap();

        assert_eq!(state.apply(Command::RemoveWorker(1)), Err(CommandError::WorkerNotDraining(1)));
        assert_eq!(state.apply(Command::RemoveWorker(9)), Err(CommandError::UnknownWorker(9)));

        state.apply(Command::CloseWorker(1)).unwrap();
        state.apply(Command::CloseWorker(1)).unwrap(); // idempotent
        assert_eq!(state.apply(Command::RemoveWorker(1)), Ok(CommandResponse::Done));
        assert!(state.workers.is_empty());
    }

    #[test]
    fn auto_strategy_respects_manual_choice() {
        let mut state = LbState::new(LoadBalancingPolicy::RoundRobin);

        state.apply(Command::AutoStrategy(LoadBalancingPolicy::LeastLoad)).unwrap();
        assert_eq!(state.policy, LoadBalancingPolicy::LeastLoad);

        state.apply(Command::SetStrategy(LoadBalancingPolicy::LeastConnections)).unwrap();
        state.apply(Command::AutoStrategy(LoadBalancingPolicy::RoundRobin)).unwrap();
        assert_eq!(state.policy, LoadBalancingPolicy::LeastConnections);
        assert!(!state.auto_strategy);

        state.apply(Command::EnableAutoStrategy).unwrap();
        state.apply(Command::AutoStrategy(LoadBalancingPolicy::RoundRobin)).unwrap();
        assert_eq!(state.policy, LoadBalancingPolicy::RoundRobin);
    }
}
