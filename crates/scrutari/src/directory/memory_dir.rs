//! 内存 Directory（测试与纯内存索引场景，对齐 iresearch MemoryDirectory）。

use crate::directory::{DataBackend, FileSlice, IndexFileWriter};
use crate::error::{Result, ScrutariError};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::Directory;

/// 纯内存目录实现：文件存于进程内 HashMap。
#[derive(Debug, Clone)]
pub struct MemoryDirectory {
    files: Arc<Mutex<HashMap<PathBuf, Arc<Vec<u8>>>>>,
}

impl Default for MemoryDirectory {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryDirectory {
    /// 创建空目录。
    pub fn new() -> Self {
        MemoryDirectory {
            files: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn key(&self, path: &Path) -> PathBuf {
        path.to_path_buf()
    }
}

impl Directory for MemoryDirectory {
    fn open_read(&self, path: &Path) -> Result<FileSlice> {
        let key = self.key(path);
        let files = self.files.lock().unwrap();
        let data = files
            .get(&key)
            .ok_or_else(|| ScrutariError::NotFound(key.clone()))?;
        let len = data.len() as u64;
        Ok(FileSlice {
            backend: DataBackend::Memory(Arc::clone(data)),
            path: key,
            start: 0,
            len,
        })
    }

    fn create_write(&self, path: &Path) -> Result<Box<dyn IndexFileWriter>> {
        let key = self.key(path);
        Ok(Box::new(MemFileWriter {
            dir: Arc::clone(&self.files),
            key,
            buf: Vec::new(),
        }))
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        Ok(self.files.lock().unwrap().contains_key(&self.key(path)))
    }

    fn remove(&self, path: &Path) -> Result<()> {
        let key = self.key(path);
        self.files
            .lock()
            .unwrap()
            .remove(&key)
            .map(|_| ())
            .ok_or(ScrutariError::NotFound(key))
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        let a = self.key(from);
        let b = self.key(to);
        let mut files = self.files.lock().unwrap();
        let v = files
            .remove(&a)
            .ok_or_else(|| ScrutariError::NotFound(a.clone()))?;
        files.insert(b, v);
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn list(&self) -> Result<Vec<PathBuf>> {
        let files = self.files.lock().unwrap();
        let mut out: Vec<PathBuf> = files.keys().cloned().collect();
        out.sort();
        Ok(out)
    }

    fn byte_len(&self, path: &Path) -> Result<u64> {
        let files = self.files.lock().unwrap();
        let data = files
            .get(&self.key(path))
            .ok_or_else(|| ScrutariError::NotFound(path.to_path_buf()))?;
        Ok(data.len() as u64)
    }

    fn clone_box(&self) -> Box<dyn Directory> {
        Box::new(self.clone())
    }
}

/// MemoryDirectory 的写句柄：finalize 时写入目录。
struct MemFileWriter {
    dir: Arc<Mutex<HashMap<PathBuf, Arc<Vec<u8>>>>>,
    key: PathBuf,
    buf: Vec<u8>,
}

impl IndexFileWriter for MemFileWriter {
    fn write(&mut self, data: &[u8]) -> Result<()> {
        self.buf.extend_from_slice(data);
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<u64> {
        let n = self.buf.len() as u64;
        self.dir
            .lock()
            .unwrap()
            .insert(self.key, Arc::new(self.buf));
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn test_memory_roundtrip() {
        let d = MemoryDirectory::new();
        let mut w = d.create_write(Path::new("m.bin")).unwrap();
        w.write(&[9, 8, 7]).unwrap();
        w.finish().unwrap();

        let slice = d.open_read(Path::new("m.bin")).unwrap();
        assert_eq!(slice.len(), 3);
        let zc = slice.zero_copy(0, 3).unwrap();
        assert_eq!(zc, &[9, 8, 7]);

        d.rename(Path::new("m.bin"), Path::new("m2.bin")).unwrap();
        assert!(!d.exists(Path::new("m.bin")).unwrap());
        assert!(d.exists(Path::new("m2.bin")).unwrap());
    }

    #[test]
    fn test_memory_not_found() {
        let d = MemoryDirectory::new();
        assert!(matches!(
            d.open_read(Path::new("nope")),
            Err(ScrutariError::NotFound(_))
        ));
    }

    #[test]
    fn test_memory_shared_between_threads() {
        let d = MemoryDirectory::new();
        let mut w = d.create_write(Path::new("s.bin")).unwrap();
        w.write(b"shared").unwrap();
        w.finish().unwrap();

        let d2 = d.clone();
        let h = thread::spawn(move || {
            let slice = d2.open_read(Path::new("s.bin")).unwrap();
            slice.zero_copy(0, 6).unwrap().to_vec()
        });
        assert_eq!(h.join().unwrap(), b"shared");
    }
}
