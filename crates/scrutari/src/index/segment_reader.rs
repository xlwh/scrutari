//! SegmentReader：段只读视图（FST term 查找 + postings/skip + stored + norms + docs_mask）。

use crate::common::bitmap::{mask_deserialize, DocsMask};
use crate::directory::{Directory, FileSlice};
use fst::IntoStreamer;

/// fst::map::Stream → std Iterator 适配器（key 拷贝为 owned）。
struct FstStreamAdapter<'m>(fst::map::Stream<'m, fst::automaton::AlwaysMatch>);

impl<'m> Iterator for FstStreamAdapter<'m> {
    type Item = (Vec<u8>, u64);

    fn next(&mut self) -> Option<Self::Item> {
        use fst::Streamer;
        self.0.next().map(|(k, v)| (k.to_vec(), v))
    }
}
use crate::error::{Result, ScrutariError};
use crate::formats::meta::SegmentMeta;
use crate::formats::postings::PostingsIter;
use crate::formats::stored::{StoredDoc, StoredFieldsReader};
use crate::formats::terms::{TermEntry, TermMeta, TermsReader};
use crate::formats::FileKind;
use std::path::Path;

/// 段只读视图。
#[derive(Debug)]
pub struct SegmentReader {
    dir: Box<dyn Directory>,
    meta: SegmentMeta,
    fst: fst::Map<Vec<u8>>,
    terms: TermsReader,
    docs_slice: FileSlice,
    pos_slice: Option<FileSlice>,
    pay_slice: Option<FileSlice>,
    stored: Option<parking_lot::Mutex<StoredFieldsReader>>,
    /// norms 整列缓存（按 field id 下标；open 时读入，1B/doc——查询期评分
    /// 直接下标访问，不再逐 doc read_at；M10d）。
    norm_cache: Vec<Option<Vec<u8>>>,
    /// fastfield 数值列（按 field id 下标；D6，M5a）。
    fastfields: Vec<Option<crate::formats::fastfield::FastFieldReader>>,
    /// column_existence 位图（按 field id 下标；显式设置数值的 docs，M5b）。
    existence: Vec<Option<DocsMask>>,
    /// per-doc tick 列（u64 LE × doc_count；M3 删除语义依赖）。
    ticks: Option<FileSlice>,
    mask: Option<DocsMask>,
}

