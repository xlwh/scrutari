//! 统一错误体系。

use std::io;
use std::path::PathBuf;
use thiserror::Error;

/// crate 内统一 Result 别名。
pub type Result<T, E = ScrutariError> = std::result::Result<T, E>;

/// Scrutari 顶层错误。
#[derive(Debug, Error)]
pub enum ScrutariError {
    /// 底层 IO 错误（带发生路径）。
    #[error("io error on {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    /// 文件/数据损坏（magic、checksum、编码不符）。
    #[error("corrupted file {path:?}: {msg}")]
    Corrupted { path: PathBuf, msg: &'static str },

    /// 数据损坏（动态描述，用于序列化/解析错误）。
    #[error("corrupted data: {0}")]
    CorruptedMsg(String),

    /// 目标文件不存在。
    #[error("file not found: {0:?}")]
    NotFound(PathBuf),

    /// 尚不支持的能力（实现过程中的占位）。
    #[error("unsupported: {0}")]
    Unsupported(String),

    /// 非法参数。
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
}

impl ScrutariError {
    /// 构造 Io 错误。
    pub fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        ScrutariError::Io {
            path: path.into(),
            source,
        }
    }

    /// 构造 Corrupted 错误。
    pub fn corrupted(path: impl Into<PathBuf>, msg: &'static str) -> Self {
        ScrutariError::Corrupted {
            path: path.into(),
            msg,
        }
    }

    /// 构造动态消息的损坏错误。
    pub fn corrupted_msg(msg: impl Into<String>) -> Self {
        ScrutariError::CorruptedMsg(msg.into())
    }
}
