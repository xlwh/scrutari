//! IndexReader：MVCC 快照视图（ArcSwap 发布 + FileGuard 引用保护）。

use crate::directory::cleaner::{DirectoryCleaner, FileGuard, FileRefs};
use crate::directory::Directory;
use crate::error::Result;
use crate::formats::meta::SegmentMeta;
use crate::index::index_meta::{read_index_meta, IndexMeta};
use crate::index::segment_reader::SegmentReader;
use arc_swap::ArcSwap;
use std::sync::Arc;

/// 一个已提交状态快照：段 reader 集合 + 文件守卫。
#[derive(Debug)]
pub struct IndexState {
    /// 提交代。
    pub generation: u64,
    /// 全局字段注册表（id → meta）。
    pub fields: Vec<crate::formats::meta::FieldMeta>,
    /// 段 reader（按提交顺序）。
    pub segments: Vec<Arc<SegmentReader>>,
    /// 文件守卫（快照存续期间 cleaner 不删这些文件）。
    _guards: Vec<FileGuard>,
}

impl IndexState {
    /// 总文档数（含已删除）。
    pub fn doc_count(&self) -> u32 {
        self.segments.iter().map(|s| s.doc_count()).sum()
    }

    /// 存活文档数。
    pub fn live_doc_count(&self) -> u32 {
        self.segments.iter().map(|s| s.live_doc_count()).sum()
    }

    /// 段列表。
    pub fn segments(&self) -> &[Arc<SegmentReader>] {
        &self.segments
    }

    /// 按名称取字段 id。
    pub fn field_id(&self, name: &str) -> Option<u32> {
        self.fields.iter().find(|f| f.name == name).map(|f| f.id)
    }
}

/// 索引只读句柄（可多线程共享；`reload` 拉取新提交）。
#[derive(Debug)]
pub struct IndexReader {
    dir: Box<dyn Directory>,
    refs: Arc<FileRefs>,
    current: ArcSwap<IndexState>,
}

impl IndexReader {
    /// 打开 reader（独立引用计数——仅适用于无并发 writer 清理的场景）。
    pub fn open(dir: Box<dyn Directory>) -> Result<Self> {
        Self::open_with_refs(dir, Arc::new(FileRefs::new()))
    }

    /// 打开 reader 并与指定引用计数器共享（writer 路径：与 writer 的 cleaner 共享）。
    pub fn open_with_refs(dir: Box<dyn Directory>, refs: Arc<FileRefs>) -> Result<Self> {
        let state = Self::load_state(dir.as_ref(), &refs)?;
        Ok(IndexReader {
            dir,
            refs,
            current: ArcSwap::from_pointee(state),
        })
    }

    /// 从磁盘加载状态快照。
    fn load_state(dir: &dyn Directory, refs: &Arc<FileRefs>) -> Result<IndexState> {
        let meta: IndexMeta = read_index_meta(dir)?;
        let cleaner = DirectoryCleaner::new(Arc::clone(refs));
        let mut segments = Vec::with_capacity(meta.segments.len());
        let mut guards = Vec::new();
        for entry in &meta.segments {
            // 保护本快照引用的全部段文件
            for f in &entry.files {
                guards.push(cleaner.guard(f.clone()));
            }
            // 段自述 meta（字段统计权威：docs_with_field/total_term_freq）
            let seg_json = {
                let seg_meta_name = format!("{}.meta.json", entry.name);
                let slice = dir.open_read(std::path::Path::new(&seg_meta_name))?;
                let mut buf = vec![0u8; slice.len() as usize];
                if !buf.is_empty() {
                    slice.read_at(0, &mut buf)?;
                }
                SegmentMeta::from_json(&buf)?
            };
            let smeta = SegmentMeta {
                name: entry.name.clone(),
                doc_count: entry.doc_count,
                live_doc_count: entry.live_doc_count,
                version: entry.version,
                files: entry.files.clone(),
                fields: seg_json.fields,
            };
            segments.push(Arc::new(SegmentReader::open(dir, smeta, false)?));
        }
        Ok(IndexState {
            generation: meta.generation,
            fields: meta.fields,
            segments,
            _guards: guards,
        })
    }

    /// 当前快照（Arc，读侧零拷贝共享）。
    pub fn snapshot(&self) -> Arc<IndexState> {
        self.current.load_full()
    }

    /// 当前 generation。
    pub fn generation(&self) -> u64 {
        self.current.load().generation
    }

    /// 重新加载磁盘上的 index_meta（writer commit 后调用以看到新状态）。
    pub fn reload(&self) -> Result<()> {
        let state = Self::load_state(self.dir.as_ref(), &self.refs)?;
        self.current.store(Arc::new(state));
        Ok(())
    }
}
