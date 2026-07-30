use clap::{CommandFactory, Parser};
use color_eyre::eyre::{Result, WrapErr};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::{event, execute};
use load_balancer::config::NodeConfig;
use load_balancer::load_balancer::decision_engine::engine1::Engine1;
use load_balancer::load_balancer::decision_engine::DecisionEngine;
use load_balancer::load_balancer::load_balancer::{self as lb, LoadBalancer};
use load_balancer::load_balancer::state::Command;
use load_balancer::load_balancer::strategy::LoadBalancingPolicy;
use load_balancer::raft::{self, api::RaftApp};
use load_balancer::server::{self, SharedLoadBalancer};
use load_balancer::tui::app::App;
use load_balancer::tui::ui::draw;
use log::LevelFilter;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use simplelog::{
    ColorChoice, CombinedLogger, Config, SharedLogger, TermLogger, TerminalMode, WriteLogger,
};
use std::fs::File;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::thread::sleep;
use std::time::Duration;
use tokio::{net::TcpListener, task};

#[tokio::main]
async fn main() -> Result<()> {
    let config = NodeConfig::parse();
    if let Err(message) = config.validate() {
        NodeConfig::command()
            .error(clap::error::ErrorKind::ValueValidation, message)
            .exit();
    }

    init_logging(&config)?;

    // Bind first: a busy port should fail before workers are spawned and
    // before the TUI takes over the terminal.
    let http_addr = config.http_addr();
    let listener = TcpListener::bind(http_addr)
        .await
        .wrap_err_with(|| format!("failed to listen on {http_addr}"))?;
    let raft_addr = config.raft_addr();
    let raft_listener = TcpListener::bind(raft_addr)
        .await
        .wrap_err_with(|| format!("failed to listen on {raft_addr}"))?;

    let load_balancer: SharedLoadBalancer = Arc::new(RwLock::new(LoadBalancer::new(
        config.node_id,
        http_addr,
        LoadBalancingPolicy::LeastConnections,
    )?));

    let raft = raft::start(config.node_id, Arc::clone(&load_balancer)).await?;
    let raft_app = Arc::new(RaftApp {
        node_id: config.node_id,
        raft_addr,
        http_addr,
        raft: raft.clone(),
        load_balancer: Arc::clone(&load_balancer),
    });
    let raft_server = task::spawn(async move {
        if let Err(e) = axum::serve(raft_listener, raft::api::router(raft_app)).await {
            log::error!("Raft server failed: {e}");
        }
    });

    log::info!(
        "Node {} listening on http://{http_addr} (raft/cluster API on http://{raft_addr})",
        config.node_id
    );

    spawn_initial_workers(&load_balancer, config.workers);
    let prune_task = spawn_background_loops(&load_balancer);

    let stop: Pin<Box<dyn Future<Output = ()> + Send>> = if config.headless {
        Box::pin(termination_signal())
    } else {
        let tui = std::thread::spawn({
            let load_balancer = Arc::clone(&load_balancer);
            let label = format!("node {} @ {http_addr}", config.node_id);
            move || run_tui(load_balancer, label)
        });
        Box::pin(async move {
            match task::spawn_blocking(move || tui.join()).await {
                Ok(Ok(Err(e))) => log::error!("TUI failed: {e}"),
                Ok(Err(_)) => log::error!("TUI thread panicked"),
                _ => {}
            }
        })
    };

    axum::serve(listener, server::router(Arc::clone(&load_balancer)))
        .with_graceful_shutdown(stop)
        .await?;

    // `shutdown` drives pruning itself from here on.
    prune_task.abort();

    println!("Waiting for workers to exit...");
    if let Err(e) = lb::shutdown(&load_balancer).await {
        eprintln!("Failed to shut down workers cleanly: {e}");
    }

    if let Err(e) = raft.shutdown().await {
        eprintln!("Failed to shut down Raft: {e}");
    }
    raft_server.abort();

    Ok(())
}

fn init_logging(config: &NodeConfig) -> Result<()> {
    let file = File::create(&config.log_file)
        .wrap_err_with(|| format!("failed to create {}", config.log_file.display()))?;

    let mut loggers: Vec<Box<dyn SharedLogger>> =
        vec![WriteLogger::new(LevelFilter::Info, Config::default(), file)];
    // With the TUI the terminal is taken, so logs go to the file only.
    if config.headless {
        loggers.push(TermLogger::new(
            LevelFilter::Info,
            Config::default(),
            TerminalMode::Stderr,
            ColorChoice::Auto,
        ));
    }

    CombinedLogger::init(loggers).wrap_err("failed to set up logging")
}

/// Ctrl+C, or SIGTERM on Unix.
async fn termination_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    log::info!("Termination signal received, shutting down");
}

fn spawn_initial_workers(load_balancer: &SharedLoadBalancer, count: u16) {
    std::thread::spawn({
        let load_balancer = Arc::clone(load_balancer);
        move || {
            for t in 0..count {
                let num_threads: u8 = rand::random::<u8>() % 20 + 20;

                let mut load_balancer = load_balancer
                    .write()
                    .expect("Could not get write lock on load_balancer");
                let command =
                    load_balancer.add_managed_worker(format!("Worker {}", t + 1), num_threads, None);
                if let Err(e) = load_balancer.execute(command) {
                    log::error!("Failed to spawn worker: {e}");
                }
            }
        }
    });
}

/// Pruning (tokio task, returned so it can be stopped), health check and the
/// decision engine (own threads, blocking locks with short critical sections).
fn spawn_background_loops(load_balancer: &SharedLoadBalancer) -> task::JoinHandle<()> {
    let prune_task = task::spawn({
        let load_balancer = Arc::clone(load_balancer);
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

    std::thread::spawn({
        let load_balancer = Arc::clone(load_balancer);
        move || loop {
            if let Err(e) = lb::health_check(&load_balancer) {
                log::error!("Health check stopped: {e}");
                break;
            }
            sleep(Duration::from_secs(5));
        }
    });

    std::thread::spawn({
        let load_balancer = Arc::clone(load_balancer);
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

    prune_task
}

fn run_tui(load_balancer: SharedLoadBalancer, node_label: String) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(load_balancer, node_label);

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
