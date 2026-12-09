//! IndexMeta：索引级元数据 + 两阶段原子提交（.tmp → fsync → rename）。

use crate::error::{Result, ScrutariError};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// 索引中的段条目。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SegmentEntry {
    /// 段名（文件名前缀）。
    pub name: String,
    /// 文档数（含已删除）。
    pub doc_count: u32,
    /// 存活文档数（docs_mask 过滤后）。
    pub live_doc_count: u32,
    /// 段版本（docs_mask 每次变更 +2，对齐 iresearch）。
    pub version: u32,
    /// 段文件清单（相对名，含 mask/ticks）。
    pub files: Vec<String>,
    /// 段文件总字节（SizePolicy 用；旧 meta 缺省 0）。
    #[serde(default)]
    pub byte_size: u64,
}

/// 索引元数据。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct IndexMeta {
    /// 提交代（每次 commit +1）。
    pub generation: u64,
    /// 段名计数器（seg_{:06} 单调）。
    pub segment_counter: u64,
    /// 全局字段注册表（id → name + features），保证跨段 id 一致。
    pub fields: Vec<crate::formats::meta::FieldMeta>,
    /// 活跃段列表。
    pub segments: Vec<SegmentEntry>,
}

/// meta 文件名。
pub const INDEX_META_FILE: &str = "index_meta.json";
/// 两阶段临时文件名。
pub const INDEX_META_TMP: &str = "index_meta.json.tmp";

/// 读取 index_meta（不存在 → 空 index）。
pub fn read_index_meta(dir: &dyn crate::directory::Directory) -> Result<IndexMeta> {
    if !dir.exists(Path::new(INDEX_META_FILE))? {
        return Ok(IndexMeta::default());
    }
    let slice = dir.open_read(Path::new(INDEX_META_FILE))?;
    let mut buf = vec![0u8; slice.len() as usize];
    if !buf.is_empty() {
        slice.read_at(0, &mut buf)?;
    }
    serde_json::from_slice(&buf)
        .map_err(|e| ScrutariError::CorruptedMsg(format!("index_meta: {e}")))
}

/// 两阶段提交：写 .tmp → fsync → rename。
pub fn write_index_meta(dir: &dyn crate::directory::Directory, meta: &IndexMeta) -> Result<()> {
    let json = serde_json::to_vec_pretty(meta)
        .map_err(|e| ScrutariError::CorruptedMsg(format!("index_meta serialize: {e}")))?;
    {
        let mut w = dir.create_write(Path::new(INDEX_META_TMP))?;
        w.write(&json)?;
        w.finish()?;
    }
    dir.sync()?;
    dir.rename(Path::new(INDEX_META_TMP), Path::new(INDEX_META_FILE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directory::{Directory as _, MemoryDirectory};

    #[test]
    fn test_index_meta_roundtrip_and_two_phase() {
        let dir = MemoryDirectory::new();
        assert_eq!(read_index_meta(&dir).unwrap().generation, 0);
        let meta = IndexMeta {
            generation: 7,
            segment_counter: 3,
            fields: vec![crate::formats::meta::FieldMeta::new(
                0, "f", true, false, true,
            )],
            segments: vec![SegmentEntry {
                name: "seg_000000".into(),
                doc_count: 5,
                live_doc_count: 5,
                version: 2,
                files: vec!["seg_000000.doc".into()],
                byte_size: 0,
            }],
        };
        write_index_meta(&dir, &meta).unwrap();
        assert!(!dir.exists(Path::new(INDEX_META_TMP)).unwrap());
        let got = read_index_meta(&dir).unwrap();
        assert_eq!(got.generation, 7);
        assert_eq!(got.segments.len(), 1);
        assert_eq!(got.segments[0].name, "seg_000000");
    }
}
