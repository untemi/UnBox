//! Live grant mounts.
//!
//! The live path composes a grant in a private mount namespace, clones the
//! finished tree with `open_tree`, then attaches the clone in the sandbox
//! mount namespace with `move_mount`. No stage exists inside the sandbox.

use std::path::PathBuf;

use unbox_core::GrantMode;

pub struct LiveGrant {
    pub source: PathBuf,
    pub target: PathBuf,
    pub mode: GrantMode,
}