impl SegmentReader {
    /// 打开段（meta 可由 index 层传入或从 `{seg}.meta.json` 读取）。
    ///
    /// `verify` = true 时对文件做 crc32c 校验。
    pub fn open(dir: &dyn Directory, meta: SegmentMeta, verify: bool) -> Result<Self> {
        let dir = dir.clone_box();
        let seg = &meta.name;
        let trm_slice = dir.open_read(Path::new(&format!("{seg}.trm")))?;
        let terms = TermsReader::open(&trm_slice, verify)?;
        let fst_slice = dir.open_read(Path::new(&format!("{seg}.fst")))?;
        let (fs_body, fe_body) =
            crate::formats::validate_file(&fst_slice, FileKind::FstIndex, verify)?;
        let mut fst_body = vec![0u8; (fe_body - fs_body) as usize];
        fst_slice.read_at(fs_body, &mut fst_body)?;
        let fst = fst::Map::new(fst_body)
            .map_err(|e| ScrutariError::CorruptedMsg(format!("fst load: {e}")))?;
        let docs_full = dir.open_read(Path::new(&format!("{seg}.doc")))?;
        let (ds, de) = crate::formats::validate_file(&docs_full, FileKind::Docs, verify)?;
        let docs_slice = docs_full.slice(ds, de)?;
        let any_pos = meta.fields.iter().any(|f| f.pos);
        let any_off = meta.fields.iter().any(|f| f.offsets);
        let pos_slice = if any_pos {
            let full = dir.open_read(Path::new(&format!("{seg}.pos")))?;
            let (s, e) = crate::formats::validate_file(&full, FileKind::Positions, verify)?;
            Some(full.slice(s, e)?)
        } else {
            None
        };
        let pay_slice = if any_off {
            let full = dir.open_read(Path::new(&format!("{seg}.pay")))?;
            let (s, e) = crate::formats::validate_file(&full, FileKind::Pay, verify)?;
            Some(full.slice(s, e)?)
        } else {
            None
        };
        let sf_name = format!("{seg}.sf");
        let stored = if meta.files.contains(&sf_name) {
            let slice = dir.open_read(Path::new(&sf_name))?;
            Some(parking_lot::Mutex::new(StoredFieldsReader::open(
                &slice, verify,
            )?))
        } else {
            None
        };
        let mut norm_cache = Vec::with_capacity(meta.fields.len());
        for f in &meta.fields {
            let path = format!("{seg}.n{}", f.id);
            norm_cache.push(if meta.files.contains(&path) {
                let full = dir.open_read(Path::new(&path))?;
                let (s, e) = crate::formats::validate_file(&full, FileKind::Norms, verify)?;
                let slice = full.slice(s, e)?;
                // M10d：整列读入（1B/doc，≤ doc_count 字节），评分路径
                // 直接下标访问（此前每 doc 一次 read_at，perf 实证评分链热点）
                let mut cache = vec![0u8; (e - s) as usize];
                if !cache.is_empty() {
                    slice.read_at(0, &mut cache)?;
                }
                Some(cache)
            } else {
                None
            });
        }
        let mut fastfields = Vec::with_capacity(meta.fields.len());
        for f in &meta.fields {
            let path = format!("{seg}.ff{}", f.id);
            fastfields.push(if meta.files.contains(&path) {
                let full = dir.open_read(Path::new(&path))?;
                Some(crate::formats::fastfield::FastFieldReader::open(
                    full, verify,
                )?)
            } else {
                None
            });
        }
        let mut existence = Vec::with_capacity(meta.fields.len());
        for f in &meta.fields {
            let path = format!("{seg}.ex{}", f.id);
            existence.push(if meta.files.contains(&path) {
                let full = dir.open_read(Path::new(&path))?;
                let (s, e) = crate::formats::validate_file(&full, FileKind::Existence, verify)?;
                let mut buf = vec![0u8; (e - s) as usize];
                if !buf.is_empty() {
                    full.read_at(s, &mut buf)?;
                    Some(mask_deserialize(full.path(), &buf)?)
                } else {
                    Some(DocsMask::new())
                }
            } else {
                None
            });
        }
        let ticks_path = format!("{seg}.ticks");
        let ticks = if meta.files.contains(&ticks_path) {
            let full = dir.open_read(Path::new(&ticks_path))?;
            let (s, e) = crate::formats::validate_file(&full, FileKind::Ticks, verify)?;
            Some(full.slice(s, e)?)
        } else {
            None
        };
        let mask_path = format!("{seg}.mask.v{}", meta.version);
        let mask = if meta.files.contains(&mask_path) {
            let slice = dir.open_read(Path::new(&mask_path))?;
            let mut buf = vec![0u8; slice.len() as usize];
            if !buf.is_empty() {
                slice.read_at(0, &mut buf)?;
                Some(mask_deserialize(slice.path(), &buf)?)
            } else {
                None
            }
        } else {
            None
        };
        Ok(SegmentReader {
            dir,
            meta,
            fst,
            terms,
            docs_slice,
            pos_slice,
            pay_slice,
            stored,
            norm_cache,
            fastfields,
            existence,
            ticks,
            mask,
        })
    }

    /// 段元数据。
    pub fn meta(&self) -> &SegmentMeta {
        &self.meta
    }

    /// 文档数（含已删除）。
    pub fn doc_count(&self) -> u32 {
        self.meta.doc_count
    }

    /// 存活文档数。
    pub fn live_doc_count(&self) -> u32 {
        self.meta.live_doc_count
    }

