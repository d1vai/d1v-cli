use crate::base_url::{BaseUrl, BaseUrlSource};
use crate::config::ConfigError;
use crate::localize::Localize;
use crate::output::{Format, Output};
use crate::t;
use crate::token::TokenError;
use std::process::ExitCode;
use thiserror::Error;
use tracing::{debug, error};

pub use d1v_api::Error as APIError;

#[derive(Debug, Error)]
pub enum Error {
    /// Not logged in.
    #[error("not logged in")]
    NotLoggedIn,

    /// Token has expired.
    #[error("token expired")]
    TokenExpired,

    /// User canceled the operation (e.g., pressed Esc).
    #[error("canceled")]
    Canceled,

    /// User force-interrupted the operation (e.g., double Ctrl+C).
    #[error("interrupted")]
    Interrupted,

    /// The remote shell process returned a non-zero exit status.
    #[error("remote process exited with status {0}")]
    RemoteExit(i32),

    /// The command printed its report and the report says something failed (`d1v cron check`).
    #[error("check failed")]
    CheckFailed,

    /// The command reported its own outcome (`d1v agent run`) and only the code is left.
    #[error("exited with status {0}")]
    Exit(u8),

    /// API client error (network, validation, HTTP status, etc.).
    #[error(transparent)]
    Api(APIError),

    /// Configuration error.
    #[error(transparent)]
    Config(#[from] ConfigError),

    /// Token storage error.
    #[error(transparent)]
    Token(#[from] TokenError),

    /// Resolved API base URL is not parseable.
    #[error("invalid base URL from {}: {} ({cause})", url.source(), url.as_str())]
    InvalidBaseUrl { url: BaseUrl, cause: String },

    /// d1v Jobs Worker error or a local check before calling it.
    #[error(transparent)]
    Jobs(#[from] crate::jobs::JobsError),

    /// IO error.
    #[error("{0}")]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub type Result<T = (), E = Error> = std::result::Result<T, E>;

impl From<APIError> for Error {
    fn from(err: APIError) -> Self {
        match err {
            APIError::TokenExpired => Error::TokenExpired,
            other => Error::Api(other),
        }
    }
}

impl Error {
    const EXIT_CANCELED: u8 = 2;
    const EXIT_NETWORK: u8 = 3;
    const EXIT_NOT_LOGGED_IN: u8 = 4;
    /// SIGINT exit code (128 + 2).
    const EXIT_INTERRUPTED: u8 = 130;

    pub fn exit_code(&self) -> ExitCode {
        ExitCode::from(self.exit_code_raw())
    }

    /// Numeric exit code, also reported in `--format json` errors.
    pub fn exit_code_raw(&self) -> u8 {
        match self {
            Self::NotLoggedIn | Self::TokenExpired => Self::EXIT_NOT_LOGGED_IN,
            Self::Canceled => Self::EXIT_CANCELED,
            Self::Interrupted => Self::EXIT_INTERRUPTED,
            Self::RemoteExit(code) => u8::try_from(*code).unwrap_or(1).max(1),
            Self::Exit(code) => *code,
            Self::Api(e) if e.is_network() => Self::EXIT_NETWORK,
            Self::Jobs(e) if e.is_network() => Self::EXIT_NETWORK,
            _ => 1,
        }
    }

    /// Stable machine-readable error category for `--format json`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NotLoggedIn => "not_logged_in",
            Self::TokenExpired => "token_expired",
            Self::Canceled => "canceled",
            Self::Interrupted => "interrupted",
            Self::RemoteExit(_) => "remote_exit",
            Self::CheckFailed => "check_failed",
            Self::Exit(_) => "exit",
            Self::Api(APIError::Api(_)) => "api",
            Self::Api(APIError::HttpStatus(_)) => "http_status",
            Self::Api(e) if e.is_network() => "network",
            Self::Api(_) => "api_client",
            Self::Config(_) | Self::InvalidBaseUrl { .. } => "config",
            Self::Token(_) => "token_storage",
            Self::Jobs(e) => e.kind(),
            Self::Io(_) => "io",
            _ => "other",
        }
    }

    /// Structured error object printed with `--format json`, so agents can branch on fields
    /// instead of parsing the message.
    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::{Value, json};
        let (code, status, details) = match self {
            Self::Api(APIError::Api(err)) => (json!(err.code.raw()), None, None),
            Self::Api(APIError::HttpStatus(err)) => (Value::Null, Some(err.status.as_u16()), None),
            // d1v Jobs codes are strings (`HOST_NOT_ALLOWED`, `PLAN_LIMIT`, ...).
            Self::Jobs(err) => (json!(err.code()), err.status(), err.details()),
            _ => (Value::Null, None, None),
        };
        json!({
            "error": self.localize().to_string(),
            "kind": self.kind(),
            "code": code,
            "status": status,
            "details": details,
            "hint": self.hint(),
            "exit_code": self.exit_code_raw(),
        })
    }

    pub fn hint(&self) -> Option<String> {
        match self {
            Self::NotLoggedIn => Some(t!("hint-not-logged-in")),
            Self::TokenExpired => Some(t!("hint-token-expired")),
            Self::Api(APIError::Api(err)) if err.code.raw() == 40301 => {
                Some(t!("hint-plan-project-limit"))
            }
            Self::Api(APIError::Api(err)) if err.code.raw() == 40302 => {
                Some(t!("hint-plan-workspace-hours"))
            }
            Self::Api(err) if err.is_timeout() => Some(t!("hint-timeout")),
            Self::Api(err) if err.is_connect() => Some(t!("hint-connection")),
            Self::Api(err) if err.is_network() => Some(t!("hint-network")),
            Self::InvalidBaseUrl { url, .. } => Some(match url.source() {
                BaseUrlSource::Cli => t!("hint-invalid-base-url-cli"),
                BaseUrlSource::Env => t!("hint-invalid-base-url-env"),
                BaseUrlSource::Config | BaseUrlSource::Default => {
                    t!("hint-invalid-base-url-config")
                }
            }),
            Self::Api(APIError::Url(_)) | Self::Config(_) => Some(t!("hint-config")),
            Self::Token(_) => Some(t!("hint-token-storage")),
            Self::Jobs(err) => err.hint(),
            _ => None,
        }
    }

    /// Checks if the error is a user-initiated soft cancellation (e.g., Esc).
    pub fn is_canceled(&self) -> bool {
        matches!(self, Error::Canceled)
    }

    /// Checks if the error is a user-initiated force interruption (e.g., double Ctrl+C).
    pub fn is_interrupted(&self) -> bool {
        matches!(self, Error::Interrupted)
    }

    pub fn handle(&self, output: &Output) -> ExitCode {
        // Nothing more to print: the remote process or the command's own report already did.
        if matches!(
            self,
            Self::RemoteExit(_) | Self::CheckFailed | Self::Exit(_)
        ) {
            return self.exit_code();
        }
        if matches!(output.format, Format::Json) {
            output.json_error(&self.to_json());
            debug!(%self, "cli error");
            return self.exit_code();
        }
        if self.is_canceled() || self.is_interrupted() {
            return self.exit_code();
        }

        output.error(&self.localize());

        if let Some(hint) = self.hint() {
            output.hint(&hint);
        }

        match self {
            Error::Io(_) => error!(%self, "unexpected error"),
            Error::Other(_) => debug!(%self, "unexpected error"),
            _ => debug!(%self, "cli error"),
        }

        self.exit_code()
    }
}
