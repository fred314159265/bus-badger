use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("channel index {0} out of range (capture has {1} channels)")]
    ChannelOutOfRange(usize, usize),

    #[error("invalid capture configuration: {0}")]
    InvalidConfig(String),

    #[error("invalid .sr archive: {0}")]
    InvalidSrArchive(String),

    #[error("host memory limit reached: {0}")]
    OutOfMemory(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("ZIP error: {0}")]
    Zip(#[from] zip::result::ZipError),
}

pub type Result<T> = std::result::Result<T, CoreError>;
