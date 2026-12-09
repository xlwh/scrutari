//! 文件系统 Directory。

use crate::directory::{DataBackend, FileSlice, IndexFileWriter};
use crate::error::{Result, ScrutariError};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use super::Directory;

/// 基于文件系统的目录实现。
#[derive(Debug, Clone)]
pub struct FsDirectory {
    root: PathBuf,
}

impl FsDirectory {
    /// 创建以 `root` 为根的文件目录（目录不存在则创建）。
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root).map_err(|e| ScrutariError::io(&root, e))?;
        Ok(FsDirectory { root })
    }

    /// 根目录路径。
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn resolve(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        }
    }
}

impl Directory for FsDirectory {
    fn open_read(&self, path: &Path) -> Result<FileSlice> {
        let full = self.resolve(path);
        let f = File::open(&full).map_err(|e| ScrutariError::io(&full, e))?;
        let len = f.metadata().map_err(|e| ScrutariError::io(&full, e))?.len();
        Ok(FileSlice {
            backend: DataBackend::File(f),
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
        Ok(Box::new(FsFileWriter {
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
        // fsync 目录本身，保证 rename/create 的元数据落盘（unix）。
        #[cfg(unix)]
        let d = File::open(&self.root).map_err(|e| ScrutariError::io(&self.root, e))?;
        #[cfg(unix)]
        d.sync_all().map_err(|e| ScrutariError::io(&self.root, e))?;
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

/// FsDirectory 的追加写句柄。
struct FsFileWriter {
    inner: BufWriter<File>,
    path: PathBuf,
    written: u64,
}

impl IndexFileWriter for FsFileWriter {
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

    fn dir() -> (TempDir, FsDirectory) {
        let tmp = TempDir::new().unwrap();
        let d = FsDirectory::new(tmp.path()).unwrap();
        (tmp, d)
    }

    #[test]
    fn test_write_read_roundtrip() {
        let (_t, d) = dir();
        let path = Path::new("a.bin");
        let mut w = d.create_write(path).unwrap();
        w.write(b"hello").unwrap();
        w.write(b" world").unwrap();
        let n = w.finish().unwrap();
        assert_eq!(n, 11);

        let slice = d.open_read(path).unwrap();
        assert_eq!(slice.len(), 11);
        let mut buf = [0u8; 11];
        slice.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"hello world");

        let sub = slice.slice(6, 11).unwrap();
        let mut b2 = [0u8; 5];
        sub.read_at(0, &mut b2).unwrap();
        assert_eq!(&b2, b"world");
    }

    #[test]
    fn test_rename_exists_remove_list() {
        let (_t, d) = dir();
        let mut w = d.create_write(Path::new("old.bin")).unwrap();
        w.write(b"x").unwrap();
        w.finish().unwrap();

        assert!(d.exists(Path::new("old.bin")).unwrap());
        d.rename(Path::new("old.bin"), Path::new("new.bin"))
            .unwrap();
        assert!(!d.exists(Path::new("old.bin")).unwrap());
        assert!(d.exists(Path::new("new.bin")).unwrap());

        let list = d.list().unwrap();
        assert_eq!(list, vec![PathBuf::from("new.bin")]);

        d.remove(Path::new("new.bin")).unwrap();
        assert!(!d.exists(Path::new("new.bin")).unwrap());
        assert!(matches!(
            d.remove(Path::new("new.bin")),
            Err(ScrutariError::NotFound(_))
        ));
    }

    #[test]
    fn test_sync_and_len() {
        let (_t, d) = dir();
        let mut w = d.create_write(Path::new("s.bin")).unwrap();
        w.write(&[1, 2, 3]).unwrap();
        w.finish().unwrap();
        d.sync().unwrap();
        assert_eq!(d.byte_len(Path::new("s.bin")).unwrap(), 3);
    }

    #[test]
    fn test_read_at_out_of_bounds() {
        let (_t, d) = dir();
        let mut w = d.create_write(Path::new("b.bin")).unwrap();
        w.write(&[1, 2]).unwrap();
        w.finish().unwrap();
        let slice = d.open_read(Path::new("b.bin")).unwrap();
        let mut buf = [0u8; 3];
        assert!(slice.read_at(0, &mut buf).is_err());
    }
}
