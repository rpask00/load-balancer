pub static PORT: u16 = 1337;
pub static FIRST_WORKER_PORT: u16 = 3000;
pub static MAX_WORKERS_COUNT: u16 = 1000;

// Identity of this balancer node. Will become configurable once there are
// multiple nodes.
pub const NODE_ID: u64 = 1;
pub const NODE_HOST: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
