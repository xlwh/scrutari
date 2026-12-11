//! 多词与位置查询迭代器：multi-term 并集 / range / phrase（M4b）+ ff range
//! 快路径（M7c）。

use crate::common::zv::{decode_zvfloat_be, decode_zvlong_be};
use crate::error::Result;
use crate::formats::fastfield::{FFType, FastFieldReader, FF_BLOCK};
use crate::formats::terms::TermMeta;
use crate::index::segment_reader::SegmentReader;
use crate::search::iterator::{Disjunction, DocId, DocIterator, EmptyIterator, TermLeaf};
use crate::search::scorer::{ScorerKind, BM25_B, BM25_K1};

/// 数值 range 界（ff fastpath；I64 列用 zvlong 解码、F64 列用 zvfloat）。
#[derive(Debug, Clone, Copy)]
enum RangeBound {
    I64(i64),
    F64(f64),
}

/// ff-backed range 快路径迭代器（M7c 热点调优）。
///
/// 语义：doc 的 ff 值 ∈ [lo, hi]（数值比较，等价于 term 字节序比较——
/// zv 编码保序）。打分与 term 路径**精确一致**：构造器以
/// `freq_sum == docs_count` 守卫保证每个 (doc, value) 单次出现（freq=1）；
/// per-doc idf 由 FST range 扫描建立的 value→docs_count 映射给出（查不到
/// 时防御性取 1）。doc 升序发射，跳过被删 doc；耗尽契约 `doc()=u32::MAX`。
pub struct FfRangeIterator<'a> {
    seg: &'a SegmentReader,
    ff: &'a FastFieldReader,
    ff_type: FFType,
    fid: u32,
    lo: Option<RangeBound>,
    hi: Option<RangeBound>,
    include_low: bool,
    include_high: bool,
    scorer_kind: ScorerKind,
    boost: f32,
    avg_len_inv: f32,
    docs_with_field: f32,
    /// M10f：value(raw u64) → docs_count（原 Vec<u8> 键每 doc to_vec 分配 +
    /// memcmp 是 range_wide 第一热点 perf 15%+11%；ff 值本身即 u64）。
    idf_map: std::collections::HashMap<u64, u32>,
    block: usize,
    /// 下一个待加载块（advance 用；初始 0 → 块 0 先加载）。
    next_block: usize,
    in_block: usize,
    valid: usize,
    vals: Box<[u64; FF_BLOCK]>,
    cur: Option<DocId>,
    last_score: f32,
}

impl<'a> FfRangeIterator<'a> {
    fn value_of(&self, raw: u64) -> RangeBound {
        match self.ff_type {
            FFType::I64 => RangeBound::I64(crate::common::varint::zigzag_decode(raw)),
            FFType::F64 => RangeBound::F64(f64::from_bits(raw)),
            _ => RangeBound::F64(0.0), // fastpath 仅 I64/F64（构建器保证）
        }
    }

    fn in_range(&self, v: &RangeBound) -> bool {
        let ge_lo = match (self.lo, v) {
            (None, _) => true,
            (Some(RangeBound::I64(l)), RangeBound::I64(x)) => {
                if self.include_low {
                    *x >= l
                } else {
                    *x > l
                }
            }
            (Some(RangeBound::F64(l)), RangeBound::F64(x)) => {
                if self.include_low {
                    *x >= l
                } else {
                    *x > l
                }
            }
            _ => false,
        };
        if !ge_lo {
            return false;
        }
        match (self.hi, v) {
            (None, _) => true,
            (Some(RangeBound::I64(h)), RangeBound::I64(x)) => {
                if self.include_high {
                    *x <= h
                } else {
                    *x < h
                }
            }
            (Some(RangeBound::F64(h)), RangeBound::F64(x)) => {
                if self.include_high {
                    *x <= h
                } else {
                    *x < h
                }
            }
            _ => false,
        }
    }

    /// 与 scorer.rs 的 TermScorer::score（freq=1）公式精确一致。
    fn score_for(&self, doc: DocId, raw: u64) -> f32 {
        match self.scorer_kind {
            ScorerKind::None => 0.0,
            ScorerKind::Bm25 | ScorerKind::TfIdf => {
                // M10f：raw u64 直接查（原 Vec<u8> 键 → to_vec 分配 + memcmp）
                let n = self.idf_map.get(&raw).copied().unwrap_or(1) as f32;
                let nf = self.docs_with_field.max(1.0);
                let idf = (1.0 + (nf - n + 0.5) / (n + 0.5)).ln();
                let len = match self.seg.norm(self.fid, doc) {
                    Ok(Some(v)) if v > 0 => v as f32,
                    _ => 1.0,
                };
                match self.scorer_kind {
                    ScorerKind::Bm25 => {
                        let norm_term = 1.0 - BM25_B + BM25_B * len * self.avg_len_inv;
                        self.boost * idf * (1.0 * (BM25_K1 + 1.0)) / (1.0 + BM25_K1 * norm_term)
                    }
                    _ => self.boost * 1.0f32.sqrt() * idf / len.max(1.0).sqrt(),
                }
            }
        }
    }

