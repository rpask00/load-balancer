use axum::{
    extract::{Request, State},
    Router,
};
use clap::Parser;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::net::TcpListener;

use tokio::io::{AsyncBufReadExt, BufReader};

#[derive(Parser)]
struct Args {
    /// Address to listen on
    #[arg(long, default_value_t = IpAddr::V4(Ipv4Addr::LOCALHOST))]
    host: IpAddr,

    /// Port to listen on
    #[arg(short, long, default_value_t = 3000)]
    port: u16,

    /// Number of worker threads
    #[arg(short, long, default_value_t = 1)]
    num_threads: usize,
}

async fn worker_handler(State(port): State<u16>, req: Request) -> String {
    let message = format!(
        "worker on port {} received {} {}",
        port,
        req.method(),
        req.uri()
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/")
    );

    // tokio::time::sleep(Duration::from_secs(1)).await;

    let sleep_time: u16 = rand::random::<u16>() % 800 + 200;
    std::thread::sleep(Duration::from_millis(sleep_time as u64));

    message
}

fn main() {
    let args = Args::parse();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(args.num_threads)
        .enable_all()
        .build()
        .unwrap();

    runtime.block_on(async {
        let app = Router::new().fallback(worker_handler).with_state(args.port);

        let addr = SocketAddr::new(args.host, args.port);

        let listener = TcpListener::bind(addr)
            .await
            .unwrap_or_else(|_| panic!("failed to bind to {}", args.port));

        let shutdown_signal = async {
            let mut stdin = BufReader::new(tokio::io::stdin());
            loop {
                let mut line = String::new();
                // EOF (0 bytes) means the balancer is gone: shut down instead
                // of spinning on an empty read forever.
                match stdin.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) if line == "shutdown\n" => break,
                    Ok(_) => {}
                }
            }
        };

        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal)
            .await
            .expect("server error");
    });
}
