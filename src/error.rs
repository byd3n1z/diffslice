use thiserror::Error;

/// Structured errors with deterministic CLI exit codes.
#[derive(Debug, Error)]
pub enum DiffSliceError {
    #[error("Git error: {0}")]
    Git(String),

    #[error("Environment error: {0}")]
    Environment(String),

    #[error("Oracle verification error: {0}")]
    Oracle(String),

    #[error("Lossless invariant violated: final slice tree {actual} != target tree {expected}")]
    LosslessMismatch { expected: String, actual: String },

    #[error("Configuration error: {0}")]
    Config(String),

    #[error("Nothing to slice: {0}")]
    EmptyDiff(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl DiffSliceError {
    /// Deterministic process exit code for CI and agent automation.
    ///
    /// - `2`: Oracle / precondition / empty-diff failure
    /// - `3`: Lossless tree SHA mismatch (critical safety invariant)
    /// - `4`: Git / environment / IO / configuration error
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Oracle(_) | Self::EmptyDiff(_) => 2,
            Self::LosslessMismatch { .. } => 3,
            Self::Git(_) | Self::Environment(_) | Self::Config(_) | Self::Io(_) => 4,
        }
    }
}

pub type Result<T> = std::result::Result<T, DiffSliceError>;
