use crate::load_balancer::state::{WorkerId, WorkerKind, WorkerSpec};
use axum::body::Body;
use axum::http::{Request, Response, Uri, Version};
use color_eyre::eyre::eyre;
use hyper::body::Incoming;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use strum::Display;
use tokio::task::spawn_blocking;

const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Runtime handle of a worker: an HTTP endpoint, plus the child process when
/// this node is the one that runs it.
pub struct Worker {
    pub id: WorkerId,
    pub name: String,
    pub status: RwLock<WorkerStatus>,
    pub addr: SocketAddr,
    pub kind: WorkerKind,
    client: Client<HttpConnector, Body>,
    pub num_threads: u8,
    process: Option<Arc<RwLock<Child>>>,
}

#[derive(Display, PartialEq, Copy, Clone)]
pub enum WorkerStatus {
    Running,
    Closing,
    Closed,
    NotResponding,
    Unknown,
}

impl Worker {
    /// With `spawn_process`, starts an `lb_worker` process listening on
    /// `spec.addr`; otherwise only connects to the address.
    pub fn new(id: WorkerId, spec: &WorkerSpec, spawn_process: bool) -> color_eyre::Result<Self> {
        let connector = HttpConnector::new();
        let client = Client::builder(TokioExecutor::new()).build(connector);

        let process = if spawn_process {
            Some(Arc::new(RwLock::new(spawn_worker_process(spec)?)))
        } else {
            None
        };

        Ok(Worker {
            id,
            name: spec.name.clone(),
            addr: spec.addr,
            kind: spec.kind,
            num_threads: spec.num_threads,
            client,
            status: RwLock::new(WorkerStatus::Running),
            process,
        })
    }

    pub fn has_process(&self) -> bool {
        self.process.is_some()
    }

    /// Forwards a client request to this worker: same method, headers, path
    /// and query, with the URI pointed at the worker's address.
    pub async fn forward(&self, req: Request<Body>) -> color_eyre::Result<Response<Incoming>> {
        let (mut parts, body) = req.into_parts();

        let path_and_query = parts.uri.path_and_query().map_or("/", |pq| pq.as_str());
        parts.uri = Uri::try_from(format!("http://{}{}", self.addr, path_and_query))?;
        parts.version = Version::HTTP_11;

        Ok(self.client.request(Request::from_parts(parts, body)).await?)
    }

    fn set_status(&self, status: WorkerStatus) -> color_eyre::Result<()> {
        let mut status_guard = self.status.write().map_err(|e| eyre!(e.to_string()))?;
        *status_guard = status;
        Ok(())
    }

    pub fn status(&self) -> WorkerStatus {
        self.status
            .read()
            .map(|status| *status)
            .unwrap_or(WorkerStatus::Unknown)
    }

    pub fn is_running(&self) -> bool {
        match self.status.read() {
            Ok(status) => *status == WorkerStatus::Running,
            Err(_) => false,
        }
    }

    /// Own process: an exited process is final (`NotResponding`). Endpoint
    /// without a local process: probed over TCP, and it can recover.
    /// Blocking (up to [`PROBE_TIMEOUT`]); don't call it under a lock.
    pub fn health_check(&self) {
        match &self.process {
            Some(child) => {
                if let Ok(mut child) = child.write() {
                    if !matches!(child.try_wait(), Ok(None)) {
                        let _ = self.set_status(WorkerStatus::NotResponding);
                    }
                }
            }
            None => {
                let reachable = TcpStream::connect_timeout(&self.addr, PROBE_TIMEOUT).is_ok();
                if let Ok(mut status) = self.status.write() {
                    *status = match (*status, reachable) {
                        (WorkerStatus::Running, false) => WorkerStatus::NotResponding,
                        (WorkerStatus::NotResponding, true) => WorkerStatus::Running,
                        (current, _) => current,
                    };
                }
            }
        }
    }

    pub fn close(&self) -> color_eyre::Result<()> {
        self.set_status(WorkerStatus::Closing)
    }

    /// Stops the local process, if any, and marks the worker as closed.
    pub async fn shutdown(&self) -> color_eyre::Result<()> {
        if let Some(child) = self.process.clone() {
            spawn_blocking::<_, color_eyre::Result<()>>(move || {
                let mut child = child.write().map_err(|e| eyre!(e.to_string()))?;

                let graceful = child
                    .stdin
                    .as_mut()
                    .map(|stdin| stdin.write_all(b"shutdown\n").is_ok())
                    .unwrap_or(false);

                if !graceful {
                    let _ = child.kill();
                }
                child.wait()?;

                Ok(())
            })
            .await??;
        }

        self.set_status(WorkerStatus::Closed)?;

        Ok(())
    }
}

fn spawn_worker_process(spec: &WorkerSpec) -> color_eyre::Result<Child> {
    let worker_path = worker_binary_path()?;
    if !worker_path.is_file() {
        return Err(eyre!(
            "Worker binary not found at {}. Build it with `cargo build` \
             or point LB_WORKER_PATH to it.",
            worker_path.display()
        ));
    }

    let mut command = Command::new(&worker_path);
    command
        .arg("--host")
        .arg(spec.addr.ip().to_string())
        .arg("--port")
        .arg(spec.addr.port().to_string())
        .arg("--num-threads")
        .arg(spec.num_threads.to_string())
        .stdin(Stdio::piped()); // open a pipe to child's stdin

    // Own process group: Ctrl+C in the terminal reaches only the balancer,
    // which then stops its workers gracefully. If the balancer dies, the
    // worker sees EOF on stdin and exits on its own.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    Ok(command.spawn()?)
}

/// Location of the `lb_worker` binary: `LB_WORKER_PATH` if set, otherwise
/// next to the currently running executable (cargo puts all binaries of the
/// package in the same `target/<profile>/` directory).
fn worker_binary_path() -> color_eyre::Result<PathBuf> {
    if let Some(path) = std::env::var_os("LB_WORKER_PATH") {
        return Ok(PathBuf::from(path));
    }

    let exe = std::env::current_exe()?;
    Ok(exe.with_file_name(format!("lb_worker{}", std::env::consts::EXE_SUFFIX)))
}
