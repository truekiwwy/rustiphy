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
    #[error("index store: {0}")]
    Store(Box<redb::Error>),
    #[error("index record encoding: {0}")]
    Encode(Box<bincode::error::EncodeError>),
    #[error("index record decoding: {0}")]
    Decode(Box<bincode::error::DecodeError>),
}

macro_rules! store_error {
    ($($t:ty),*) => {
        $(impl From<$t> for CoreError {
            fn from(e: $t) -> Self {
                Self::Store(Box::new(e.into()))
            }
        })*
    };
}

store_error!(
    redb::Error,
    redb::DatabaseError,
    redb::TransactionError,
    redb::TableError,
    redb::StorageError,
    redb::CommitError
);
