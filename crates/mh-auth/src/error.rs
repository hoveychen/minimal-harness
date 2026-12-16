use std::fmt;

/// Machine-readable auth error.
///
/// When `permanent` is `true`, the stored refresh token is dead (e.g. `invalid_grant`,
/// Codex HTTP 401 / `refresh_token_*`) and retrying will never succeed — callers must
/// mark the account `needs_reauth` and prompt the user to log in again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub code: String,
    pub message: String,
    pub status: Option<u16>,
    pub permanent: bool,
}

impl Error {
    pub fn new(code: &str, message: impl Into<String>) -> Error {
        Error { code: code.into(), message: message.into(), status: None, permanent: false }
    }

    pub fn with_status(code: &str, message: impl Into<String>, status: u16) -> Error {
        Error { code: code.into(), message: message.into(), status: Some(status), permanent: false }
    }

    pub fn permanent(code: &str, message: impl Into<String>, status: Option<u16>) -> Error {
        Error { code: code.into(), message: message.into(), status, permanent: true }
    }

    pub fn net(message: impl Into<String>) -> Error {
        Error::new("network_error", message)
    }

    /// True when the refresh token is permanently invalid and the account must be re-authenticated.
    pub fn is_permanent(&self) -> bool {
        self.permanent
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)?;
        if let Some(s) = self.status {
            write!(f, " (HTTP {})", s)?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
