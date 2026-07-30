//! End-to-end test of a 3-node cluster: real `load_balancer` and `lb_worker`
//! processes on 127.0.0.11-13 (Linux routes all of 127.0.0.0/8 to `lo`).
//!
//! Ignored by default because it starts 6 processes and takes ~15 s:
//!
//! ```text
//! cargo test --test cluster -- --ignored
//! ```
#![cfg(target_os = "linux")]

use serde_json::Value;
use std::future::Future;
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const HTTP_PORT: u16 = 18080;
const RAFT_PORT: u16 = 28080;
const IDS: [u64; 3] = [1, 2, 3];

fn host(id: u64) -> String {
    format!("127.0.0.{}", 10 + id)
}

/// A node process. Stopped with SIGTERM (graceful) when dropped.
struct Node {
    id: u64,
    child: Option<Child>,
}

impl Node {
    fn start(id: u64, join: Option<u64>, log_dir: &Path) -> Node {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_load_balancer"));
        cmd.args(["--headless", "--workers", "1"])
            .args(["--node-id", &id.to_string(), "--host", &host(id)])
            .args(["--port", &HTTP_PORT.to_string(), "--raft-port", &RAFT_PORT.to_string()])
            .arg("--log-file")
            .arg(log_dir.join(format!("node{id}.log")))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(target) = join {
            cmd.args(["--join", &format!("{}:{RAFT_PORT}", host(target))]);
        }
        Node {
            id,
            child: Some(cmd.spawn().expect("failed to start load_balancer")),
        }
    }