    /// 加载 `self.next_block` 到当前块；耗尽返回 false。
    fn load_next_block(&mut self) -> bool {
        let n = self.ff.doc_count() as usize;
        if self.next_block * FF_BLOCK >= n {
            return false;
        }
        match self.ff.block_values(self.next_block, &mut self.vals) {
            Ok(v) if v > 0 => {
                self.block = self.next_block;
                self.next_block += 1;
                self.valid = v;
                self.in_block = 0;
                true
            }
            _ => false,
        }
    }
}

impl DocIterator for FfRangeIterator<'_> {
    fn advance(&mut self) -> Option<DocId> {
        loop {
            if self.in_block >= self.valid && !self.load_next_block() {
                self.cur = None;
                self.last_score = 0.0;
                return None;
            }
            let doc = (self.block * FF_BLOCK + self.in_block) as DocId;
            let raw = self.vals[self.in_block];
            self.in_block += 1;
            if self.seg.is_masked(doc) {
                continue;
            }
            let v = self.value_of(raw);
            if !self.in_range(&v) {
                continue;
            }
            self.cur = Some(doc);
            self.last_score = self.score_for(doc, raw);
            return Some(doc);
        }
    }

    fn seek(&mut self, target: DocId) -> Option<DocId> {
        if let Some(cur) = self.cur {
            if cur >= target {
                return Some(cur);
            }
        }
        // 定位 target 所在块并从块内对应位置起扫（值无序，只能按 doc 定位）
        let b = (target as usize) / FF_BLOCK;
        if b != self.block {
            self.block = b;
            self.next_block = b + 1;
            if self.block * FF_BLOCK >= self.ff.doc_count() as usize {
                self.cur = None;
                self.last_score = 0.0;
                return None;
            }
            match self.ff.block_values(self.block, &mut self.vals) {
                Ok(v) if v > 0 => {
                    self.valid = v;
                    self.in_block = (target as usize) % FF_BLOCK;
                }
                _ => {
                    self.cur = None;
                    self.last_score = 0.0;
                    return None;
                }
            }
        } else if self.in_block < (target as usize) % FF_BLOCK {
            self.in_block = (target as usize) % FF_BLOCK;
        }
        loop {
            match self.advance() {
                Some(d) if d >= target => return Some(d),
                Some(_) => continue,
                None => return None,
            }
        }
    }

    fn doc(&self) -> DocId {
        self.cur.unwrap_or(u32::MAX)
    }

    fn freq(&self) -> u32 {
        1
    }

    fn score(&self) -> f32 {
        self.last_score
    }
}

