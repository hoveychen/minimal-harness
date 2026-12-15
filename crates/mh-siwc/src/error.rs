use std::fmt;

/// Error with a stable machine-readable `code`. Codes follow the SIWC docs / OAuth where one
/// exists (`invalid_grant`, `invalid_id_token`, `subscription_sharing_usage_limit_exceeded`, …).
#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    pub code: String,
    pub message: String,
    /// HTTP status when the error came from a server response.
    pub status: Option<u16>,
    /// `error.param` from a structured Responses error.
    pub param: Option<String>,
}

impl Error {
    pub fn new(code: &str, message: impl Into<String>) -> Error {
        Error { code: code.into(), message: message.into(), status: None, param: None }
    }
    pub fn net(message: impl Into<String>) -> Error {
        Error::new("network_error", message)
    }
    /// Refresh failures after which the stored refresh token is unusable and the user must
    /// sign in again with the saved issued client id (errors-and-recovery § Refresh errors).
    pub fn is_terminal_refresh(&self) -> bool {
        matches!(
            self.code.as_str(),
            "invalid_grant"
                | "invalid_refresh_token"
                | "token_expired"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
                | "refresh_token_reused"
        )
    }
    /// Errors the docs say to retry with bounded backoff while keeping credentials.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.code.as_str(),
            "network_error" | "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable"
        ) || (self.status == Some(503))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)?;
        if let Some(s) = self.status {
            write!(f, " (HTTP {})", s)?;
        }
        if let Some(p) = &self.param {
            write!(f, " [param {}]", p)?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
