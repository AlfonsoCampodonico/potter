/// A Dockerfile that cannot be parsed. `line` is 1-based.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Dockerfile:{line}: {message}")]
pub struct ParseError {
    pub line: usize,
    pub message: String,
}

impl ParseError {
    pub fn new(line: usize, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }

    /// Dockerfile errors are usage errors (spec §11).
    pub fn exit_code(&self) -> i32 {
        2
    }
}

/// A Dockerfile that cannot be lowered onto the plan. `line` is 1-based; `None` when the error is not
/// tied to one instruction (an unknown `--stage`, an empty Dockerfile).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowerError {
    pub line: Option<usize>,
    pub message: String,
}

impl LowerError {
    pub fn at(line: usize, message: impl Into<String>) -> Self {
        Self {
            line: Some(line),
            message: message.into(),
        }
    }

    pub fn general(message: impl Into<String>) -> Self {
        Self {
            line: None,
            message: message.into(),
        }
    }

    /// Dockerfile errors are usage errors (spec §11).
    pub fn exit_code(&self) -> i32 {
        2
    }
}

impl std::fmt::Display for LowerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(line) => write!(f, "Dockerfile:{line}: {}", self.message),
            None => write!(f, "Dockerfile: {}", self.message),
        }
    }
}

impl std::error::Error for LowerError {}