    /// docs_mask（无删除时为 None）。
    pub fn docs_mask(&self) -> Option<&DocsMask> {
        self.mask.as_ref()
    }

    /// 按名称取字段元信息。
    pub fn field_by_name(&self, name: &str) -> Option<&crate::formats::meta::FieldMeta> {
        self.meta.field_by_name(name)
    }

    /// 按名称取字段 id。
    pub fn field_id(&self, name: &str) -> Option<u32> {
        self.meta.field_by_name(name).map(|f| f.id)
    }

    fn fst_key(field_id: u32, term: &[u8]) -> Vec<u8> {
        let mut key = Vec::with_capacity(4 + term.len());
        key.extend_from_slice(&field_id.to_be_bytes());
        key.extend_from_slice(term);
        key
    }

    /// 精确查找 term。
    pub fn term_info(&self, field_id: u32, term: &[u8]) -> Result<Option<TermMeta>> {
        let key = Self::fst_key(field_id, term);
        let Some(block_idx) = self.fst.get(&key) else {
            return Ok(None);
        };
        let (_, entries) = self.terms.block(block_idx as usize)?;
        Ok(entries.into_iter().find(|e| e.term == term).map(|e| e.meta))
    }

    /// seek 到首个 ≥ target 的 term。
    pub fn term_seek_ge(&self, field_id: u32, target: &[u8]) -> Result<Option<TermEntry>> {
        use fst::Streamer;
        let key = Self::fst_key(field_id, target);
        let mut stream = self.fst.range().ge(key).into_stream();
        let Some((k, block_idx)) = stream.next() else {
            return Ok(None);
        };
        // 该 key 的 field 前缀必须匹配（已越过本字段 → 无结果）
        if k.len() < 4 || u32::from_be_bytes([k[0], k[1], k[2], k[3]]) != field_id {
            return Ok(None);
        }
        let term = k[4..].to_vec();
        let (_, entries) = self.terms.block(block_idx as usize)?;
        Ok(entries.into_iter().find(|e| e.term == term))
    }

    /// 收集字段中所有匹配自动机的 term（M4b 多词查询：prefix/wildcard/fuzzy/range）。
    pub fn terms_matching<A: fst::Automaton>(
        &self,
        field_id: u32,
        aut: &A,
    ) -> Result<Vec<TermEntry>> {
        use fst::{IntoStreamer, Streamer};
        let prefix = field_id.to_be_bytes().to_vec();
        // 实现：range ge(field 前缀) + 逐 term 自动机走查
        //（M4c 优化：fst search 与前缀自动机并交，直接跳过不匹配子树）
        let mut out = Vec::new();
        let mut stream = self.fst.range().ge(prefix.clone()).into_stream();
        while let Some((key, block_idx)) = stream.next() {
            if !key.starts_with(&prefix) {
                break;
            }
            let term = &key[prefix.len()..];
            let mut st = aut.start();
            let mut ok = true;
            for &b in term {
                st = aut.accept(&st, b);
                if !aut.can_match(&st) {
                    ok = false;
                    break;
                }
            }
            if ok && aut.is_match(&st) {
                let (_, entries) = self.terms.block(block_idx as usize)?;
                if let Some(e) = entries.into_iter().find(|e| e.term == term) {
                    out.push(e);
                }
            }
        }
        Ok(out)
    }

