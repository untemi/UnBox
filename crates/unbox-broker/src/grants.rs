use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use unbox_core::GrantMode;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessRequest {
    pub id: String,
    pub path: PathBuf,
    pub mode: GrantMode,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalState {
    Pending,
    Approved,
    Denied,
    Expired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Approval {
    pub request: AccessRequest,
    pub state: ApprovalState,
}
