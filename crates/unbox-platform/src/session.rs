//! Session-owned namespace handles.
//!
//! The supervisor pins these descriptors at start so live grants never look a
//! process up by PID again.

use std::os::fd::OwnedFd;

pub struct NamespaceHandles {
    pub user: OwnedFd,
    pub mount: OwnedFd,
}
