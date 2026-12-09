//! 段合并（M5c，设计决策 D13）：
//! - [`merge_segments`]：多源段 → 单新段。doc id 重映射（过滤被删），
//!   postings 重编码（term 归并 + pos/pay 直拷），stored/norms/fastfield/
//!   existence/ticks 逐 doc 重写；合并段无 docs_mask。
//! - [`MergePolicy`] + 内置策略（tier/docs/size，对齐 iresearch
//!   consolidate_options 语义）。

use crate::common::bitmap::DocsMask;
use crate::directory::Directory;
use crate::error::Result;
use crate::formats::fastfield::FFType;
use crate::formats::meta::FieldMeta;
use crate::index::index_meta::SegmentEntry;
use crate::index::segment_reader::SegmentReader;
use crate::index::segment_writer::SegmentWriter;
use crate::index::{FieldFeatures, PostingBuf};
use std::collections::BTreeMap;
use std::path::Path;

/// 合并策略：从当前段集合选择待合并段。
///
/// 返回段名集合；长度 < 2 表示无需合并（consolidate 直接返回 None）。
pub trait MergePolicy: Send + Sync {
    /// 选择待合并段。
    fn pick(&self, segments: &[SegmentEntry]) -> Vec<String>;
}

/// tier 策略：取最小的 K 段合并（K = segments_per_merge），
/// 要求同批大小相近（最大段 ≤ 最小段 × 3）——对齐 iresearch tier_tier 语义。
#[derive(Debug, Clone)]
pub struct TierPolicy {
    /// 单次合并的段数阈值。
    pub segments_per_merge: usize,
}

impl MergePolicy for TierPolicy {
    fn pick(&self, segments: &[SegmentEntry]) -> Vec<String> {
        let k = self.segments_per_merge.max(2);
        if segments.len() < k {
            return Vec::new();
        }
        let mut sorted: Vec<&SegmentEntry> = segments.iter().collect();
        sorted.sort_by_key(|s| s.live_doc_count);
        let batch = &sorted[..k];
        let min = batch[0].live_doc_count.max(1);
        if batch[k - 1].live_doc_count <= min * 3 {
            batch.iter().map(|s| s.name.clone()).collect()
        } else {
            Vec::new()
        }
    }
}

/// docs 数策略：合并所有 live_doc_count < below_docs 的段（≥2 时）。
#[derive(Debug, Clone)]
pub struct DocsPolicy {
    /// 参与合并的段文档数上限。
    pub below_docs: u32,
}

impl MergePolicy for DocsPolicy {
    fn pick(&self, segments: &[SegmentEntry]) -> Vec<String> {
        let picked: Vec<String> = segments
            .iter()
            .filter(|s| s.live_doc_count < self.below_docs)
            .map(|s| s.name.clone())
            .collect();
        if picked.len() >= 2 {
            picked
        } else {
            Vec::new()
        }
    }
}

/// size 策略：合并所有 byte_size < below_bytes 的段（≥2 时）。
#[derive(Debug, Clone)]
pub struct SizePolicy {
    /// 参与合并的段字节上限。
    pub below_bytes: u64,
}

impl MergePolicy for SizePolicy {
    fn pick(&self, segments: &[SegmentEntry]) -> Vec<String> {
        let picked: Vec<String> = segments
            .iter()
            .filter(|s| s.byte_size < self.below_bytes)
            .map(|s| s.name.clone())
            .collect();
        if picked.len() >= 2 {
            picked
        } else {
            Vec::new()
        }
    }
}

/// 由全局字段注册表重建 FieldFeatures（合并写入端字段注册用）。
fn features_of(f: &FieldMeta) -> FieldFeatures {
    FieldFeatures {
        freq: true,
        pos: f.pos,
        offsets: f.offsets,
        norms: f.norms,
        values: f.ff_type.and_then(FFType::from_u8),
    }
}

