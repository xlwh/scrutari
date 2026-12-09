//! Directory 存储抽象（对齐 iresearch core/store：文件级抽象 + 多后端）。
//!
//! - [`Directory`]：create/open/remove/rename/sync/list 抽象。
//! - [`FileSlice`]：文件只读切片（File / Mmap / Memory 三种后端）。
//! - [`IndexFileWriter`]：顺序追加写句柄，`finish` 时落盘并 fsync。

pub mod cleaner;
pub mod fs_dir;
pub mod memory_dir;
pub mod mmap_dir;

use crate::error::{Result, ScrutariError};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use fs_dir::FsDirectory;
pub use memory_dir::MemoryDirectory;
pub use mmap_dir::MmapDirectory;

/// 只读数据后端。
#[derive(Debug)]
pub enum DataBackend {
    /// 打开的文件句柄（positioned read，零拷贝不可用）。
    File(std::fs::File),
    /// 内存映射（零拷贝读）。
    Mmap(Arc<memmap2::Mmap>),
    /// 纯内存（Arc 共享，零拷贝读）。
    Memory(Arc<Vec<u8>>),
}

/// 文件只读切片：某文件上 `[start, start+len)` 的视图。
#[derive(Debug)]
pub struct FileSlice {
    backend: DataBackend,
    path: PathBuf,
    start: u64,
    len: u64,
}

impl FileSlice {
    /// 切片长度。
    pub fn len(&self) -> u64 {
        self.len
    }

    /// 是否为空切片。
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 所属文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 后端类型（诊断用）。
    pub fn backend(&self) -> &DataBackend {
        &self.backend
    }

    /// 定位读：从切片内 `offset` 起读出 `buf.len()` 字节。
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if offset + buf.len() as u64 > self.len {
            return Err(ScrutariError::corrupted(
                &self.path,
                "read out of file slice bounds",
            ));
        }
        match &self.backend {
            DataBackend::File(f) => read_exact_at(f, buf, self.start + offset),
            DataBackend::Mmap(m) => {
                let base = self.start as usize + offset as usize;
                buf.copy_from_slice(&m[base..base + buf.len()]);
                Ok(())
            }
            DataBackend::Memory(v) => {
                let base = self.start as usize + offset as usize;
                buf.copy_from_slice(&v[base..base + buf.len()]);
                Ok(())
            }
        }
    }

    /// 零拷贝读：仅 Mmap / Memory 后端可用；File 后端返回 Unsupported。
    pub fn zero_copy(&self, offset: u64, len: usize) -> Result<&[u8]> {
        if offset + len as u64 > self.len {
            return Err(ScrutariError::corrupted(
                &self.path,
                "zero-copy read out of slice bounds",
            ));
        }
        match &self.backend {
            DataBackend::Mmap(m) => {
                let base = self.start as usize + offset as usize;
                Ok(&m[base..base + len])
            }
            DataBackend::Memory(v) => {
                let base = self.start as usize + offset as usize;
                Ok(&v[base..base + len])
            }
            DataBackend::File(_) => Err(ScrutariError::Unsupported(
                "zero_copy requires mmap or memory backend".into(),
            )),
        }
    }

    /// 取子切片。
    pub fn slice(&self, from: u64, to: u64) -> Result<FileSlice> {
        if from > to || to > self.len {
            return Err(ScrutariError::InvalidArgument(format!(
                "bad slice range [{from}, {to}) for len {}",
                self.len
            )));
        }
        let backend = match &self.backend {
            DataBackend::File(f) => DataBackend::File(
                f.try_clone()
                    .map_err(|e| ScrutariError::io(&self.path, e))?,
            ),
            DataBackend::Mmap(m) => DataBackend::Mmap(Arc::clone(m)),
            DataBackend::Memory(v) => DataBackend::Memory(Arc::clone(v)),
        };
        Ok(FileSlice {
            backend,
            path: self.path.clone(),
            start: self.start + from,
            len: to - from,
        })
    }
}

/// 平台无关的 positioned read_exact。
fn read_exact_at(f: &std::fs::File, buf: &mut [u8], offset: u64) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        f.read_exact_at(buf, offset)
            .map_err(|e| ScrutariError::io("", e))
    }
    #[cfg(not(unix))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = f.try_clone().map_err(|e| ScrutariError::io("", e))?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| ScrutariError::io("", e))?;
        f.read_exact(buf).map_err(|e| ScrutariError::io("", e))
    }
}

/// 顺序追加写句柄。
pub trait IndexFileWriter: Send {
    /// 追加数据。
    fn write(&mut self, data: &[u8]) -> Result<()>;

    /// 关闭句柄并落盘（含 fsync），返回写入总字节数。
    fn finish(self: Box<Self>) -> Result<u64>;
}

/// 存储目录抽象。
///
/// 线程安全：所有方法 `&self`；实现须保证内部状态并发安全。
pub trait Directory: Send + Sync + std::fmt::Debug + 'static {
    /// 以只读方式打开文件。
    fn open_read(&self, path: &Path) -> Result<FileSlice>;

    /// 创建（或截断重建）可写句柄。
    fn create_write(&self, path: &Path) -> Result<Box<dyn IndexFileWriter>>;

    /// 文件是否存在。
    fn exists(&self, path: &Path) -> Result<bool>;

    /// 删除文件。
    fn remove(&self, path: &Path) -> Result<()>;

    /// 重命名（同一存储域内应尽量原子）。
    fn rename(&self, from: &Path, to: &Path) -> Result<()>;

    /// 持久化保证（fsync 文件与目录；内存实现为 no-op）。
    fn sync(&self) -> Result<()>;

    /// 列出目录内全部文件（相对路径）。
    fn list(&self) -> Result<Vec<PathBuf>>;

    /// 文件字节数。
    fn byte_len(&self, path: &Path) -> Result<u64>;

    /// 克隆为 trait 对象。
    fn clone_box(&self) -> Box<dyn Directory>;
}

impl Clone for Box<dyn Directory> {
    fn clone(&self) -> Self {
        self.clone_box()
    }
}
