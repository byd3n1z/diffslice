use serde::Serialize;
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

    /// Structured verification report already printed to stdout; exit with code 2 without
    /// printing a second duplicate JSON envelope.
    #[error("Verification failed")]
    VerificationReportedFailure,

    #[error("Lossless invariant violated: final slice tree {actual} != target tree {expected}")]
    LosslessMismatch { expected: String, actual: String },

    #[error("Configuration error: {0}")]
    Config(String),

    #[error("Nothing to slice: {0}")]
    EmptyDiff(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Serialize)]
pub struct JsonErrorEnvelope {
    pub error: JsonErrorDetail,
}

#[derive(Debug, Serialize)]
pub struct JsonErrorDetail {
    pub kind: &'static str,
    pub exit_code: i32,
    pub message: String,
}

impl DiffSliceError {
    /// Deterministic process exit code for CI and agent automation.
    ///
    /// - `2`: Oracle / precondition / empty-diff failure
    /// - `3`: Lossless tree SHA mismatch (critical safety invariant)
    /// - `4`: Git / environment / IO / configuration error
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Oracle(_) | Self::VerificationReportedFailure | Self::EmptyDiff(_) => 2,
            Self::LosslessMismatch { .. } => 3,
            Self::Git(_) | Self::Environment(_) | Self::Config(_) | Self::Io(_) => 4,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Git(_) => "git",
            Self::Environment(_) => "environment",
            Self::Oracle(_) | Self::VerificationReportedFailure => "oracle",
            Self::LosslessMismatch { .. } => "lossless_mismatch",
            Self::Config(_) => "config",
            Self::EmptyDiff(_) => "empty_diff",
            Self::Io(_) => "io",
        }
    }

    pub fn to_json_envelope(&self) -> JsonErrorEnvelope {
        JsonErrorEnvelope {
            error: JsonErrorDetail {
                kind: self.kind(),
                exit_code: self.exit_code(),
                message: self.to_string(),
            },
        }
    }
}

pub type Result<T> = std::result::Result<T, DiffSliceError>;
