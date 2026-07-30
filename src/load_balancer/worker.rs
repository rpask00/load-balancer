use crate::load_balancer::state::WorkerId;
use crate::load_balancer::BoxBodyResponse;
use color_eyre::eyre::eyre;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::Request;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::{Client, Error};
use hyper_util::rt::TokioExecutor;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, RwLock};
use strum::Display;
use tokio::task::spawn_blocking;

pub struct Worker {
    pub id: WorkerId,
    pub name: String,
    pub status: RwLock<WorkerStatus>,
    pub port: u16,
    client: Client<HttpConnector, Incoming>,
    pub num_threads: u8,
    child: Arc<RwLock<Child>>,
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
    pub fn new(
        id: WorkerId,
        name: String,
        port: u16,
        num_threads: u8,
    ) -> color_eyre::Result<Self> {
        let connector = HttpConnector::new();
        let client = Client::builder(TokioExecutor::new()).build(connector);

        let worker_path = worker_binary_path()?;
        if !worker_path.is_file() {
            return Err(eyre!(
                "Worker binary not found at {}. Build it with `cargo build` \
                 or point LB_WORKER_PATH to it.",
                worker_path.display()
            ));
        }

        let child = Command::new(&worker_path)
            .arg("--port")
            .arg(port.to_string())
            .arg("--num-threads")
            .arg(num_threads.to_string())
            .stdin(Stdio::piped()) // open a pipe to child's stdin
            .spawn()?;

        Ok(Worker {
            id,
            port,
            name,
            num_threads,
            client,
            status: RwLock::new(WorkerStatus::Running),
            child: Arc::new(RwLock::new(child)),
        })
    }

    pub async fn handle(&self, req: Request<Incoming>) -> Result<BoxBodyResponse, Error> {
        let result = self
            .client
            .request(req)
            .await
            .map(|res| res.map(|body| body.map_err(|e| e.into()).boxed()));
        result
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

    pub fn health_check(&self) {
        if let Ok(mut child) = self.child.write() {
            if !matches!(child.try_wait(), Ok(None)) {
                let _ = self.set_status(WorkerStatus::NotResponding);
            }
        }
    }

    pub fn close(&self) -> color_eyre::Result<()> {
        self.set_status(WorkerStatus::Closing)
    }

    pub async fn shutdown(&self) -> color_eyre::Result<()> {
        let child = self.child.clone();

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

        self.set_status(WorkerStatus::Closed)?;

        Ok(())
    }
}

fn worker_binary_path() -> color_eyre::Result<PathBuf> {
    if let Some(path) = std::env::var_os("LB_WORKER_PATH") {
        return Ok(PathBuf::from(path));
    }

    let exe = std::env::current_exe()?;
    Ok(exe.with_file_name(format!("lb_worker{}", std::env::consts::EXE_SUFFIX)))
}
