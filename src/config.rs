use crate::load_balancer::state::NodeId;
use clap::Parser;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

// Cluster-wide settings. They feed the deterministic state machine (port
// assignment in `LbState::apply`), so every node must use the same values;
// that's why they are constants and not per-node flags.
pub const FIRST_WORKER_PORT: u16 = 3000;
pub const MAX_WORKERS_COUNT: u16 = 1000;

/// Per-node settings.
#[derive(Parser, Debug, Clone)]
#[command(name = "load_balancer", about = "HTTP load balancer node")]
pub struct NodeConfig {
    /// Unique id of this node in the cluster
    #[arg(long, default_value_t = 1)]
    pub node_id: NodeId,

    /// Address this node listens on; its worker processes bind to it too.
    /// Must be a concrete address other nodes can reach.
    #[arg(long, default_value_t = IpAddr::V4(Ipv4Addr::LOCALHOST))]
    pub host: IpAddr,

    /// Port for client traffic and the admin API
    #[arg(long, default_value_t = 1337)]
    pub port: u16,

    /// Number of worker processes started at boot
    #[arg(long, default_value_t = 25)]
    pub workers: u16,

    /// Run without the TUI (logs also go to stderr); stop with Ctrl+C or SIGTERM
    #[arg(long)]
    pub headless: bool,

    /// Log file
    #[arg(long, default_value = "tui.log")]
    pub log_file: PathBuf,
}

impl NodeConfig {
    pub fn http_addr(&self) -> SocketAddr {
        SocketAddr::new(self.host, self.port)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.host.is_unspecified() {
            return Err(format!(
                "--host {} is not a reachable address; use a concrete IP",
                self.host
            ));
        }
        if self.port == 0 {
            return Err("--port must not be 0".into());
        }
        let worker_ports = FIRST_WORKER_PORT..FIRST_WORKER_PORT.saturating_add(MAX_WORKERS_COUNT);
        if worker_ports.contains(&self.port) {
            return Err(format!(
                "--port {} collides with the worker port range {}..{}",
                self.port, worker_ports.start, worker_ports.end
            ));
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
        assert!(config(&["--node-id", "2", "--host", "127.0.0.2", "--port", "1338"])
            .validate()
            .is_ok());
    }
}
