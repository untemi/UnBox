use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use unbox_core::Grant;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Policy {
    pub grants: Vec<Grant>,
}

impl Policy {
    pub fn new(grants: Vec<Grant>) -> Self {
        Self { grants }
    }

    pub fn add(&mut self, grant: Grant) {
        self.grants.push(grant);
    }

    pub fn can_read(&self, path: &Path) -> bool {
        self.grants.iter().any(|grant| grant.contains(path))
    }

    pub fn can_write(&self, path: &Path) -> bool {
        self.grants
            .iter()
            .any(|grant| grant.is_writable() && grant.contains(path))
    }

    pub fn grant_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.grants.iter().map(|grant| &grant.path)
    }
}