    /// 字段全部 term 的顺序迭代器（fst range + 块扫描）。
    pub fn terms_iter(&self, field_id: u32) -> Result<TermIter<'_>> {
        let prefix = field_id.to_be_bytes().to_vec();
        let stream = FstStreamAdapter(self.fst.range().ge(prefix.clone()).into_stream());
        Ok(TermIter {
            reader: self,
            prefix,
            stream,
            pending: std::collections::VecDeque::new(),
            done: false,
        })
    }

    /// 打开某 term 的 postings 迭代器。
    pub fn postings(&self, field_id: u32, meta: &TermMeta) -> Result<PostingsIter<'_>> {
        let Some(f) = self.meta.field(field_id) else {
            return Err(ScrutariError::InvalidArgument(format!(
                "no field {field_id}"
            )));
        };
        let has_pos = f.pos;
        let has_off = f.offsets;
        if has_pos && self.pos_slice.is_none() {
            return Err(ScrutariError::corrupted_msg(
                "field has pos but no .pos file",
            ));
        }
        Ok(PostingsIter::new(
            &self.docs_slice,
            self.pos_slice.as_ref(),
            self.pay_slice.as_ref(),
            *meta,
            has_pos,
            has_off,
        ))
    }

    /// 读取 doc 的 stored 字段（块缓存内部互斥，Arc 共享安全）。
    pub fn stored(&self, doc: u32) -> Result<Option<StoredDoc>> {
        match &self.stored {
            Some(s) => s.lock().get(doc),
            None => Ok(None),
        }
    }

    /// 读取 norm（1 字节；M10d 起走整列缓存直接下标，open 时已读入）。
    pub fn norm(&self, field_id: u32, doc: u32) -> Result<Option<u8>> {
        let Some(cache) = self.norm_cache.get(field_id as usize) else {
            return Ok(None);
        };
        let Some(cache) = cache else {
            return Ok(None);
        };
        if doc as usize >= cache.len() {
            return Ok(None);
        }
        Ok(Some(cache[doc as usize]))
    }

    /// norm 列直读切片（M10d：评分上下文零开销借用；无列返回 None）。
    pub fn norm_slice(&self, field_id: u32) -> Option<&[u8]> {
        self.norm_cache
            .get(field_id as usize)
            .and_then(|c| c.as_deref())
    }

    /// 读取 doc 的写入 tick（M3 删除语义；无 ticks 列返回 None）。
    pub fn tick(&self, doc: u32) -> Result<Option<u64>> {
        let Some(slice) = &self.ticks else {
            return Ok(None);
        };
        if doc >= self.meta.doc_count {
            return Ok(None);
        }
        let mut b = [0u8; 8];
        slice.read_at(doc as u64 * 8, &mut b)?;
        Ok(Some(u64::from_le_bytes(b)))
    }

    /// fastfield 数值列（D6；无该列 → None）。
    pub fn fastfield(&self, field_id: u32) -> Option<&crate::formats::fastfield::FastFieldReader> {
        self.fastfields
            .get(field_id as usize)
            .and_then(|o| o.as_ref())
    }

    /// column_existence 位图（显式设置数值的 docs；M5b；无该列 → None）。
    pub fn field_exists_docs(&self, field_id: u32) -> Option<&DocsMask> {
        self.existence
            .get(field_id as usize)
            .and_then(|o| o.as_ref())
    }

    /// 字段统计：(docs_with_field, total_term_freq)（BM25 idf/avg_len）。
    pub fn field_stats(&self, field_id: u32) -> (u32, u64) {
        match self.meta.field(field_id) {
            Some(f) => (f.docs_with_field, f.total_term_freq),
            None => (0, 0),
        }
    }

    /// 字段是否有 positions。
    pub fn field_meta_pos(&self, field_id: u32) -> bool {
        self.meta.field(field_id).map(|f| f.pos).unwrap_or(false)
    }

    /// 字段是否有 offsets。
    pub fn field_meta_offsets(&self, field_id: u32) -> bool {
        self.meta
            .field(field_id)
            .map(|f| f.offsets)
            .unwrap_or(false)
    }

    /// postings 三流切片（查询层构造叶子迭代器用）。
    pub fn postings_slices(&self) -> (&FileSlice, Option<&FileSlice>, Option<&FileSlice>) {
        (
            &self.docs_slice,
            self.pos_slice.as_ref(),
            self.pay_slice.as_ref(),
        )
    }

    /// doc 是否被 docs_mask 遮蔽。
    pub fn is_masked(&self, doc: u32) -> bool {
        self.mask.as_ref().map(|m| m.contains(doc)).unwrap_or(false)
    }

    /// fst range builder（field 前缀起点；多词/range 查询用）。
    pub fn fst_range_ge(
        &self,
        prefix: Vec<u8>,
    ) -> fst::map::StreamBuilder<'_, fst::automaton::AlwaysMatch> {
        self.fst.range().ge(prefix)
    }

    /// 读取 term 块（多词/range 查询用）。
    pub fn terms_block(&self, block_idx: usize) -> Result<(u32, Vec<TermEntry>)> {
        self.terms.block(block_idx)
    }

    /// 底层目录（index 层做 cleaner / 迁移用）。
    pub fn directory(&self) -> &dyn Directory {
        self.dir.as_ref()
    }
}

