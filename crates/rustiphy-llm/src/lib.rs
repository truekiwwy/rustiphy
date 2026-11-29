//! rustiphy-llm: one-line summaries from a local OpenAI-compatible server,
//! cached by blake3 content hash. Everything else in rustiphy works without it.

pub mod client;
pub mod enricher;
pub mod error;

pub use client::{LlmClient, LlmConfig};
pub use enricher::{EnrichStats, cached_summaries, enrich};
pub use error::LlmError;
