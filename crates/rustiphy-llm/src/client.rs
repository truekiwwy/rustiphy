use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;

use crate::error::LlmError;

pub const DEFAULT_URL: &str = "http://localhost:11434/v1";
pub const DEFAULT_MODEL: &str = "qwen2.5-coder:7b";
const HEALTH_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct LlmConfig {
    /// OpenAI-compatible base, e.g. Ollama's `http://localhost:11434/v1`.
    pub base_url: String,
    /// `None`: [`DEFAULT_MODEL`] if the server has it, else its first model.
    pub model: Option<String>,
    pub api_key: String,
    /// Requests in flight at once.
    pub concurrency: usize,
    /// Per request.
    pub timeout: Duration,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_URL.to_owned(),
            model: None,
            api_key: "ollama".to_owned(),
            concurrency: 4,
            timeout: Duration::from_secs(15),
        }
    }
}

impl LlmConfig {
    /// Defaults overridden by `RUSTIPHY_LLM_URL`, `RUSTIPHY_LLM_MODEL` and `RUSTIPHY_LLM_API_KEY`.
    pub fn from_env() -> Self {
        let var = |name| std::env::var(name).ok().filter(|v: &String| !v.is_empty());
        let mut cfg = Self::default();
        if let Some(url) = var("RUSTIPHY_LLM_URL") {
            cfg.base_url = url;
        }
        cfg.model = var("RUSTIPHY_LLM_MODEL");
        if let Some(key) = var("RUSTIPHY_LLM_API_KEY") {
            cfg.api_key = key;
        }
        cfg
    }
}

/// Cheap to clone: clones share the HTTP pool and the concurrency limit.
#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    permits: Arc<Semaphore>,
}

#[derive(Deserialize)]
struct ModelList {
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
}

#[derive(Deserialize)]
struct Chat {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: Message,
}

#[derive(Deserialize)]
struct Message {
    content: String,
}

impl LlmClient {
    /// `Ok(None)` when nothing listens at the URL or `GET /models` times out within
    /// a second. A server that answers with an error, such as a rejected API key,
    /// is an `Err`, so the caller can report it instead of calling the server absent.
    pub async fn connect(cfg: &LlmConfig) -> Result<Option<Self>, LlmError> {
        let mut client = Self {
            http: reqwest::Client::builder().timeout(cfg.timeout).build()?,
            base_url: cfg.base_url.trim_end_matches('/').to_owned(),
            api_key: cfg.api_key.clone(),
            model: String::new(),
            permits: Arc::new(Semaphore::new(cfg.concurrency.max(1))),
        };
        let models = match client.models().await {
            Ok(models) => models,
            Err(LlmError::Http(e)) if e.is_connect() || e.is_timeout() => return Ok(None),
            Err(e) => return Err(e),
        };
        client.model = match &cfg.model {
            Some(m) => m.clone(),
            None => models
                .iter()
                .find(|m| *m == DEFAULT_MODEL)
                .or(models.first())
                .map_or_else(|| DEFAULT_MODEL.to_owned(), Clone::clone),
        };
        Ok(Some(client))
    }

    pub async fn health_check(&self) -> bool {
        self.models().await.is_ok()
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    async fn models(&self) -> Result<Vec<String>, LlmError> {
        let list: ModelList = self
            .http
            .get(format!("{}/models", self.base_url))
            .bearer_auth(&self.api_key)
            .timeout(HEALTH_TIMEOUT)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(list.data.into_iter().map(|m| m.id).collect())
    }

    /// One deterministic chat completion. Waits for a free slot first.
    pub async fn complete(
        &self,
        system: &str,
        user: &str,
        max_tokens: u32,
    ) -> Result<String, LlmError> {
        let _slot = self.permits.acquire().await.map_err(|_| LlmError::Closed)?;
        let body = json!({
            "model": self.model,
            "temperature": 0,
            "max_tokens": max_tokens,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
        });
        let chat: Chat = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        chat.choices
            .into_iter()
            .next()
            .map(|c| c.message.content)
            .ok_or(LlmError::EmptyResponse)
    }
}