/// ff-backed range 快路径构建器：字段有 I64/F64 ff 列 + 界可解码 +
/// range 内全部 term freq_sum == docs_count（freq=1 守卫）时可用；
/// 否则返回 None（调用方回退 term 路径）。
#[allow(clippy::too_many_arguments)]
pub fn ff_range_fastpath<'a>(
    seg: &'a SegmentReader,
    field_id: u32,
    low: Option<&[u8]>,
    high: Option<&[u8]>,
    include_low: bool,
    include_high: bool,
    scorer_kind: ScorerKind,
) -> Result<Option<Box<dyn DocIterator + Send + 'a>>> {
    use fst::{IntoStreamer, Streamer};
    let Some(ff) = seg.fastfield(field_id) else {
        return Ok(None);
    };
    let ff_type = ff.ff_type();
    let decode = |b: &[u8]| -> Option<RangeBound> {
        match ff_type {
            FFType::I64 if b.len() == 8 => {
                Some(RangeBound::I64(decode_zvlong_be(b.try_into().ok()?)))
            }
            FFType::F64 if b.len() == 8 => {
                Some(RangeBound::F64(decode_zvfloat_be(b.try_into().ok()?)))
            }
            _ => None,
        }
    };
    let lo = match low {
        Some(b) => match decode(b) {
            Some(v) => Some(v),
            None => return Ok(None),
        },
        None => None,
    };
    let hi = match high {
        Some(b) => match decode(b) {
            Some(v) => Some(v),
            None => return Ok(None),
        },
        None => None,
    };
    // FST range 扫描：freq=1 守卫 + value→docs_count 映射（块缓存）
    let prefix = field_id.to_be_bytes().to_vec();
    let mut builder = seg.fst_range_ge(prefix.clone());
    if let Some(lb) = low {
        let mut key = prefix.clone();
        key.extend_from_slice(lb);
        builder = if include_low {
            builder.ge(key)
        } else {
            builder.gt(key)
        };
    }
    if let Some(hb) = high {
        let mut key = prefix.clone();
        key.extend_from_slice(hb);
        builder = if include_high {
            builder.le(key)
        } else {
            builder.lt(key)
        };
    }
    // M10f：idf_map 键 = ff raw u64（term 键字节解码回 raw；零分配查找）。
    // 语义不变式：raw = zigzag_encode(zvlong 解码) / f64 bits（与
    // term_bytes_of 逆变换一致）。
    let mut idf_map = std::collections::HashMap::new();
    let mut cache = crate::index::segment_reader::TermsBlockCache::new();
    let mut stream = builder.into_stream();
    while let Some((key, block_idx)) = stream.next() {
        if !key.starts_with(&prefix) {
            break;
        }
        if let Some(e) = cache.find(seg, block_idx as usize, &key[prefix.len()..])? {
            if e.meta.freq_sum != e.meta.docs_count as u64 {
                return Ok(None); // freq>1 → 回退 term 路径（保打分精确）
            }
            let vb = &key[prefix.len()..];
            let raw = match ff_type {
                FFType::I64 => match vb.try_into().ok() {
                    Some(b) => crate::common::varint::zigzag_encode(decode_zvlong_be(b)),
                    None => return Ok(None), // 键长异常 → 回退 term 路径
                },
                FFType::F64 => match vb.try_into().ok() {
                    Some(b) => decode_zvfloat_be(b).to_bits(),
                    None => return Ok(None), // 键长异常 → 回退 term 路径
                },
                _ => continue,
            };
            idf_map.insert(raw, e.meta.docs_count);
        }
    }
    let (docs_with_field, total_term_freq) = seg.field_stats(field_id);
    let avg = if docs_with_field > 0 {
        total_term_freq as f32 / docs_with_field as f32
    } else {
        1.0
    };
    Ok(Some(Box::new(FfRangeIterator {
        seg,
        ff,
        ff_type,
        fid: field_id,
        lo,
        hi,
        include_low,
        include_high,
        scorer_kind,
        boost: 1.0,
        avg_len_inv: 1.0 / avg.max(1.0),
        docs_with_field: docs_with_field as f32,
        idf_map,
        block: 0,
        in_block: 0,
        valid: 0,
        vals: Box::new([0u64; FF_BLOCK]),
        next_block: 0,
        cur: None,
        last_score: 0.0,
    })))
}

/// 依据 term 集合构建并集叶子（score 闭包按各 term 自身统计）。
pub fn multi_term_union<'a>(
    seg: &'a SegmentReader,
    entries: Vec<(Vec<u8>, TermMeta)>,
    scorer_for: impl Fn(u32, &TermMeta) -> crate::search::scorer::TermScorerCtx<'a>,
    field_id: u32,
) -> Result<Box<dyn DocIterator + Send + 'a>> {
    let mut subs: Vec<Box<dyn DocIterator + Send + 'a>> = Vec::with_capacity(entries.len());
    for (_term, meta) in entries {
        let sc = scorer_for(field_id, &meta);
        subs.push(Box::new(TermLeaf::new(seg, field_id, meta, sc, true)));
    }
    if subs.is_empty() {
        return Ok(Box::new(EmptyIterator::new()));
    }
    if subs.len() == 1 {
        return Ok(subs.pop().expect("one sub"));
    }
    Ok(Box::new(Disjunction::new(subs)))
}

/// range 迭代器：fst range [low, high]（字节序）+ live 过滤 + union。
pub fn term_range_union<'a>(
    seg: &'a SegmentReader,
    field_id: u32,
    low: Option<&[u8]>,
    high: Option<&[u8]>,
    include_low: bool,
    include_high: bool,
    scorer_for: impl Fn(u32, &TermMeta) -> crate::search::scorer::TermScorerCtx<'a>,
) -> Result<Box<dyn DocIterator + Send + 'a>> {
    use fst::{IntoStreamer, Streamer};
    let prefix = field_id.to_be_bytes().to_vec();
    let mut builder = seg.fst_range_ge(prefix.clone());
    if let Some(l) = low {
        let mut key = prefix.clone();
        key.extend_from_slice(l);
        builder = if include_low {
            builder.ge(key)
        } else {
            builder.gt(key)
        };
    }
    if let Some(h) = high {
        let mut key = prefix.clone();
        key.extend_from_slice(h);
        builder = if include_high {
            builder.le(key)
        } else {
            builder.lt(key)
        };
    }
    let mut entries: Vec<(Vec<u8>, TermMeta)> = Vec::new();
    let mut block_cache = crate::index::segment_reader::TermsBlockCache::new();
    let mut stream = builder.into_stream();
    while let Some((key, block_idx)) = stream.next() {
        if !key.starts_with(&prefix) {
            break;
        }
        let term = key[prefix.len()..].to_vec();
        if let Some(e) = block_cache.find(seg, block_idx as usize, &term)? {
            entries.push((term, e.meta));
        }
    }
    multi_term_union(seg, entries, scorer_for, field_id)
}