/// 合并多源段为单个新段。
///
/// 返回 (新段 SegmentEntry, 新段 per-doc ticks)。合并段无 docs_mask
/// （live doc 已过滤、id 重映射连续）。
pub fn merge_segments(
    dir: &dyn Directory,
    name: &str,
    fields: &[FieldMeta],
    sources: &[SegmentReader],
) -> Result<(SegmentEntry, Vec<u64>)> {
    // ---- 1. doc id 重映射（过滤被删；跨源连续）----
    // maps[si][old_doc] = Some(new_doc) / None（被删）
    // live_origins[new_doc] = (si, old_doc)（O(1) 反查）
    let mut maps: Vec<Vec<Option<u32>>> = Vec::with_capacity(sources.len());
    let mut live_origins: Vec<(usize, u32)> = Vec::new();
    let mut total_live: u32 = 0;
    for (si, seg) in sources.iter().enumerate() {
        let mut m = Vec::with_capacity(seg.doc_count() as usize);
        for doc in 0..seg.doc_count() {
            if seg.is_masked(doc) {
                m.push(None);
            } else {
                m.push(Some(total_live));
                live_origins.push((si, doc));
                total_live += 1;
            }
        }
        maps.push(m);
    }
    if total_live == 0 {
        // 全空合并：写空段（合法；IndexMeta 保留条目避免段丢失语义歧义）
        let mut writer = SegmentWriter::new(name);
        for f in fields {
            writer.field_or_register(&f.name, features_of(f))?;
        }
        let meta = writer.finish(dir)?;
        return Ok((
            SegmentEntry {
                name: name.to_string(),
                doc_count: 0,
                live_doc_count: 0,
                version: 0,
                files: meta.files,
                byte_size: 0,
            },
            Vec::new(),
        ));
    }

    // ---- 2. 构造合并写入器（字段按全局 id 顺序注册）----
    let mut writer = SegmentWriter::new(name);
    for f in fields {
        writer.field_or_register(&f.name, features_of(f))?;
    }

    // ---- 3. postings 重编码（逐字段逐 term 归并）----
    // per-field live doc 集合（docs_with_field）与总频率
    let mut field_docs: Vec<DocsMask> = vec![DocsMask::new(); fields.len()];
    for f in fields.iter() {
        let fid = f.id as usize;
        if fid >= fields.len() {
            continue;
        }
        // 收集跨段 term → [(源段序, TermMeta)]
        let mut term_map: BTreeMap<Vec<u8>, Vec<(usize, crate::formats::terms::TermMeta)>> =
            BTreeMap::new();
        for (si, seg) in sources.iter().enumerate() {
            let mut it = seg.terms_iter(f.id)?;
            while let Some(e) = it.next_entry()? {
                term_map.entry(e.term).or_default().push((si, e.meta));
            }
        }
        let mut total_term_freq: u64 = 0;
        let has_pos = f.pos || f.offsets;
        let has_off = f.offsets;
        for (term, srcs) in term_map {
            let mut pb = PostingBuf::default();
            for (si, tm) in srcs {
                let seg = &sources[si];
                let mut it = seg.postings(f.id, &tm)?;
                while let Some((doc, freq)) = it.advance() {
                    let Some(nd) = maps[si][doc as usize] else {
                        continue; // 已删 doc 丢弃
                    };
                    let positions: &[u32] = if has_pos {
                        it.positions().unwrap_or(&[])
                    } else {
                        &[]
                    };
                    let offsets: &[(u32, u32)] = if has_off {
                        it.offsets().unwrap_or(&[])
                    } else {
                        &[]
                    };
                    pb.merge_doc(nd, freq, positions, offsets);
                    total_term_freq += freq as u64;
                    field_docs[fid].insert(nd);
                }
            }
            if pb.docs.is_empty() {
                continue;
            }
            writer.fields[fid].terms.insert(term, pb);
        }
        writer.fields[fid].docs_with_field = field_docs[fid].len() as u32;
        writer.fields[fid].total_term_freq = total_term_freq;
    }

    // ---- 4. 逐 doc 重写 stored/norms/fastfield（新 doc 顺序 = 合并序）----
    let mut doc_ticks: Vec<u64> = Vec::with_capacity(total_live as usize);
    for nd in 0..total_live {
        // O(1) 反查 (si, old_doc)
        let (si, old_doc) = live_origins[nd as usize];
        let seg = &sources[si];
        writer.start_doc();
        for f in fields {
            // norms
            if f.norms {
                let n = seg.norm(f.id, old_doc)?.unwrap_or(0);
                writer.set_norm(f.id, n)?;
            }
            // stored
            if let Some(sd) = seg.stored(old_doc)? {
                for g in fields {
                    if let Some(v) = sd.get(g.id as u16) {
                        writer.add_stored(g.id as u16, v);
                    }
                }
            }
            // fastfield：仅显式设置过的 doc 走 add_value（重建 existence）；
            // 未设置 doc = 稠密零值（add_value 跳过 → 默认零，与源列一致）
            if f.ff_type.is_some() {
                if let (Some(col), Some(ex)) = (seg.fastfield(f.id), seg.field_exists_docs(f.id)) {
                    if ex.contains(old_doc) {
                        let v = col.get(old_doc)?;
                        writer.add_value(f.id, v)?;
                    }
                }
            }
        }
        // tick 保留源值（删除查询按 tick 遮蔽的语义跨合并保持）
        doc_ticks.push(seg.tick(old_doc)?.unwrap_or(0));
        writer.end_doc();
    }

    // ---- 5. flush + ticks + meta.json ----
    let mut meta = writer.finish(dir)?;
    let ticks_name = format!("{name}.ticks");
    let mut out = Vec::with_capacity(24 + doc_ticks.len() * 8);
    crate::formats::write_header(&mut out, crate::formats::FileKind::Ticks, b"");
    let body_off = out.len();
    for t in &doc_ticks {
        out.extend_from_slice(&t.to_le_bytes());
    }
    crate::formats::write_footer(&mut out, body_off);
    crate::formats::write_bytes(dir, Path::new(&ticks_name), &out)?;
    meta.files.push(ticks_name);

    let json = meta.to_json()?;
    crate::formats::write_bytes(dir, Path::new(&format!("{name}.meta.json")), &json)?;

    let entry = SegmentEntry {
        name: name.to_string(),
        doc_count: total_live,
        live_doc_count: total_live,
        version: 0,
        files: meta.files,
        byte_size: 0, // consolidate 侧重算
    };
    Ok((entry, doc_ticks))
}

