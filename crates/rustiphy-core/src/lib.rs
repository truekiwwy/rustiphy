//! rustiphy-core: deterministic code graph built from tree-sitter ASTs.

pub mod community;
pub mod error;
pub mod extract;
pub mod graph;
pub mod lang;
pub mod model;
pub mod scan;
pub mod storage;
pub mod sync;

pub use error::CoreError;
pub use extract::{FileFacts, RawRef, RefSource, extract};
pub use graph::{CodeGraph, Delta, EdgeId, UpdateStats};
pub use lang::Lang;
pub use model::{EdgeKind, Node, NodeKind};
pub use scan::{Scan, scan};
pub use storage::GraphStore;
pub use sync::{FileSync, reconcile, sync_path};
