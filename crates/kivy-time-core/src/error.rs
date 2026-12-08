//! Errors from the storage engine. Codes match the error table in plan.md.

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("unprocessable: {0}")]
    Unprocessable(String),
    #[error("too large: {0}")]
    TooLarge(String),
    /// Storage failed or the shard is stopped; reads may still work.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// Over a resource limit (`limits.memory_budget_bytes`); retry later.
    #[error("overloaded: {0}")]
    Overloaded(String),
}

impl Error {
    /// The shared error code (`NOT_FOUND`, `CONFLICT`, …).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "NOT_FOUND",
            Self::Conflict(_) => "CONFLICT",
            Self::InvalidArgument(_) => "INVALID_ARGUMENT",
            Self::Unprocessable(_) => "UNPROCESSABLE",
            Self::TooLarge(_) => "TOO_LARGE",
            Self::Unavailable(_) => "UNAVAILABLE",
            Self::Overloaded(_) => "OVERLOADED",
        }
    }
}
