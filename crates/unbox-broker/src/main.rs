#![forbid(unsafe_code)]

use std::path::PathBuf;

use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "unbox-broker",
    version,
    about = "Live-grant FUSE broker (skeleton)"
)]
struct Cli {
    #[arg(long)]
    socket: PathBuf,
    #[arg(long)]
    policy: PathBuf,
}

fn main() {
    let cli = Cli::parse();
    eprintln!(
        "unbox-broker skeleton: socket={} policy={}",
        cli.socket.display(),
        cli.policy.display()
    );
    eprintln!("FUSE broker is not implemented");
    std::process::exit(2);
}
