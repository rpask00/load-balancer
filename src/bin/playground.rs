use clap::Parser;
use reqwest::Client;
use std::error::Error;
use std::os::unix::prelude::CommandExt;
use std::process::Command;

#[derive(Parser)]
struct Args {
    #[arg(short, long, default_value_t = 100)]
    iterations: u16,

    #[arg(short, long, default_value_t = 5)]
    batch_size: u16,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();

    let mut handles = vec![];

    for i in 0..args.iterations {
        for j in 0..args.batch_size {
            let handle = tokio::spawn(async move {
                let client = Client::new();
                let response = client.get("http://127.0.0.1:1337/test").send().await?;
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
