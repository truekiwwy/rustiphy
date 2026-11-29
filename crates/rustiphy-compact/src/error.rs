#[derive(Debug, thiserror::Error)]
pub enum CompactError {
    #[error("tree-sitter could not parse the source")]
    Parse,
}
