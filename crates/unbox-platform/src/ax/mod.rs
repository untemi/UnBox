//! Accessibility bridge for the sandbox.
//!
//! The bridge itself is the Rust AT-SPI process. This module owns the
//! socket protocol, peer verification, startup, and the client handle.

mod bridge;
mod client;
mod error;
mod runtime;

pub use bridge::run as run_bridge;
pub use client::AxClient;
pub use error::{Error, Result};
pub use runtime::{bridge_path, ensure};
