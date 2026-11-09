#![forbid(unsafe_code)]

fn main() {
    let mut server = unbox_mcp::server::Server::new();
    if let Err(error) = server.run_stdio() {
        eprintln!("unbox-mcp: {error}");
        std::process::exit(1);
    }
}
