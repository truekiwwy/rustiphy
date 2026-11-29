use rustiphy_core::CoreError;

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("LLM request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("LLM answered without any choice")]
    EmptyResponse,
    #[error("LLM client is shutting down")]
    Closed,
    #[error(transparent)]
    Store(#[from] CoreError),
}
