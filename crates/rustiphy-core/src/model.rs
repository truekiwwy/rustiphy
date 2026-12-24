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

/// Id prefix of a root-relative path: `%` and `#` are escaped, so `#` can only
/// separate a file from its symbols and two paths never share an id.
pub fn file_id(path: &str) -> String {
    path.replace('%', "%25").replace('#', "%23")
}

/// A graph node. `id` is stable across rebuilds: [`file_id`] of `path` for
/// files, `file_id(path)#qualified_name` for symbols, with a `~n` suffix on
/// duplicates.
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