/// 段字节大小：Σ 该段全部文件的长度（按 `{name}.` 前缀扫描目录）。
pub fn segment_byte_size(dir: &dyn Directory, name: &str) -> Result<u64> {
    let mut total = 0u64;
    // 段文件按前缀扫描（含 .doc/.pos/.pay/.trm/.fst/.sf/.n*/.ff*/.ex*/.ticks/.mask*）
    for f in dir.list()? {
        let s = f.to_string_lossy().into_owned();
        if s.starts_with(&format!("{name}.")) {
            let slice = dir.open_read(std::path::Path::new(&s))?;
            total += slice.len();
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::index_meta::SegmentEntry;

    fn entry(name: &str, live: u32, bytes: u64) -> SegmentEntry {
        SegmentEntry {
            name: name.to_string(),
            doc_count: live,
            live_doc_count: live,
            version: 0,
            files: Vec::new(),
            byte_size: bytes,
        }
    }

    #[test]
    fn test_tier_policy_same_tier() {
        let p = TierPolicy {
            segments_per_merge: 3,
        };
        let segs = vec![entry("a", 100, 0), entry("b", 120, 0), entry("c", 130, 0)];
        assert_eq!(p.pick(&segs).len(), 3);
        // 大小悬殊（>3x）→ 不合并
        let segs = vec![entry("a", 10, 0), entry("b", 100, 0), entry("c", 500, 0)];
        assert!(p.pick(&segs).is_empty());
    }

    #[test]
    fn test_docs_policy() {
        let p = DocsPolicy { below_docs: 50 };
        let segs = vec![entry("a", 10, 0), entry("b", 49, 0), entry("c", 500, 0)];
        assert_eq!(p.pick(&segs), vec!["a".to_string(), "b".to_string()]);
        // 只有一个小段 → 不合并
        let segs = vec![entry("a", 10, 0), entry("c", 500, 0)];
        assert!(p.pick(&segs).is_empty());
    }

    #[test]
    fn test_size_policy() {
        let p = SizePolicy { below_bytes: 1000 };
        let segs = vec![
            entry("a", 10, 800),
            entry("b", 49, 900),
            entry("c", 500, 5000),
        ];
        assert_eq!(p.pick(&segs), vec!["a".to_string(), "b".to_string()]);
    }
}
