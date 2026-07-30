use clap::Parser;
use reqwest::Client;
use std::error::Error;

#[derive(Parser)]
struct Args {
    #[arg(short, long, default_value_t = 100)]
    iterations: u16,

    #[arg(short, long, default_value_t = 5)]
    batch_size: u16,

    #[arg(short, long, default_value = "http://127.0.0.1:1337", help = "Balancer node to send the requests to")]
    target: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();

    let url = format!("{}/test", args.target.trim_end_matches('/'));
    let mut handles = vec![];

    for i in 0..args.iterations {
        for j in 0..args.batch_size {
            let url = url.clone();
            let handle = tokio::spawn(async move {
                let client = Client::new();
                let response = client.get(&url).send().await?;
                println!("{i}. Task: {j}. {}", response.text().await?);
                Ok::<(), reqwest::Error>(())
            });

            handles.push(handle);
        }

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    for handle in handles {
        handle.await??;
    }

    Ok(())
}
