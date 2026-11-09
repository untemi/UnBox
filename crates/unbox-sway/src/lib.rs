#![forbid(unsafe_code)]

pub mod client;
pub mod error;
pub mod events;
pub mod window;

pub use client::SwayClient;
pub use error::{Error, Result};
pub use events::{SwayEvents, WindowEvent};
pub use window::{Rect, Window, WindowId};
