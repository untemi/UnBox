#![forbid(unsafe_code)]

pub mod protocol;
pub mod server;
pub mod tools;

pub fn run_stdio() -> std::io::Result<()> {
    server::Server::new().run_stdio()
}
