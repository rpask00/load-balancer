use crate::load_balancer::state::NodeId;
use clap::Parser;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

pub const FIRST_WORKER_PORT: u16 = 3000;
pub const MAX_WORKERS_COUNT: u16 = 1000;

#[derive(Parser, Debug, Clone)]
#[command(name = "load_balancer", about = "HTTP load balancer node")]
pub struct NodeConfig {
    #[arg(long, default_value_t = 1, help = "Unique id of this node in the cluster")]
    pub node_id: NodeId,

    #[arg(long, default_value_t = IpAddr::V4(Ipv4Addr::LOCALHOST), help = "Address this node listens on; its worker processes bind to it too. Must be a concrete address other nodes can reach")]
    pub host: IpAddr,

    #[arg(long, default_value_t = 1337, help = "Port for client traffic and the admin API")]
    pub port: u16,

    #[arg(long, default_value_t = 21001, help = "Internal port for Raft RPCs between nodes and cluster administration (`/raft/*`, `/cluster/*`)")]
    pub raft_port: u16,

    #[arg(long, value_name = "RAFT_ADDR", help = "Join the cluster reachable at this raft address (any member, e.g. 127.0.0.1:21001) instead of starting a new one-node cluster")]
    pub join: Option<SocketAddr>,

    #[arg(long, default_value_t = 25, help = "Number of worker processes started at boot")]
    pub workers: u16,

    #[arg(long, help = "Run without the TUI (logs also go to stderr); stop with Ctrl+C or SIGTERM")]
    pub headless: bool,

    #[arg(long, default_value = "tui.log", help = "Log file")]
    pub log_file: PathBuf,
}

impl NodeConfig {
    pub fn http_addr(&self) -> SocketAddr {
        SocketAddr::new(self.host, self.port)
    }

    pub fn raft_addr(&self) -> SocketAddr {
        SocketAddr::new(self.host, self.raft_port)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.host.is_unspecified() {
            return Err(format!(
                "--host {} is not a reachable address; use a concrete IP",
                self.host
            ));
        }
        let worker_ports = FIRST_WORKER_PORT..FIRST_WORKER_PORT.saturating_add(MAX_WORKERS_COUNT);
        for (flag, port) in [("--port", self.port), ("--raft-port", self.raft_port)] {
            if port == 0 {
                return Err(format!("{flag} must not be 0"));
            }
            if worker_ports.contains(&port) {
                return Err(format!(
                    "{flag} {port} collides with the worker port range {}..{}",
                    worker_ports.start, worker_ports.end
                ));
            }
        }
        if self.port == self.raft_port {
            return Err("--port and --raft-port must differ".into());
        }
        if self.workers > MAX_WORKERS_COUNT {
            return Err(format!("--workers must be at most {MAX_WORKERS_COUNT}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(args: &[&str]) -> NodeConfig {
        NodeConfig::try_parse_from(std::iter::once("load_balancer").chain(args.iter().copied()))
            .unwrap()
    }

    #[test]
    fn defaults_match_previous_behaviour() {
        let c = config(&[]);
        assert_eq!(c.node_id, 1);
        assert_eq!(c.http_addr(), "127.0.0.1:1337".parse().unwrap());
        assert_eq!(c.raft_addr(), "127.0.0.1:21001".parse().unwrap());
        assert_eq!(c.workers, 25);
        assert!(!c.headless);
        assert!(c.validate().is_ok());
    }

    #[test]
    fn rejects_invalid_settings() {
        assert!(config(&["--host", "0.0.0.0"]).validate().is_err());
        assert!(config(&["--port", "0"]).validate().is_err());
        assert!(config(&["--port", "3500"]).validate().is_err());
        assert!(config(&["--workers", "5000"]).validate().is_err());
        assert!(config(&["--raft-port", "1337"]).validate().is_err());
        assert!(config(&["--raft-port", "3001"]).validate().is_err());
        assert!(config(&["--node-id", "2", "--host", "127.0.0.2", "--port", "1338"])
            .validate()
            .is_ok());
    }
}