/// phrase 迭代器：lead term 位置推进 + 后续词位置对齐（连续位置匹配）。
///
/// phrase 频次 = 匹配的起始位置数（对齐 iresearch 合成 frequency 语义）。
pub struct PhraseIterator<'a> {
    lead: TermLeaf<'a>,
    followers: Vec<Box<dyn DocIterator + Send + 'a>>,
    phrase_freq: u32,
    cur: Option<DocId>,
    /// M10d：去虚化 phrase 评分上下文（预计算，freq=phrase_freq 语义不变）。
    scorer: crate::search::scorer::TermScorerCtx<'a>,
}

impl<'a> PhraseIterator<'a> {
    /// 创建短语迭代器；`followers.len()` = 词数 − 1。
    pub fn new(
        lead: TermLeaf<'a>,
        followers: Vec<Box<dyn DocIterator + Send + 'a>>,
        scorer: crate::search::scorer::TermScorerCtx<'a>,
    ) -> Self {
        PhraseIterator {
            lead,
            followers,
            phrase_freq: 0,
            cur: None,
            scorer,
        }
    }

    /// 当前 doc 的 phrase 频次。
    pub fn phrase_freq(&self) -> u32 {
        self.phrase_freq
    }

    /// 检查当前 lead doc 是否短语命中；命中返回 (doc, phrase_freq)。
    fn check_current(&mut self) -> Option<(DocId, u32)> {
        let doc = self.lead.doc();
        if doc == u32::MAX {
            return None;
        }
        // followers 先各自 seek 到 lead doc（未启动态 positions 为空）
        for f in self.followers.iter_mut() {
            if f.seek(doc) != Some(doc) {
                return None;
            }
        }
        // M10：零分配——positions() 在 seek/advance 后返回的是已解码块内
        // 切片，直接使用（此前每候选 + 每 lead 位置 × 每 follower 各做一次
        // to_vec 堆分配；perf 实证 decode_next_block 25% + 分配内联）。
        let lead_positions: &[u32] = self.lead.positions().unwrap_or(&[]);
        let mut matched_starts = 0u32;
        for &p in lead_positions {
            let mut all = true;
            for (i, f) in self.followers.iter_mut().enumerate() {
                let want = p + i as u32 + 1;
                let positions = f.positions().unwrap_or(&[]);
                if !positions.contains(&want) {
                    all = false;
                    break;
                }
            }
            if all {
                matched_starts += 1;
            }
        }
        if matched_starts == 0 {
            return None;
        }
        Some((doc, matched_starts))
    }
}

impl<'a> DocIterator for PhraseIterator<'a> {
    fn advance(&mut self) -> Option<DocId> {
        loop {
            let doc = self.lead.advance()?;
            self.cur = Some(doc);
            if let Some((doc, freq)) = self.check_current() {
                self.phrase_freq = freq;
                self.cur = Some(doc);
                return Some(doc);
            }
        }
    }

    fn seek(&mut self, target: DocId) -> Option<DocId> {
        // 先使 lead 落位，再走标准匹配循环
        if self.lead.seek(target).is_none() {
            self.cur = None;
            return None;
        }
        let doc = self.lead.doc();
        self.cur = Some(doc);
        if let Some((doc, freq)) = self.check_current() {
            self.phrase_freq = freq;
            self.cur = Some(doc);
            return Some(doc);
        }
        self.advance()
    }

    fn doc(&self) -> DocId {
        self.cur.unwrap_or(u32::MAX)
    }

    fn freq(&self) -> u32 {
        self.phrase_freq
    }

    fn positions(&mut self) -> Option<&[u32]> {
        self.lead.positions()
    }

    fn score(&self) -> f32 {
        match self.cur {
            Some(doc) => self.scorer.score(self.phrase_freq, doc),
            None => 0.0,
        }
    }

    fn size_hint(&self) -> u64 {
        self.lead.size_hint()
    }
}
