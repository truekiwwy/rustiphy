use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    File,
    Module,
    Function,
    Method,
    Struct,
    Class,
    Enum,
    Trait,
    Interface,
    Type,
}

impl NodeKind {
    /// Kinds whose nested functions are methods.
    pub fn is_type_scope(self) -> bool {
        matches!(
            self,
            Self::Struct | Self::Class | Self::Enum | Self::Trait | Self::Interface
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeKind {
    Contains,
    Calls,
    Imports,
    Implements,
    Inherits,
}

impl EdgeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Contains => "contains",
            Self::Calls => "calls",
            Self::Imports => "imports",
            Self::Implements => "implements",
            Self::Inherits => "inherits",
        }
    }

    /// Whether a reference of this kind may resolve to a node of `target` kind.
    pub fn accepts(self, target: NodeKind) -> bool {
        use NodeKind::*;
        match self {
            Self::Contains | Self::Imports => true,
            Self::Calls => matches!(target, Function | Method | Class | Struct),
            Self::Implements => matches!(target, Trait | Interface | Class),
            Self::Inherits => matches!(target, Class | Interface | Struct | Trait),
        }
    }
}

/// A graph node. `id` is stable across rebuilds: `path` for files,
/// `path#qualified_name` for symbols, with a `~n` suffix on duplicates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub kind: NodeKind,
    pub name: String,
    pub qualified_name: String,
    /// Root-relative, `/`-separated.
    pub path: String,
    /// 1-based, inclusive.
    pub start_line: u32,
    pub end_line: u32,
    pub signature: String,
    /// blake3 hex digest of the node's source text.
    pub hash: String,
}
