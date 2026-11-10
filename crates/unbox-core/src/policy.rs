use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{Grant, GrantMode};

/// The grant policy is the only source of truth for home access.
///
/// `contains` is a component check, not a string prefix check. The live mount
/// path still performs the kernel check with `openat2` before it mounts
/// anything.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Policy {
    grants: Vec<Grant>,
}

impl Policy {
    pub fn new(grants: Vec<Grant>) -> Self {
        Self { grants }
    }

    pub fn grants(&self) -> &[Grant] {
        &self.grants
    }

    pub fn add(&mut self, grant: Grant) {
        self.grants.push(grant);
    }

    /// The most specific grant that contains the path wins.
    pub fn effective_grant(&self, path: &Path) -> Option<&Grant> {
        self.grants
            .iter()
            .filter(|grant| grant.contains(path))
            .max_by_key(|grant| grant.path.components().count())
    }

    pub fn effective_mode(&self, path: &Path) -> Option<GrantMode> {
        self.effective_grant(path).map(|grant| grant.mode)
    }

    pub fn can_read(&self, path: &Path) -> bool {
        self.effective_grant(path).is_some()
    }

    pub fn can_write(&self, path: &Path) -> bool {
        self.effective_grant(path)
            .is_some_and(|grant| grant.mode.writes_allowed())
    }

    pub fn persists_to_host(&self, path: &Path) -> bool {
        self.effective_grant(path)
            .is_some_and(|grant| grant.mode.persists_to_host())
    }

    pub fn grant_paths(&self) -> impl Iterator<Item = &std::path::PathBuf> {
        self.grants.iter().map(|grant| &grant.path)
    }
}

#[cfg(test)]
mod tests {
    use super::Policy;
    use crate::{Grant, GrantMode};
    use std::path::Path;

    fn grant(path: &str, mode: GrantMode) -> Grant {
        Grant::new(path, mode).unwrap()
    }

    #[test]
    fn deeper_grant_wins() {
        let policy = Policy::new(vec![
            grant("/home/u/project", GrantMode::Write),
            grant("/home/u/project/vendor", GrantMode::Read),
        ]);

        assert!(policy.can_read(Path::new("/home/u/project/vendor/lib.c")));
        assert!(!policy.can_write(Path::new("/home/u/project/vendor/lib.c")));
        assert!(!policy.persists_to_host(Path::new("/home/u/project/vendor/lib.c")));
        assert!(policy.can_write(Path::new("/home/u/project/src/main.rs")));
        assert!(policy.persists_to_host(Path::new("/home/u/project/src/main.rs")));
    }

    #[test]
    fn deeper_write_inside_read_parent() {
        let policy = Policy::new(vec![
            grant("/home/u/project", GrantMode::Read),
            grant("/home/u/project/build", GrantMode::Write),
        ]);

        assert!(policy.can_read(Path::new("/home/u/project/README.md")));
        assert!(!policy.can_write(Path::new("/home/u/project/README.md")));
        assert!(policy.can_write(Path::new("/home/u/project/build/out.bin")));
    }

    #[test]
    fn sibling_name_is_not_a_prefix_match() {
        let policy = Policy::new(vec![grant("/home/u/project", GrantMode::Read)]);
        assert!(!policy.can_read(Path::new("/home/u/project-secrets/key")));
    }

    #[test]
    fn parent_traversal_is_denied() {
        let policy = Policy::new(vec![grant("/home/u/project", GrantMode::Write)]);
        assert!(!policy.can_read(Path::new("/home/u/project/../.ssh/id")));
        assert!(!policy.can_write(Path::new("/home/u/project/../.ssh/id")));
    }

    #[test]
    fn tmpfs_allows_writes_but_does_not_persist() {
        let policy = Policy::new(vec![grant("/home/u/cache", GrantMode::Tmpfs)]);
        assert!(policy.can_write(Path::new("/home/u/cache/file")));
        assert!(!policy.persists_to_host(Path::new("/home/u/cache/file")));
    }
}
