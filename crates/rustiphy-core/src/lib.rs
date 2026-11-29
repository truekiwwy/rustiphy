//! rustiphy-core: deterministic code graph built from tree-sitter ASTs.

pub mod community;
pub mod error;
pub mod extract;
pub mod graph;
pub mod lang;
pub mod model;
pub mod scan;

pub use community::communities;
pub use error::CoreError;
pub use extract::{FileFacts, RawRef, RefSource, extract};
pub use graph::CodeGraph;
pub use lang::Lang;
pub use model::{EdgeKind, Node, NodeKind};
pub use scan::{Scan, scan};