/// 顺序扫描用的 term 块缓存（M7c）。
///
/// FST range/multi 扫描的连续 key 大概率落在同一 term 块（≤64 terms/块），
/// 缓存最近解码块可省 ~64× 块解码开销（range/prefix 热路径实测 ~5ms→~1ms
/// 量级的扫描段收益）。
#[derive(Debug, Default)]
pub struct TermsBlockCache {
    last: Option<(usize, Vec<TermEntry>)>,
}

impl TermsBlockCache {
    /// 新建空缓存。
    pub fn new() -> Self {
        Self::default()
    }

    /// 在块 `block_idx` 中查找 `term`（命中同块则免解码）。
    pub fn find(
        &mut self,
        seg: &SegmentReader,
        block_idx: usize,
        term: &[u8],
    ) -> Result<Option<TermEntry>> {
        if let Some((idx, list)) = &self.last {
            if *idx == block_idx {
                return Ok(list.iter().find(|e| e.term == term).cloned());
            }
        }
        let (_, list) = seg.terms_block(block_idx)?;
        let found = list.iter().find(|e| e.term == term).cloned();
        self.last = Some((block_idx, list));
        Ok(found)
    }
}

/// 字段 term 顺序迭代器。
pub struct TermIter<'r> {
    reader: &'r SegmentReader,
    prefix: Vec<u8>,
    stream: FstStreamAdapter<'r>,
    /// 当前块剩余 entries。
    pending: std::collections::VecDeque<TermEntry>,
    done: bool,
}

impl std::fmt::Debug for TermIter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TermIter")
            .field("pending", &self.pending.len())
            .field("done", &self.done)
            .finish()
    }
}

