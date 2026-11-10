//! Accessibility bridge for the sandbox.
//!
//! The bridge itself is the Python AT-SPI sidecar. This module owns the
//! socket protocol, peer verification, startup, and the client handle.

mod client;
mod error;
mod runtime;

pub use client::AxClient;
pub use error::{Error, Result};
pub use runtime::{bridge_path, ensure, script_path};
