//! EasyReader：快照读 + 搜索 + 结果回读 + 段/字段统计（index_inspector 对齐）。

use crate::schema::{FieldType, Schema};
use scrutari::error::Result;
use scrutari::formats::fastfield::FFValue;
use scrutari::index::IndexReader;
use scrutari::search::{prepare, search, Hit, Query, SearchOptions};

/// stored 值（按 schema 类型解码）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredValue {
    /// Text/Keyword 字段（UTF-8）。
    Text(String),
    /// StoredOnly 字段（原始字节）。
    Bytes(Vec<u8>),
}

/// 段统计。
#[derive(Debug, Clone)]
pub struct SegmentStats {
    /// 段名。
    pub name: String,
    /// 文档数（含已删除）。
    pub doc_count: u32,
    /// 存活文档数。
    pub live_doc_count: u32,
    /// 段文件总字节。
    pub byte_size: u64,
}

/// 字段统计（索引级聚合 = 各段之和）。
#[derive(Debug, Clone)]
pub struct FieldStats {
    /// 字段名。
    pub name: String,
    /// 有 token 的文档数（Σ 各段）。
    pub docs_with_field: u32,
    /// 总出现次数（Σ 各段）。
    pub total_term_freq: u64,
}

/// 索引体检报告。
#[derive(Debug, Clone, Default)]
pub struct Inspection {
    /// 段统计（按 meta 顺序）。
    pub segments: Vec<SegmentStats>,
    /// 字段统计。
    pub fields: Vec<FieldStats>,
}

/// 快照读封装。
#[derive(Debug)]
pub struct EasyReader {
    reader: IndexReader,
    schema: Schema,
}

impl EasyReader {
    /// 创建（由 [`crate::EasyIndex::searcher`]）。
    pub(crate) fn new(reader: IndexReader, schema: Schema) -> Self {
        EasyReader { reader, schema }
    }

    /// schema（只读）。
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// 存活文档总数。
    pub fn live_doc_count(&self) -> u32 {
        self.reader.snapshot().live_doc_count()
    }

    /// 搜索（编译 + 全段执行 + TopK）。
    pub fn search(&self, query: &Query, opts: &SearchOptions) -> Result<Vec<Hit>> {
        let p = prepare(query)?;
        search(&self.reader.snapshot(), &p, opts)
    }

    /// hit 的 stored 字段（schema 声明顺序；Text/Keyword → Text，StoredOnly → Bytes）。
    pub fn stored(&self, hit: &Hit) -> Result<Vec<(String, StoredValue)>> {
        let snap = self.reader.snapshot();
        let seg = &snap.segments()[hit.segment];
        let Some(sd) = seg.stored(hit.doc)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for f in self.schema.fields() {
            let Some(meta) = seg.meta().field_by_name(&f.name) else {
                continue;
            };
            if let Some(v) = sd.get(meta.id as u16) {
                out.push((
                    f.name.clone(),
                    match &f.kind {
                        FieldType::Text { .. } | FieldType::Keyword => {
                            StoredValue::Text(String::from_utf8_lossy(v).into_owned())
                        }
                        FieldType::StoredOnly => StoredValue::Bytes(v.to_vec()),
                        // 数值字段默认不落 stored
                        _ => continue,
                    },
                ));
            }
        }
        Ok(out)
    }

    /// hit 的数值字段 fastfield 值（Number/Float/Double/Boolean）。
    pub fn value(&self, hit: &Hit, field: &str) -> Result<Option<FFValue>> {
        let snap = self.reader.snapshot();
        let seg = &snap.segments()[hit.segment];
        let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
            return Ok(None);
        };
        let Some(ff) = seg.fastfield(fid) else {
            return Ok(None);
        };
        Ok(Some(ff.get(hit.doc)?))
    }

    /// 体检报告（段统计 + 字段统计聚合）。
    pub fn inspect(&self) -> Inspection {
        let snap = self.reader.snapshot();
        let segments = snap
            .segments()
            .iter()
            .map(|seg| SegmentStats {
                name: seg.meta().name.clone(),
                doc_count: seg.doc_count(),
                live_doc_count: seg.live_doc_count(),
                byte_size: segment_byte_size(seg),
            })
            .collect();
        // 字段统计聚合（跨段求和）
        let mut field_map: std::collections::BTreeMap<u32, (String, u32, u64)> =
            std::collections::BTreeMap::new();
        for seg in snap.segments() {
            for f in &seg.meta().fields {
                let e = field_map.entry(f.id).or_insert((f.name.clone(), 0, 0));
                e.1 += f.docs_with_field;
                e.2 += f.total_term_freq;
            }
        }
        let fields = field_map
            .into_iter()
            .map(|(_, (name, docs, tf))| FieldStats {
                name,
                docs_with_field: docs,
                total_term_freq: tf,
            })
            .collect();
        Inspection { segments, fields }
    }
}

/// 段实际字节（meta.files + 段 meta.json；走段自带目录句柄）。
fn segment_byte_size(seg: &scrutari::index::segment_reader::SegmentReader) -> u64 {
    let mut total = 0u64;
    for f in &seg.meta().files {
        if let Ok(slice) = seg.directory().open_read(std::path::Path::new(f)) {
            total += slice.len();
        }
    }
    if let Ok(slice) = seg.directory().open_read(std::path::Path::new(&format!(
        "{}.meta.json",
        seg.meta().name
    ))) {
        total += slice.len();
    }
    total
}
