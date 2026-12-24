//! One error type for the store, the routes and the tools.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rustiphy_core::CoreError;
use serde_json::json;

use crate::plan::QuotaError;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("missing, unknown, expired or revoked credentials")]
    Unauthorized,
    #[error("{0}")]
    Forbidden(&'static str),
    /// Also what is returned for something that exists but is out of the caller's scope.
    #[error("no such {0}")]
    NotFound(&'static str),
    #[error("{0} already exists")]
    Exists(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    BadRequest(&'static str),
    #[error("{0}")]
    Conflict(&'static str),
    #[error(transparent)]
    Quota(#[from] QuotaError),
    #[error("the free plan runs locally: use the rustiphy CLI, or upgrade to query a server")]
    PlanRequired,
    #[error("this organization is suspended; settle its billing to resume")]
    Suspended,
    #[error("too many requests, retry in {0} s")]
    RateLimited(u64),
    #[error("{0} is not implemented on this server")]
    NotImplemented(&'static str),
    /// The operator has not set it up.
    #[error("{0} is not configured on this server")]
    Unavailable(&'static str),
    #[error("internal error")]
    Internal(String),
}

impl AppError {
    pub fn invalid(reason: impl Into<String>) -> Self {
        Self::Invalid(reason.into())
    }

    pub fn internal(e: impl std::fmt::Display) -> Self {
        Self::Internal(e.to_string())
    }

    fn parts(&self) -> (StatusCode, &'static str) {
        match self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            Self::Forbidden(_) => (StatusCode::FORBIDDEN, "forbidden"),
            Self::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
            Self::Exists(_) => (StatusCode::CONFLICT, "already_exists"),
            Self::Invalid(_) => (StatusCode::UNPROCESSABLE_ENTITY, "invalid"),
            Self::BadRequest(_) => (StatusCode::BAD_REQUEST, "bad_request"),
            Self::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
            Self::Quota(_) => (StatusCode::FORBIDDEN, "quota_exceeded"),
            Self::PlanRequired => (StatusCode::FORBIDDEN, "plan_required"),
            Self::Suspended => (StatusCode::FORBIDDEN, "suspended"),
            Self::RateLimited(_) => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            Self::NotImplemented(_) => (StatusCode::NOT_IMPLEMENTED, "not_implemented"),
            Self::Unavailable(_) => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
            Self::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        }
    }

    pub fn status(&self) -> StatusCode {
        self.parts().0
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, code) = self.parts();
        // The cause stays in the log: it can name paths of the server.
        if let Self::Internal(cause) = &self {
            crate::log("error", json!({ "cause": cause }));
        }
        let mut error = json!({ "code": code, "message": self.to_string() });
        if let Self::Quota(q) = &self {
            error["resource"] = json!(q.resource);
            error["used"] = json!(q.used);
            error["limit"] = json!(q.limit);
            error["plan"] = json!(q.plan);
        }
        let mut response = (status, Json(json!({ "error": error }))).into_response();
        let headers = response.headers_mut();
        match self {
            Self::Unauthorized => {
                headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            }
            Self::RateLimited(seconds) => {
                headers.insert(header::RETRY_AFTER, seconds.into());
            }
            _ => {}
        }
        response
    }
}

impl From<CoreError> for AppError {
    fn from(e: CoreError) -> Self {
        let CoreError::Config { path, .. } = &e else {
            return Self::internal(e);
        };
        // The index refuses links with the same variant as a bad configuration.
        let linked = path.is_symlink();
        // Quoting the file would show it to keys that do not see its repository.
        crate::log("error", json!({ "cause": e.to_string() }));
        Self::Conflict(if linked {
            "a repository of this workspace has a symbolic link at .rustiphy, which is refused: remove it and sync again"
        } else {
            "a repository of this workspace has an invalid rustiphy.toml: fix it, push, and sync again"
        })
    }
}

macro_rules! internal {
    ($($t:ty),*) => {
        $(impl From<$t> for AppError {
            fn from(e: $t) -> Self {
                Self::internal(e)
            }
        })*
    };
}

internal!(
    redb::Error,
    redb::DatabaseError,
    redb::TransactionError,
    redb::TableError,
    redb::StorageError,
    redb::CommitError,
    redb::CompactionError,
    serde_json::Error,
    std::io::Error,
    tokio::task::JoinError
);

#[cfg(all(test, unix))]
mod tests {
    use rustiphy_core::storage::GraphStore;

    use super::*;

    #[test]
    fn a_linked_index_folder_is_not_reported_as_a_bad_configuration() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join(".rustiphy")).unwrap();
        let refused = GraphStore::open_or_create(&GraphStore::default_path(dir.path()));
        let message = AppError::from(refused.err().unwrap()).to_string();
        assert!(message.contains("symbolic link at .rustiphy"), "{message}");
        assert!(!message.contains("rustiphy.toml"), "{message}");
        assert!(
            !message.contains(&*dir.path().to_string_lossy()),
            "{message}"
        );
    }
}
