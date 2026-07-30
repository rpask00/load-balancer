use bytes::Bytes;
use color_eyre::eyre::{eyre, Result};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::{event, execute};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::server::conn::http1;
use hyper::{body::Incoming, service::service_fn, Method, Request, Response};
use hyper_util::rt::TokioIo;
use load_balancer::config::PORT;
use load_balancer::load_balancer::decision_engine::engine1::Engine1;
use load_balancer::load_balancer::decision_engine::DecisionEngine;
use load_balancer::load_balancer::load_balancer::{self as lb, LoadBalancer};
use load_balancer::load_balancer::state::Command;
use load_balancer::load_balancer::strategy::LoadBalancingPolicy;
use load_balancer::tui::app::App;
use load_balancer::tui::ui::draw;
use log::LevelFilter;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use simplelog::{Config, WriteLogger};
use std::fs::File;
use std::str::FromStr;
use std::sync::RwLock;
use std::thread::{sleep, JoinHandle};
use std::time::Duration;
use std::{io, net::SocketAddr, sync::Arc};
use tokio::{net::TcpListener, task};

type BodyError = Box<dyn std::error::Error + Send + Sync>;
type BoxBodyResponse = Response<BoxBody<Bytes, BodyError>>;

async fn handle(
    req: Request<Incoming>,
    load_balancer: Arc<RwLock<LoadBalancer>>,
) -> Result<BoxBodyResponse> {
    match (req.method(), req.uri().path()) {
        (&Method::POST, "/strategy") => set_strategy_handler(req, load_balancer).await,
        _ => {
            let (worker, req) = {
                let lb_lock = load_balancer
                    .read()
                    .expect("Could not get read lock on load_balancer");

                let worker = lb_lock.strategy.select_worker(&lb_lock.workers)?;
                let req =
                    lb_lock.prepare_request(format!("http://localhost:{}", worker.port), req)?;
                (worker, req)
            };

            worker
                .handle(req)
                .await
                .map(|res| res.map(|body| body.boxed()))
                .map_err(|e| e.into())
        }
    }
}

async fn set_strategy_handler(
    req: Request<Incoming>,
    load_balancer: Arc<RwLock<LoadBalancer>>,
) -> Result<BoxBodyResponse> {
    let body = req.collect().await?.to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();

    let strategy_name = body["strategy"]
        .as_str()
        .ok_or(eyre!("Strategy not found in request body!"))?;

    let command = if strategy_name.eq_ignore_ascii_case("auto") {
        Command::EnableAutoStrategy
    } else {
        Command::SetStrategy(LoadBalancingPolicy::from_str(strategy_name)?)
    };

    load_balancer
        .write()
        .map_err(|e| eyre!(e.to_string()))?
        .execute(command)?;

    Ok(Response::builder().status(200).body(
        Full::new(Bytes::from("ok"))
            .map_err(|_| unreachable!())
            .boxed(),
    )?)
}

#[tokio::main]
async fn main() -> io::Result<()> {
    WriteLogger::init(
        LevelFilter::Info,
        Config::default(),
        File::create("tui.log")?,
    )
    .expect("Failed to setup log system");

    let default_strategy = LoadBalancingPolicy::LeastConnections;

    let load_balancer = Arc::new(RwLock::new(
        LoadBalancer::new(default_strategy).expect("failed to create load balancer"),
    ));

    let _ = std::thread::spawn({
        let load_balancer = Arc::clone(&load_balancer);
        move || {
            for t in 0..25 {
                // sleep(Duration::from_secs(1));
                let num_threads: u8 = rand::random::<u8>() % 20 + 20;

                if let Err(e) = load_balancer
                    .write()
                    .expect("Could not get write lock on load_balancer")
                    .execute(Command::AddWorker {
                        name: format!("Worker {}", t + 1),
                        num_threads,
                        port: None,
                    })
                {
                    log::error!("Failed to spawn worker: {e}");
                }
            }
        }
    });

    let tui_handle: JoinHandle<Result<()>> = std::thread::spawn({
        let load_balancer = Arc::clone(&load_balancer);
        move || {
            enable_raw_mode()?;
            let mut stdout = io::stdout();
            execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
            let backend = CrosstermBackend::new(stdout);
            let mut terminal = Terminal::new(backend)?;

            let mut app = App::new(Arc::clone(&load_balancer));

            while !app.should_quit {
                terminal.draw(|f| draw(f, &mut app))?;

                while event::poll(Duration::from_millis(1)).unwrap_or(false) {
                    if let Ok(event) = event::read() {
                        let _ = app.handle_event(event);
                    }
                }
            }

            disable_raw_mode()?;

            execute!(
                terminal.backend_mut(),
                LeaveAlternateScreen,
                DisableMouseCapture
            )?;

            Ok(())
        }
    });

    let prune_task = task::spawn({
        let load_balancer = Arc::clone(&load_balancer);
        async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                if let Err(e) = lb::prune_workers(&load_balancer).await {
                    log::error!("Pruning workers failed: {e}");
                }
            }
        }
    });

    let _ = std::thread::spawn({
        let load_balancer = Arc::clone(&load_balancer);
        move || loop {
            match load_balancer.read() {
                Ok(load_balancer) => load_balancer.health_check(),
                Err(e) => {
                    log::error!("Health check stopped: {e}");
                    break;
                }
            }
            sleep(Duration::from_secs(5));
        }
    });

    let _ = std::thread::spawn({
        let load_balancer = Arc::clone(&load_balancer);
        let decision_engine: Box<dyn DecisionEngine> = Box::new(Engine1::default());

        move || loop {
            sleep(Duration::from_secs(5));
            match load_balancer.write() {
                Ok(mut load_balancer) => {
                    let policy = decision_engine.decide(load_balancer.state());
                    if let Err(e) = load_balancer.execute(Command::AutoStrategy(policy)) {
                        log::error!("Decision engine command failed: {e}");
                    }
                }
                Err(e) => {
                    log::error!("Decision engine stopped: {e}");
                    break;
                }
            }
        }
    });

    let addr: SocketAddr = SocketAddr::from(([127, 0, 0, 1], PORT));

    let listener = TcpListener::bind(addr)
        .await
        .unwrap_or_else(|_| panic!("Failed to bind TCP listener on port {}", PORT));

    let mut tui_done = task::spawn_blocking(move || tui_handle.join());

    loop {
        tokio::select! {
            result = listener.accept() => {
                let (stream, _) = result?;
                let load_balancer = Arc::clone(&load_balancer);

                task::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req| handle(req, Arc::clone(&load_balancer)));

                    if let Err(e) = http1::Builder::new().serve_connection(io, service).await {
                        log::error!("{}", e);
                    }
                });
            }
            _ = &mut tui_done => break,
        }
    }

    prune_task.abort();

    println!("Waiting for workers to exit...");
    if let Err(e) = lb::shutdown(&load_balancer).await {
        eprintln!("Failed to shut down workers cleanly: {e}");
    }

    Ok(())
}
