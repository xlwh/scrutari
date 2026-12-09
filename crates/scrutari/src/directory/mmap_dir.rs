//! MMap Directory：读路径零拷贝。

use crate::directory::{DataBackend, FileSlice, IndexFileWriter};
use crate::error::{Result, ScrutariError};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::Directory;

/// 基于 mmap 的目录实现：读零拷贝，写走文件系统。
#[derive(Debug, Clone)]
pub struct MmapDirectory {
    root: PathBuf,
}

impl MmapDirectory {
    /// 创建以 `root` 为根的 mmap 目录（目录不存在则创建）。
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root).map_err(|e| ScrutariError::io(&root, e))?;
        Ok(MmapDirectory { root })
    }

    fn resolve(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        }
    }
}

impl Directory for MmapDirectory {
    fn open_read(&self, path: &Path) -> Result<FileSlice> {
        let full = self.resolve(path);
        let f = File::open(&full).map_err(|e| ScrutariError::io(&full, e))?;
        let len = f.metadata().map_err(|e| ScrutariError::io(&full, e))?.len();
        if len == 0 {
            return Ok(FileSlice {
                backend: DataBackend::Memory(Arc::new(Vec::new())),
                path: full,
                start: 0,
                len: 0,
            });
        }
        let mmap = unsafe { memmap2::Mmap::map(&f) }.map_err(|e| ScrutariError::io(&full, e))?;
        Ok(FileSlice {
            backend: DataBackend::Mmap(Arc::new(mmap)),
            path: full,
            start: 0,
            len,
        })
    }

    fn create_write(&self, path: &Path) -> Result<Box<dyn IndexFileWriter>> {
        let full = self.resolve(path);
        let f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&full)
            .map_err(|e| ScrutariError::io(&full, e))?;
        Ok(Box::new(MmapDirWriter {
            inner: BufWriter::new(f),
            path: full,
            written: 0,
        }))
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        Ok(self.resolve(path).exists())
    }

    fn remove(&self, path: &Path) -> Result<()> {
        let full = self.resolve(path);
        match std::fs::remove_file(&full) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(ScrutariError::NotFound(full))
            }
            Err(e) => Err(ScrutariError::io(full, e)),
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        let a = self.resolve(from);
        let b = self.resolve(to);
        std::fs::rename(&a, &b).map_err(|e| ScrutariError::io(a, e))
    }

    fn sync(&self) -> Result<()> {
        #[cfg(unix)]
        {
            let d = File::open(&self.root).map_err(|e| ScrutariError::io(&self.root, e))?;
            d.sync_all().map_err(|e| ScrutariError::io(&self.root, e))?;
        }
        Ok(())
    }

    fn list(&self) -> Result<Vec<PathBuf>> {
        let rd = std::fs::read_dir(&self.root).map_err(|e| ScrutariError::io(&self.root, e))?;
        let mut out = Vec::new();
        for entry in rd {
            let entry = entry.map_err(|e| ScrutariError::io(&self.root, e))?;
            if entry
                .file_type()
                .map_err(|e| ScrutariError::io(&self.root, e))?
                .is_file()
            {
                out.push(PathBuf::from(entry.file_name()));
            }
        }
        out.sort();
        Ok(out)
    }

    fn byte_len(&self, path: &Path) -> Result<u64> {
        let full = self.resolve(path);
        std::fs::metadata(&full)
            .map(|m| m.len())
            .map_err(|e| ScrutariError::io(full, e))
    }

    fn clone_box(&self) -> Box<dyn Directory> {
        Box::new(self.clone())
    }
}

/// MmapDirectory 的追加写句柄。
struct MmapDirWriter {
    inner: BufWriter<File>,
    path: PathBuf,
    written: u64,
}

impl IndexFileWriter for MmapDirWriter {
    fn write(&mut self, data: &[u8]) -> Result<()> {
        self.inner
            .write_all(data)
            .map_err(|e| ScrutariError::io(&self.path, e))?;
        self.written += data.len() as u64;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<u64> {
        self.inner
            .flush()
            .map_err(|e| ScrutariError::io(&self.path, e))?;
        let f = self
            .inner
            .into_inner()
            .map_err(|e| ScrutariError::io(&self.path, e.into_error()))?;
        f.sync_all().map_err(|e| ScrutariError::io(&self.path, e))?;
        Ok(self.written)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_mmap_zero_copy_read() {
        let tmp = TempDir::new().unwrap();
        let d = MmapDirectory::new(tmp.path()).unwrap();
        let mut w = d.create_write(Path::new("a.bin")).unwrap();
        w.write(&[1, 2, 3, 4, 5]).unwrap();
        w.finish().unwrap();

        let slice = d.open_read(Path::new("a.bin")).unwrap();
        assert_eq!(slice.len(), 5);
        let zc = slice.zero_copy(1, 3).unwrap();
        assert_eq!(zc, &[2, 3, 4]);

        let sub = slice.slice(2, 5).unwrap();
        assert_eq!(sub.zero_copy(0, 3).unwrap(), &[3, 4, 5]);

        let mut buf = [0u8; 2];
        slice.read_at(3, &mut buf).unwrap();
        assert_eq!(&buf, &[4, 5]);
    }

    #[test]
    fn test_mmap_empty_file() {
        let tmp = TempDir::new().unwrap();
        let d = MmapDirectory::new(tmp.path()).unwrap();
        let w = d.create_write(Path::new("e.bin")).unwrap();
        w.finish().unwrap();
        let slice = d.open_read(Path::new("e.bin")).unwrap();
        assert_eq!(slice.len(), 0);
        assert!(slice.is_empty());
    }
}
