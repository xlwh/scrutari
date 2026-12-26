//! 段合并（M5c，设计决策 D13）：
//! - [`merge_segments`]：多源段 → 单新段。doc id 重映射（过滤被删），
//!   postings 重编码（term 归并 + pos/pay 直拷），stored/norms/fastfield/
//!   existence/ticks 逐 doc 重写；合并段无 docs_mask。
//! - [`MergePolicy`] + 内置策略（tier/docs/size，对齐 iresearch
//!   consolidate_options 语义）。

use crate::common::bitmap::DocsMask;
use crate::directory::Directory;
use crate::error::Result;
use crate::formats::fastfield::{iter_values, FFType, FFValue};
use crate::formats::meta::FieldMeta;
use crate::index::index_meta::SegmentEntry;
use crate::index::segment_reader::SegmentReader;
use crate::index::segment_writer::SegmentWriter;
use crate::index::{FieldFeatures, PostingBuf};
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

/// P8：写侧自动合并策略（commit 尾部触发，与手动 consolidate 同一执行路径）。
///
/// 触发：段数 > `max_segments`；每次选取 live 最少的一批段（≤
/// `max_merge_segments` 段、总 live ≤ `max_merge_docs`、至少 2 段）合并为 1 段。
/// 段数被压在 `max_segments` 附近，查询的 per-segment 固定开销不再随 commit
/// 次数线性放大；代价是同步写放大（merge 吞吐低于写吞吐，生产建议移后台线程）。
#[derive(Debug, Clone)]
pub struct AutoMergePolicy {
    /// 段数超过该值触发合并。
    pub max_segments: usize,
    /// 单次合并最多纳入的段数。
    pub max_merge_segments: usize,
    /// 单次合并纳入的段 live doc 总数上限。
    pub max_merge_docs: u32,
    /// P14：true = commit 仅触发后台合并线程（合并期间不阻塞后续写入 /
    /// 提交；段数在后台被压回阈值内，可用 `wait_background_merge` 同步等待）；
    /// false = 同步合并（原语义，commit 返回前完成）。
    pub background: bool,
}

