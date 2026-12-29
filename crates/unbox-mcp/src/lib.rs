#![forbid(unsafe_code)]
#![recursion_limit = "256"]

//! Clean, 10-tool stdio JSON-RPC 2.0 MCP server for UnBox.

pub mod handlers;
pub mod protocol;
pub mod server;
pub mod sessions;
pub mod tools;

pub use server::{InlineImagePolicy, Server};
