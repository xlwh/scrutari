//! DirectoryCleaner：按引用计数清理未使用文件。
//!
//! 对齐 iresearch directory_cleaner 语义：reader 打开时对 meta.files 中的文件
//! acquire 引用；clean 时 refcount==0 的文件可被安全删除。

use crate::directory::Directory;
use crate::error::Result;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 文件引用计数器。
#[derive(Debug, Default)]
pub struct FileRefs {
    refs: Mutex<HashMap<PathBuf, u32>>,
}

impl FileRefs {
    /// 创建空计数器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前引用计数。
    pub fn refcount(&self, path: &Path) -> u32 {
        self.refs.lock().get(path).copied().unwrap_or(0)
    }

    /// 引用计数加一并返回守卫；守卫 Drop 时自动减一。
    pub fn acquire(self: &Arc<Self>, path: impl Into<PathBuf>) -> FileGuard {
        let path = path.into();
        *self.refs.lock().entry(path.clone()).or_insert(0) += 1;
        FileGuard {
            refs: Arc::clone(self),
            path,
        }
    }
}

/// 文件引用守卫：持有期间该文件不会被 cleaner 删除。
#[derive(Debug)]
pub struct FileGuard {
    refs: Arc<FileRefs>,
    path: PathBuf,
}

impl FileGuard {
    /// 受保护的文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileGuard {
    fn drop(&mut self) {
        let mut refs = self.refs.refs.lock();
        if let Some(c) = refs.get_mut(&self.path) {
            *c -= 1;
            if *c == 0 {
                refs.remove(&self.path);
            }
        }
    }
}

/// 目录清理器：扫描目录删除无引用文件。
#[derive(Debug)]
pub struct DirectoryCleaner {
    refs: Arc<FileRefs>,
}

impl DirectoryCleaner {
    /// 基于给定引用计数器创建。
    pub fn new(refs: Arc<FileRefs>) -> Self {
        DirectoryCleaner { refs }
    }

    /// 获取某文件的引用守卫。
    pub fn guard(&self, path: impl Into<PathBuf>) -> FileGuard {
        self.refs.acquire(path)
    }

    /// 扫描目录，删除 refcount==0 的文件。
    ///
    /// 索引级元数据（`index_meta.json`/`.tmp`）永不清除；段级
    /// `{seg}.meta.json` 与普通文件同样走引用计数（commit/consolidate 的
    /// meta_guards 保护当前段，旧段 meta.json 随旧段一并清理）。
    /// 返回被删除的文件列表。refcount>0 的文件保持不动。
    pub fn clean(&self, dir: &dyn Directory) -> Result<Vec<PathBuf>> {
        let mut removed = Vec::new();
        for f in dir.list()? {
            let s = f.to_string_lossy();
            if s == "index_meta.json" || s.starts_with("index_meta.json.tmp") {
                continue;
            }
            if self.refs.refcount(&f) == 0 {
                match dir.remove(&f) {
                    Ok(()) => removed.push(f),
                    Err(crate::error::ScrutariError::NotFound(_)) => { /* 已被并发删除 */ }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directory::FsDirectory;
    use tempfile::TempDir;

    fn write_file(dir: &FsDirectory, name: &str) {
        let mut w = dir.create_write(Path::new(name)).unwrap();
        w.write(b"x").unwrap();
        w.finish().unwrap();
    }

    #[test]
    fn test_clean_unreferenced_only() {
        let tmp = TempDir::new().unwrap();
        let dir = FsDirectory::new(tmp.path()).unwrap();
        write_file(&dir, "live.bin");
        write_file(&dir, "dead.bin");

        let cleaner = DirectoryCleaner::new(Arc::new(FileRefs::new()));
        {
            let _g = cleaner.guard("live.bin");
            let removed = cleaner.clean(&dir).unwrap();
            assert_eq!(removed, vec![PathBuf::from("dead.bin")]);
        }

        // guard 释放后可清理
        let removed = cleaner.clean(&dir).unwrap();
        assert_eq!(removed, vec![PathBuf::from("live.bin")]);
        assert!(dir.list().unwrap().is_empty());
    }

    #[test]
    fn test_double_guard_refcount() {
        let tmp = TempDir::new().unwrap();
        let dir = FsDirectory::new(tmp.path()).unwrap();
        write_file(&dir, "a.bin");

        let cleaner = DirectoryCleaner::new(Arc::new(FileRefs::new()));
        let g1 = cleaner.guard("a.bin");
        let g2 = cleaner.guard("a.bin");
        assert_eq!(g1.path(), Path::new("a.bin"));
        drop(g1);
        // g2 仍持有引用
        let removed = cleaner.clean(&dir).unwrap();
        assert!(removed.is_empty());
        drop(g2);
        let removed = cleaner.clean(&dir).unwrap();
        assert_eq!(removed, vec![PathBuf::from("a.bin")]);
    }
}
