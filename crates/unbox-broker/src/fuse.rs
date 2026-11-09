use crate::policy::Policy;

/// Placeholder for the live-grant FUSE filesystem.
///
/// The broker will own the policy and serve `read`, `write`, and `tmpfs`
/// grants without restarting the sandbox.
pub struct BrokerFs {
    policy: Policy,
}

impl BrokerFs {
    pub fn new(policy: Policy) -> Self {
        Self { policy }
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }
}