    /// SIGKILL: a crash, nothing is cleaned up by the node itself.
    fn crash(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// SIGTERM and wait; returns whether it exited successfully.
    fn stop(&mut self) -> bool {
        let Some(mut child) = self.child.take() else {
            return true;
        };
        let _ = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                return status.success();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
        false
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Client(reqwest::Client);

impl Client {
    async fn send(&self, req: reqwest::RequestBuilder) -> Option<(u16, Value)> {
        let response = req.send().await.ok()?;
        let status = response.status().as_u16();
        let bytes = response.bytes().await.ok()?;
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
        Some((status, body))
    }

    async fn cluster(&self, id: u64, path: &str) -> Option<Value> {
        let url = format!("http://{}:{RAFT_PORT}/cluster/{path}", host(id));
        self.send(self.0.get(url)).await.map(|(_, body)| body)
    }

    async fn state(&self, id: u64) -> Option<Value> {
        self.cluster(id, "state").await
    }

    async fn leader(&self, id: u64) -> Option<u64> {
        self.cluster(id, "metrics").await?["current_leader"].as_u64()
    }

    async fn set_strategy(&self, id: u64, strategy: &str) -> Option<u16> {
        let url = format!("http://{}:{HTTP_PORT}/strategy", host(id));
        let body = format!(r#"{{"strategy": "{strategy}"}}"#);
        self.send(self.0.post(url).body(body)).await.map(|(status, _)| status)
    }

    async fn proxy(&self, id: u64) -> Option<(u16, Value)> {
        self.send(self.0.get(format!("http://{}:{HTTP_PORT}/hello", host(id))))
            .await
    }
}

/// Polls `check` until it returns true or `timeout` passes.
async fn eventually<F, Fut>(timeout: Duration, mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if check().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

fn workers_by_owner(state: &Value) -> Vec<(u64, String)> {
    let mut workers: Vec<(u64, String)> = state["workers"]
        .as_object()
        .map(|workers| {
            workers
                .values()
                .map(|w| {
                    let owner = w["kind"]["Managed"]["owner"].as_u64().unwrap_or(0);
                    (owner, w["addr"].as_str().unwrap_or_default().to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    workers.sort();
    workers
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "starts a 3-node cluster on 127.0.0.11-13; run with --ignored"]
async fn three_node_cluster() {
    for id in IDS {
        for port in [HTTP_PORT, RAFT_PORT] {
            let addr: SocketAddr = format!("{}:{port}", host(id)).parse().unwrap();
            assert!(
                TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err(),
                "{addr} is already in use"
            );
        }
    }

    let log_dir = std::env::temp_dir().join(format!("lb-cluster-test-{}", std::process::id()));
    std::fs::create_dir_all(&log_dir).unwrap();
    let client = Client(
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap(),
    );

    // Node 1 bootstraps; node 3 joins through node 2 (redirected to the leader).
    let mut nodes = vec![Node::start(1, None, &log_dir)];
    assert!(
        eventually(Duration::from_secs(10), || async { client.leader(1).await == Some(1) }).await,
        "node 1 didn't become leader"
    );
    nodes.push(Node::start(2, Some(1), &log_dir));
    nodes.push(Node::start(3, Some(2), &log_dir));

    // 1. Every node has the same registry: one worker owned by each node,
    //    listening on that node's host.
    let expected: Vec<(u64, String)> = IDS.iter().map(|&id| (id, format!("{}:3000", host(id)))).collect();
    let same_registry = eventually(Duration::from_secs(30), || async {
        let mut all = true;
        for id in IDS {
            all &= client.state(id).await.as_ref().map(workers_by_owner) == Some(expected.clone());
        }
        all
    })
    .await;
    assert!(same_registry, "registries didn't converge: {:?}", client.state(1).await);

    let voters = client.cluster(1, "metrics").await.unwrap()["membership_config"]["membership"]["configs"].clone();
    assert_eq!(voters, serde_json::json!([[1, 2, 3]]));

    // 2. Any node proxies to the shared workers.
    for id in IDS {
        let (status, body) = client.proxy(id).await.expect("proxy request failed");
        assert_eq!(status, 200, "proxy via node {id}: {body}");
    }

    // 3. A change made on a follower applies everywhere.
    let leader = client.leader(1).await.unwrap();
    let follower = IDS.into_iter().find(|&id| id != leader).unwrap();
    assert_eq!(client.set_strategy(follower, "Round Robin").await, Some(200));
    let applied = eventually(Duration::from_secs(5), || async {
        let mut all = true;
        for id in IDS {
            let state = client.state(id).await.unwrap_or_default();
            all &= state["policy"] == "RoundRobin" && state["auto_strategy"] == false;
        }
        all
    })
    .await;
    assert!(applied, "strategy change didn't reach every node");

    // 4. The leader crashes: the others elect a new one and keep accepting
    //    changes.
    nodes.iter_mut().find(|n| n.id == leader).unwrap().crash();
    let rest: Vec<u64> = IDS.into_iter().filter(|&id| id != leader).collect();
    let new_leader = eventually(Duration::from_secs(15), || async {
        let a = client.leader(rest[0]).await;
        a.is_some_and(|l| rest.contains(&l)) && client.leader(rest[1]).await == a
    })
    .await;
    assert!(new_leader, "no new leader after the crash");

    assert_eq!(client.set_strategy(rest[1], "Least Load").await, Some(200));
    // Followers apply a committed entry on the next heartbeat, so wait.
    let applied = eventually(Duration::from_secs(5), || async {
        let mut all = true;
        for id in &rest {
            all &= client.state(*id).await.unwrap_or_default()["policy"] == "LeastLoad";
        }
        all
    })
    .await;
    assert!(applied, "change after the failover didn't reach both nodes");

    // 5. A follower shut down gracefully takes its worker out of the
    //    registry. (Not the leader: with one node already gone, the last
    //    node would have no majority left to learn about the final commit.)
    let remaining = client.leader(rest[0]).await.unwrap();
    let stopping = rest.iter().copied().find(|&id| id != remaining).unwrap();
    let pos = nodes.iter().position(|n| n.id == stopping).unwrap();
    assert!(nodes[pos].stop(), "node {stopping} didn't exit cleanly");
    let owners = || async {
        workers_by_owner(&client.state(remaining).await.unwrap_or_default())
            .into_iter()
            .map(|(owner, _)| owner)
            .collect::<Vec<u64>>()
    };
    let removed = eventually(Duration::from_secs(5), || async {
        let owners = owners().await;
        !owners.contains(&stopping) && owners.contains(&remaining)
    })
    .await;
    assert!(removed, "worker of node {stopping} still registered: {:?}", owners().await);

    for node in &mut nodes {
        assert!(node.stop(), "node {} didn't exit cleanly", node.id);
    }
    let _ = std::fs::remove_dir_all(&log_dir);
}