impl MergePolicy for AutoMergePolicy {
    fn pick(&self, segments: &[SegmentEntry]) -> Vec<String> {
        if segments.len() <= self.max_segments {
            return Vec::new();
        }
        let max_k = self.max_merge_segments.max(2);
        let mut sorted: Vec<&SegmentEntry> = segments.iter().collect();
        sorted.sort_by_key(|s| s.live_doc_count);
        let mut picked: Vec<String> = Vec::new();
        let mut docs_sum: u64 = 0;
        for s in sorted {
            if picked.len() >= max_k {
                break;
            }
            if !picked.is_empty()
                && docs_sum + s.live_doc_count as u64 > self.max_merge_docs as u64
            {
                break;
            }
            docs_sum += s.live_doc_count as u64;
            picked.push(s.name.clone());
        }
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

/// P10：k 路归并堆项（反转序 → 最小堆：term 升序，同 term 按源序号）。
struct Head {
    term: Vec<u8>,
    meta: crate::formats::terms::TermMeta,
    si: usize,
}

impl PartialEq for Head {
    fn eq(&self, other: &Self) -> bool {
        self.term == other.term && self.si == other.si
    }
}
impl Eq for Head {}
impl PartialOrd for Head {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Head {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .term
            .cmp(&self.term)
            .then_with(|| other.si.cmp(&self.si))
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
    let timing = std::env::var("SCRUTARI_MERGE_TIMING").is_ok();
    let t_start = std::time::Instant::now();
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
        let mut iters = Vec::with_capacity(sources.len());
        for seg in sources.iter() {
            iters.push(seg.terms_iter(f.id)?);
        }
        let mut heads: std::collections::BinaryHeap<Head> =
            std::collections::BinaryHeap::with_capacity(iters.len());
        for (si, it) in iters.iter_mut().enumerate() {
            if let Some(e) = it.next_entry()? {
                heads.push(Head {
                    term: e.term,
                    meta: e.meta,
                    si,
                });
            }
        }
        let mut group: Vec<Head> = Vec::with_capacity(8);
        let mut total_term_freq: u64 = 0;
        let has_pos = f.pos || f.offsets;
        let has_off = f.offsets;
        let t_field = std::time::Instant::now();
        let mut out_terms: u64 = 0;
        while let Some(first) = heads.pop() {
            // P10：k 路最小堆归并 + 堆顶 term 直接 move 作输出键（免 clone）；
            // 同 term 多源并联（pop 至堆顶 term 不同为止）
            let term = first.term;
            let first_si = first.si;
            let first_meta = first.meta;
            group.clear();
            let mut sum_docs = first_meta.docs_count as usize;
            let mut sum_freq = first_meta.freq_sum as usize;
            while let Some(h) = heads.peek() {
                if h.term.as_slice() != term.as_slice() {
                    break;
                }
                let h = heads.pop().expect("peeked");
                sum_docs += h.meta.docs_count as usize;
                sum_freq += h.meta.freq_sum as usize;
                group.push(h);
            }
            // P10：按 Σdocs_count/Σfreq_sum 预分配（大 term 免倍增拷贝）
            let mut pb = PostingBuf::with_capacity(sum_docs, sum_freq, has_pos, has_off);
            for j in 0..=group.len() {
                let (si, tm) = if j == 0 {
                    (first_si, first_meta)
                } else {
                    (group[j - 1].si, group[j - 1].meta)
                };
                let seg = &sources[si];
                let mut it = seg.postings(f.id, &tm)?;
                while let Some((doc, freq)) = it.advance() {
                    let Some(nd) = maps[si][doc as usize] else {
                        continue; // 已删 doc 丢弃
                    };
                    let (positions, offsets) = if has_pos || has_off {
                        it.positions_and_offsets()
                    } else {
                        (None, None)
                    };
                    pb.merge_doc(
                        nd,
                        freq,
                        positions.unwrap_or(&[]),
                        offsets.unwrap_or(&[]),
                    );
                    total_term_freq += freq as u64;
                    field_docs[fid].insert(nd);
                }
                if let Some(e) = iters[si].next_entry()? {
                    heads.push(Head {
                        term: e.term,
                        meta: e.meta,
                        si,
                    });
                }
            }
            if pb.docs.is_empty() {
                continue;
            }
            writer.fields[fid].terms.insert(term, pb);
            out_terms += 1;
        }
        if timing {
            eprintln!(
                "[merge] field {} ({}) postings {:.2}s terms {}",
                fid,
                f.name,
                t_field.elapsed().as_secs_f64(),
                out_terms
            );
        }
        writer.fields[fid].docs_with_field = field_docs[fid].len() as u32;
        writer.fields[fid].total_term_freq = total_term_freq;
    }

    // ---- 4. 逐 doc 重写 stored/norms/fastfield（新 doc 顺序 = 合并序）----
    // P8：stored 每 doc 只解码一次（原实现放在 per-field 循环内 → fields² 次）；
    // fastfield 列在进入 doc 循环前整列顺序解包缓存（原 per-doc col.get 每次
    // 重解 1024 值块 + 读盘 → 100k/50 段场景 33s 的主因）。
    let t_postings = t_start.elapsed();
    let mut doc_ticks: Vec<u64> = Vec::with_capacity(total_live as usize);
    let norm_fids: Vec<u32> = fields.iter().filter(|f| f.norms).map(|f| f.id).collect();
    let ff_fids: Vec<u32> = fields
        .iter()
        .filter(|f| f.ff_type.is_some())
        .map(|f| f.id)
        .collect();
    let stored_fids: Vec<u16> = fields.iter().map(|f| f.id as u16).collect();
    let mut ff_vals: Vec<Vec<Option<Vec<FFValue>>>> = Vec::with_capacity(ff_fids.len());
    for &fid in &ff_fids {
        let mut per_src: Vec<Option<Vec<FFValue>>> = Vec::with_capacity(sources.len());
        for seg in sources.iter() {
            per_src.push(match seg.fastfield(fid) {
                Some(col) => Some(iter_values(col)?),
                None => None,
            });
        }
        ff_vals.push(per_src);
    }
    for nd in 0..total_live {
        // O(1) 反查 (si, old_doc)
        let (si, old_doc) = live_origins[nd as usize];
        let seg = &sources[si];
        writer.start_doc();
        // norms
        for &fid in &norm_fids {
            let n = seg.norm(fid, old_doc)?.unwrap_or(0);
            writer.set_norm(fid, n)?;
        }
        // stored（每 doc 一次解码；字段值只保留源段实际存在的）
        if let Some(sd) = seg.stored(old_doc)? {
            for &g in &stored_fids {
                if let Some(v) = sd.get(g) {
                    writer.add_stored(g, v);
                }
            }
        }
        // fastfield：仅显式设置过的 doc 走 add_value（重建 existence）；
        // 未设置 doc = 稠密零值（add_value 跳过 → 默认零，与源列一致）
        for (k, &fid) in ff_fids.iter().enumerate() {
            let Some(Some(vals)) = ff_vals[k].get(si) else {
                continue;
            };
            if seg
                .field_exists_docs(fid)
                .is_some_and(|ex| ex.contains(old_doc))
            {
                let v = vals
                    .get(old_doc as usize)
                    .copied()
                    .unwrap_or_else(|| {
                        seg.fastfield(fid)
                            .map(|c| c.ff_type().zero())
                            .unwrap_or(FFValue::U32(0))
                    });
                writer.add_value(fid, v)?;
            }
        }
        // tick 保留源值（删除查询按 tick 遮蔽的语义跨合并保持）
        doc_ticks.push(seg.tick(old_doc)?.unwrap_or(0));
        writer.end_doc();
    }

    // ---- 5. flush + ticks + meta.json ----
    let t_docs = t_start.elapsed();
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
    if timing {
        eprintln!(
            "[merge] docs={} sources={} step1-3_postings={:.3}s step4_docs={:.3}s step5_finish={:.3}s total={:.3}s",
            total_live,
            sources.len(),
            t_postings.as_secs_f64(),
            (t_docs - t_postings).as_secs_f64(),
            (t_start.elapsed() - t_docs).as_secs_f64(),
            t_start.elapsed().as_secs_f64()
        );
    }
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
