#![forbid(unsafe_code)]
#![recursion_limit = "256"]

mod ax;
pub mod protocol;
pub mod server;
pub mod tools;

pub fn run_stdio() -> std::io::Result<()> {
    server::Server::new().run_stdio()
}
