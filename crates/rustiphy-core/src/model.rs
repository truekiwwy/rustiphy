use serde::{Deserialize, Serialize};

/// Longest name kept from a source file. A name is copied into the id and the
/// qualified name of all it holds and into the references that go through it,
/// so an unbounded one multiplies the size of the index. What passes these
/// limits is left out rather than cut: a truncated name could collide.
pub(crate) const MAX_NAME_BYTES: usize = 200;
/// The same for qualified names, module paths and URL paths.
pub(crate) const MAX_PATH_BYTES: usize = 512;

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
    Const,
    /// Named with its `!`, so it never mixes with a function of the same name.
    Macro,
    /// An HTTP route or contract operation. Workspace graphs only, never stored in an index.
    Route,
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
    /// A function passed as a value, or a constant read.
    Uses,
    /// Links between repositories of a workspace, never stored in an index.
    #[serde(rename = "package_dep")]
    PackageDep,
    #[serde(rename = "contract")]
    Contract,
    #[serde(rename = "http_call")]
    HttpCall,
}

impl EdgeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Contains => "contains",
            Self::Calls => "calls",
            Self::Imports => "imports",
            Self::Implements => "implements",
            Self::Inherits => "inherits",
            Self::Uses => "uses",
            Self::PackageDep => "package_dep",
            Self::Contract => "contract",
            Self::HttpCall => "http_call",
        }
    }

    /// Whether a reference of this kind may resolve to a node of `target` kind.
    pub fn accepts(self, target: NodeKind) -> bool {
        use NodeKind::*;
        match self {
            Self::Contains | Self::Imports | Self::PackageDep | Self::Contract | Self::HttpCall => {
                true
            }
            Self::Calls => {
                matches!(target, Function | Method | Class | Struct | Const | Macro)
            }
            Self::Implements => matches!(target, Trait | Interface | Class),
            Self::Inherits => matches!(target, Class | Interface | Struct | Trait),
            Self::Uses => matches!(target, Function | Method | Const),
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
