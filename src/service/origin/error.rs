//! Errors of the origin service and how they reach the API.

use crate::service::errors::ServiceError;
use crate::service::origin::external::adapter::ExternalFetchError;
use crate::web::result::{CommonError, WebError};
use tracing::warn;

#[derive(Debug, thiserror::Error)]
pub enum OriginError {
    #[error("origin entity not found")]
    NotFound,
    #[error("artist not found")]
    ArtistNotFound,
    #[error("{0}")]
    InvalidInput(String),
    #[error("invalid cursor")]
    InvalidCursor,
    #[error("external provider not found or disabled")]
    ProviderNotFound,
    #[error("cannot merge entity into itself")]
    CannotMergeSelf,
    #[error("already merged")]
    AlreadyMerged,
    #[error("operation in progress")]
    OperationInProgress,
    #[error("{0}")]
    MultipleWorks(String),
    #[error("external IDs conflict across multiple existing entries: {0:?}")]
    ExternalIdConflict(Vec<i64>),
    /// The external provider failed or answered with something unusable (rate limit, outage,
    /// unexpected payload). The cause is logged, not returned. @since 261204
    #[error("external provider unavailable: {0}")]
    ProviderUnavailable(String),
}

/// An upstream failure is the provider's problem, not ours: log it and return a stable code.
pub(super) fn provider_unavailable(provider_id: &str, err: anyhow::Error) -> ServiceError<OriginError> {
    warn!(provider = provider_id, error = ?err, "External origin provider failed");
    ServiceError::BusinessError(OriginError::ProviderUnavailable(provider_id.to_string()))
}

pub(super) fn map_fetch_error(provider_id: &str, err: ExternalFetchError) -> ServiceError<OriginError> {
    match err {
        ExternalFetchError::NotFound(_) => ServiceError::BusinessError(OriginError::NotFound),
        ExternalFetchError::MultipleWorks(m) => {
            ServiceError::BusinessError(OriginError::MultipleWorks(m))
        }
        ExternalFetchError::InvalidInput(m) => {
            ServiceError::BusinessError(OriginError::InvalidInput(m))
        }
        ExternalFetchError::Other(e) => provider_unavailable(provider_id, e),
    }
}

impl From<ServiceError<OriginError>> for WebError<CommonError> {
    fn from(err: ServiceError<OriginError>) -> Self {
        match err {
            ServiceError::BusinessError(e) => {
                let (code, msg) = match e {
                    OriginError::NotFound => ("not_found", "Origin work or artist not found".to_string()),
                    OriginError::ArtistNotFound => ("artist_not_found", "Origin artist not found".to_string()),
                    OriginError::InvalidInput(m) => ("invalid_input", m),
                    OriginError::InvalidCursor => ("invalid_cursor", "Invalid cursor".to_string()),
                    OriginError::ProviderNotFound => ("provider_not_found", "External origin provider not found".to_string()),
                    OriginError::CannotMergeSelf => ("invalid_merge", "Cannot merge an entry into itself".to_string()),
                    OriginError::AlreadyMerged => ("already_merged", "Source entry has already been merged".to_string()),
                    OriginError::OperationInProgress => ("operation_in_progress", "Operation in progress".to_string()),
                    OriginError::MultipleWorks(m) => ("multiple_works_found", m),
                    OriginError::ExternalIdConflict(ids) => (
                        "external_id_conflict",
                        format!("External IDs conflict across multiple existing entries: {ids:?}"),
                    ),
                    OriginError::ProviderUnavailable(provider) => (
                        "provider_unavailable",
                        format!("External provider {provider} is unavailable, try again later"),
                    ),
                };
                WebError::common(code, &msg)
            }
            ServiceError::Other(e) => WebError::Internal(e),
        }
    }
}