impl TermIter<'_> {
    /// 下一个 term。
    pub fn next_entry(&mut self) -> Result<Option<TermEntry>> {
        loop {
            if let Some(e) = self.pending.pop_front() {
                return Ok(Some(e));
            }
            if self.done {
                return Ok(None);
            }
            let Some((key, block_idx)) = self.stream.next() else {
                self.done = true;
                return Ok(None);
            };
            if !key.starts_with(&self.prefix) {
                self.done = true;
                return Ok(None);
            }
            // 只保留与当前 fst key 匹配的 entry（同块其他 key 由后续 stream 项各自触发）
            let term = key[self.prefix.len()..].to_vec();
            let (_, entries) = self.reader.terms.block(block_idx as usize)?;
            if let Some(e) = entries.into_iter().find(|e| e.term == term) {
                self.pending.push_back(e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::standard::{StandardOptions, StandardStream};
    use crate::analysis::{Token, TokenStream};
    use crate::directory::MemoryDirectory;
    use crate::index::segment_writer::SegmentWriter;
    use crate::index::FieldFeatures;

    fn tokens_of(text: &[u8]) -> Vec<Token> {
        let mut s = StandardStream::new(StandardOptions::default());
        assert!(s.reset(text));
        std::iter::from_fn(|| s.next().cloned()).collect()
    }

    fn build_reader(dir: &MemoryDirectory) -> SegmentReader {
        let mut w = SegmentWriter::new("s1");
        let f = w.field_or_register("body", FieldFeatures::text()).unwrap();
        for (i, text) in [
            b"red fox".as_slice(),
            b"blue fox jumps".as_slice(),
            b"red car",
        ]
        .iter()
        .enumerate()
        {
            w.start_doc();
            w.add_tokens(f, &tokens_of(text));
            w.set_norm(f, 100 + i as u8 * 10).unwrap();
            w.add_stored(f as u16, text);
            w.end_doc();
        }
        let meta = w.finish(dir).unwrap();
        SegmentReader::open(dir, meta, true).unwrap()
    }

    #[test]
    fn test_term_lookup_and_postings() {
        let dir = MemoryDirectory::new();
        let r = build_reader(&dir);
        assert_eq!(r.doc_count(), 3);
        let fid = r.field_id("body").unwrap();

        // term "fox": doc0、doc1
        let tm = r.term_info(fid, b"fox").unwrap().expect("fox exists");
        assert_eq!(tm.docs_count, 2);
        assert_eq!(tm.freq_sum, 2);
        let mut it = r.postings(fid, &tm).unwrap();
        let (d0, f0) = it.advance().unwrap();
        assert_eq!((d0, f0), (0, 1));
        let (d1, f1) = it.advance().unwrap();
        assert_eq!((d1, f1), (1, 1));
        assert!(it.advance().is_none());

        // term "jumps": 仅 doc1
        let tm = r.term_info(fid, b"jumps").unwrap().unwrap();
        let mut it = r.postings(fid, &tm).unwrap();
        assert_eq!(it.advance().unwrap(), (1, 1));
        assert!(it.advance().is_none());

        // 不存在 term
        assert!(r.term_info(fid, b"zebra").unwrap().is_none());
    }

    #[test]
    fn test_positions_and_offsets_absent() {
        // FieldFeatures::text 无 offsets → offsets() 返回 None；pos 可用
        let dir = MemoryDirectory::new();
        let r = build_reader(&dir);
        let fid = r.field_id("body").unwrap();
        let tm = r.term_info(fid, b"blue").unwrap().unwrap();
        let mut it = r.postings(fid, &tm).unwrap();
        it.advance().unwrap();
        let pos = it.positions().unwrap();
        assert_eq!(pos, &[0]);
        assert!(it.offsets().is_none());
    }

    #[test]
    fn test_term_seek_ge_and_iter() {
        let dir = MemoryDirectory::new();
        let r = build_reader(&dir);
        let fid = r.field_id("body").unwrap();
        // terms: blue, car, fox, jumps, red
        let e = r.term_seek_ge(fid, b"ca").unwrap().unwrap();
        assert_eq!(e.term, b"car");
        let e = r.term_seek_ge(fid, b"fox").unwrap().unwrap();
        assert_eq!(e.term, b"fox");
        assert!(r.term_seek_ge(fid, b"zebra").unwrap().is_none());

        let mut it = r.terms_iter(fid).unwrap();
        let mut terms = Vec::new();
        while let Some(e) = it.next_entry().unwrap() {
            terms.push(e.term);
        }
        assert_eq!(
            terms,
            vec![
                b"blue".to_vec(),
                b"car".to_vec(),
                b"fox".to_vec(),
                b"jumps".to_vec(),
                b"red".to_vec()
            ]
        );
    }

    #[test]
    fn test_stored_and_norms() {
        let dir = MemoryDirectory::new();
        let r = build_reader(&dir);
        let fid = r.field_id("body").unwrap();
        let sd = r.stored(1).unwrap().unwrap();
        assert_eq!(sd.get(fid as u16).unwrap(), b"blue fox jumps");
        assert_eq!(r.norm(fid, 0).unwrap(), Some(100));
        assert_eq!(r.norm(fid, 2).unwrap(), Some(120));
        assert!(r.norm(fid, 3).unwrap().is_none());
    }
}
