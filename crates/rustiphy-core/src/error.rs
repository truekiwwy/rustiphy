use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("walk failed: {0}")]
    Walk(#[from] ignore::Error),
    #[error("{path} skipped: larger than {limit} bytes")]
    TooLarge { path: PathBuf, limit: u64 },
    #[error("{path}: tree-sitter could not parse the file")]
    Parse { path: PathBuf },
}
