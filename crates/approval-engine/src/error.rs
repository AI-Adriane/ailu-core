//! Approval / attestation error type.

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ApprovalError {
    #[error("approval '{0}' not found")]
    NotFound(String),
    #[error("approval '{0}' is already resolved")]
    AlreadyResolved(String),
    #[error("an agent cannot approve its own request '{0}'")]
    SelfApproval(String),
    #[error("cannot attest a pending approval '{0}'")]
    Pending(String),
    #[error("a change request on '{0}' needs a comment of 1 to 2000 characters")]
    InvalidChangeRequest(String),
}
