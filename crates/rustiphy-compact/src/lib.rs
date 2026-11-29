//! rustiphy-compact: the smallest context an LLM needs, measured in real tokens.

pub mod dsl;
pub mod error;
pub mod map;
pub mod skeleton;
pub mod slicer;
pub mod tokens;

#[cfg(test)]
mod test_support;

pub use error::CompactError;
pub use skeleton::{SkeletonResult, skeletonize_file};
pub use slicer::{SliceQuery, SliceResult, TraversalDirection, slice_subgraph};
pub use tokens::{count_tokens, estimate_tokens_fast};
