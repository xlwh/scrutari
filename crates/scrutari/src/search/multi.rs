//! 多词与位置查询迭代器：multi-term 并集 / range / phrase（M4b）+ ff range
//! 快路径（M7c）。

use crate::common::zv::{decode_zvfloat_be, decode_zvlong_be};
use crate::error::Result;
use crate::formats::fastfield::{FFType, FastFieldReader, FF_BLOCK};
use crate::formats::terms::TermMeta;
use crate::index::segment_reader::SegmentReader;
use crate::search::iterator::{DocId, DocIterator, EmptyIterator, TermLeaf, TermUnion};
use crate::search::scorer::{ScorerKind, BM25_B, BM25_K1};

/// P3 原型：u64 键的轻量 hasher（替代 SipHash，perf 中 hash 占 ~11%）。
#[derive(Default, Clone, Copy)]
struct U64Build;

#[derive(Default)]
struct U64Hash(u64);

impl std::hash::Hasher for U64Hash {
    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }
    fn write(&mut self, bytes: &[u8]) {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        self.0 = h;
    }
    fn finish(&self) -> u64 {
        let x = self.0 ^ (self.0 >> 32);
        x.wrapping_mul(0x9E37_79B9_7F4A_7C15)
    }
}

impl std::hash::BuildHasher for U64Build {
    type Hasher = U64Hash;
    fn build_hasher(&self) -> U64Hash {
        U64Hash(0)
    }
}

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
    lo: Option<RangeBound>,
    hi: Option<RangeBound>,
    include_low: bool,
    include_high: bool,
    scorer_kind: ScorerKind,
    avg_len_inv: f32,
    /// P6：预计算 per-value 打分权重（Bm25: idf*(k1+1)；TfIdf: idf）——
    /// 原实现每 doc 做一次 ln() + HashMap 查 docs_count。
    /// P3 原型：快速 u64 hasher 替代 SipHash（perf：hash ~11%）。
    idf_map: std::collections::HashMap<u64, f32, U64Build>,
    /// 查不到 value 时的防御性权重（docs_count=1 的旧语义）。
    fallback_w: f32,
    /// P6：直读 norm 切片（免 seg.norm() 每 doc 开销）。
    norms: Option<&'a [u8]>,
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
                // P6：权重已预计算（含 idf/bm25 常数/boost），每 doc 只剩一次乘除
                let w = match self.idf_map.get(&raw) {
                    Some(&w) => w,
                    None => self.fallback_w,
                };
                let len = match self.norms {
                    Some(s) => match s.get(doc as usize) {
                        Some(&v) if v > 0 => v as f32,
                        _ => 1.0,
                    },
                    None => 1.0,
                };
                match self.scorer_kind {
                    ScorerKind::Bm25 => {
                        let norm_term = 1.0 - BM25_B + BM25_B * len * self.avg_len_inv;
                        w / (1.0 + BM25_K1 * norm_term)
                    }
                    _ => w / len.max(1.0).sqrt(),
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
    // P6：顺序扫描 term 块替代 FST 逐 key 流（perf：fst Stream::next 15.6% +
    // find_meta 7.2%）；块解码零 per-term 分配（visit_block + 复用缓冲）。
    let prefix = field_id.to_be_bytes();
    let low_raw: Option<&[u8]> = low;
    let high_raw: Option<&[u8]> = high;
    // FST 仅一次定位 range 起点所在 term 块
    let mut builder = seg.fst_range_ge(prefix.to_vec());
    if let Some(lb) = low {
        let mut key = prefix.to_vec();
        key.extend_from_slice(lb);
        builder = if include_low {
            builder.ge(key)
        } else {
            builder.gt(key)
        };
    }
    let start_block = {
        let mut stream = builder.into_stream();
        match stream.next() {
            Some((key, block_idx)) if key.starts_with(&prefix) => {
                let in_hi = match high_raw {
                    None => true,
                    Some(hb) => {
                        let term = &key[prefix.len()..];
                        if include_high {
                            term <= hb
                        } else {
                            term < hb
                        }
                    }
                };
                if in_hi {
                    Some(block_idx as usize)
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    let (docs_with_field, total_term_freq) = seg.field_stats(field_id);
    let avg = if docs_with_field > 0 {
        total_term_freq as f32 / docs_with_field as f32
    } else {
        1.0
    };
    // P6：预计算 per-value 打分权重（Bm25: idf*(k1+1)；TfIdf: idf）
    let nf = docs_with_field.max(1) as f32;
    let weight_for = |docs_count: u32| -> f32 {
        let n = docs_count as f32;
        let idf = (1.0 + (nf - n + 0.5) / (n + 0.5)).ln();
        match scorer_kind {
            ScorerKind::Bm25 => idf * (BM25_K1 + 1.0),
            ScorerKind::TfIdf => idf,
            ScorerKind::None => 0.0,
        }
    };
    let fallback_w = weight_for(1);
    // P6：idf_map 预估容量（整数界间距可给上界；避免多次 rehash）
    let mut cap = (ff.doc_count() as usize).min(1 << 17);
    match (lo, hi) {
        (Some(RangeBound::I64(l)), Some(RangeBound::I64(h))) => {
            if h >= l {
                let span = (h as i128 - l as i128 + 1).min(usize::MAX as i128) as usize;
                cap = cap.min(span);
            }
        }
        (Some(RangeBound::I64(_)), _) | (_, Some(RangeBound::I64(_))) => {
            cap = cap.min(1 << 15);
        }
        _ => cap = cap.min(4096),
    }
    let mut idf_map =
        std::collections::HashMap::<u64, f32, U64Build>::with_capacity_and_hasher(
            cap.max(8),
            U64Build,
        );
    if let Some(sb) = start_block {
        let mut data: Vec<u8> = Vec::new();
        let mut term_buf: Vec<u8> = Vec::new();
        let nb = seg.terms_num_blocks();
        let mut bidx = sb;
        while bidx < nb {
            seg.terms_read_block(bidx, &mut data)?;
            if data.len() < 8
                || u32::from_le_bytes([data[0], data[1], data[2], data[3]]) != field_id
            {
                break; // 块按 field 分组连续 → 离开本字段即止
            }
            let mut stop = false;
            let mut fallback = false;
            crate::formats::terms::visit_block(&data, &mut term_buf, |term, meta| {
                if stop {
                    return;
                }
                if let Some(lb) = low_raw {
                    let below = if include_low { term < lb } else { term <= lb };
                    if below {
                        return;
                    }
                }
                if let Some(hb) = high_raw {
                    let above = if include_high { term > hb } else { term >= hb };
                    if above {
                        stop = true;
                        return;
                    }
                }
                if meta.freq_sum != meta.docs_count as u64 {
                    fallback = true; // freq>1 → 回退 term 路径（保打分精确）
                    stop = true;
                    return;
                }
                let raw = match ff_type {
                    FFType::I64 => match term.try_into().ok() {
                        Some(b) => crate::common::varint::zigzag_encode(decode_zvlong_be(b)),
                        None => {
                            fallback = true;
                            stop = true;
                            return;
                        }
                    },
                    FFType::F64 => match term.try_into().ok() {
                        Some(b) => decode_zvfloat_be(b).to_bits(),
                        None => {
                            fallback = true;
                            stop = true;
                            return;
                        }
                    },
                    _ => return,
                };
                idf_map.insert(raw, weight_for(meta.docs_count));
            })?;
            if fallback {
                return Ok(None);
            }
            if stop {
                break;
            }
            bidx += 1;
        }
    }
    Ok(Some(Box::new(FfRangeIterator {
        seg,
        ff,
        ff_type,
        lo,
        hi,
        include_low,
        include_high,
        scorer_kind,
        avg_len_inv: 1.0 / avg.max(1.0),
        idf_map,
        fallback_w,
        norms: seg.norm_slice(field_id),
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
///
/// P5：改为具体类型 [`TermUnion`]（去虚化叶子 + 去 Box 分配）。
pub fn multi_term_union<'a>(
    seg: &'a SegmentReader,
    entries: Vec<(Vec<u8>, TermMeta)>,
    scorer_for: impl Fn(u32, &TermMeta) -> crate::search::scorer::TermScorerCtx<'a>,
    field_id: u32,
) -> Result<Box<dyn DocIterator + Send + 'a>> {
    multi_term_union_metas(
        seg,
        entries.into_iter().map(|(_t, m)| m).collect(),
        scorer_for,
        field_id,
    )
}

/// P5：仅 meta 的并集构建（prefix/regex/wildcard/fuzzy 路径零 term 克隆分配）。
pub fn multi_term_union_metas<'a>(
    seg: &'a SegmentReader,
    metas: Vec<TermMeta>,
    scorer_for: impl Fn(u32, &TermMeta) -> crate::search::scorer::TermScorerCtx<'a>,
    field_id: u32,
) -> Result<Box<dyn DocIterator + Send + 'a>> {
    if metas.is_empty() {
        return Ok(Box::new(EmptyIterator::new()));
    }
    let mut leaves = Vec::with_capacity(metas.len());
    for meta in metas {
        let sc = scorer_for(field_id, &meta);
        leaves.push(TermLeaf::new(seg, field_id, meta, sc, true));
    }
    if leaves.len() == 1 {
        return Ok(Box::new(leaves.pop().expect("one leaf")));
    }
    Ok(Box::new(TermUnion::new(leaves)))
}

/// P5：构建具体类型 TermUnion（供 search 的并集 top-k 专用路径使用；
/// 无 Box<dyn> 包装，topk 循环可直接内联）。
pub fn build_term_union<'a>(
    seg: &'a SegmentReader,
    metas: Vec<TermMeta>,
    scorer_for: impl Fn(u32, &TermMeta) -> crate::search::scorer::TermScorerCtx<'a>,
    field_id: u32,
) -> TermUnion<'a> {
    let mut leaves = Vec::with_capacity(metas.len());
    for meta in metas {
        let sc = scorer_for(field_id, &meta);
        leaves.push(TermLeaf::new(seg, field_id, meta, sc, true));
    }
    TermUnion::new(leaves)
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
///
/// P6：followers 去虚化（`Vec<TermLeaf>`）+ leapfrog 跳跃：follower seek 落在
/// 前向 doc 时直接把 lead seek 过去（原实现逐个 lead.advance 追赶，稠密 lead
/// 下每个不匹配 lead doc 都要做一次 follower seek + 位置检查）。
///
/// P12：lead 取 docs_count 最小的词（原固定取首词；首词是高频词时 lead 文档
/// 迭代量巨大），各 follower 记录相对 lead 的词位偏移 delta，匹配判定按
/// `p + delta`（offset-aware）。
pub struct PhraseIterator<'a> {
    lead: TermLeaf<'a>,
    /// 跟随词叶子 + 相对 lead 的词位偏移（绝对词位 = lead 位置 + delta）。
    followers: Vec<(TermLeaf<'a>, i32)>,
    phrase_freq: u32,
    cur: Option<DocId>,
    /// M10d：去虚化 phrase 评分上下文（预计算，freq=phrase_freq 语义不变）。
    scorer: crate::search::scorer::TermScorerCtx<'a>,
}

impl<'a> PhraseIterator<'a> {
    /// 创建短语迭代器；`followers` = (词叶子, 词位偏移 delta) 列表。
    pub fn new(
        lead: TermLeaf<'a>,
        followers: Vec<(TermLeaf<'a>, i32)>,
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

    /// 从当前 lead 位置起寻找下一个短语命中（lead 须已定位；失败返回 None）。
    fn scan(&mut self) -> Option<(DocId, u32)> {
        loop {
            let doc = self.lead.doc();
            if doc == u32::MAX {
                return None;
            }
            // followers 先各自 seek 到 lead doc；若某个越过 doc → lead 跳跃追赶
            let mut jump: Option<DocId> = None;
            for (f, _) in self.followers.iter_mut() {
                match f.seek(doc) {
                    Some(d) if d == doc => {}
                    Some(d) => {
                        jump = Some(d);
                        break;
                    }
                    None => return None,
                }
            }
            if let Some(d) = jump {
                if self.lead.seek(d).is_none() {
                    return None;
                }
                continue;
            }
            // M10：零分配——positions() 返回已解码块内切片，直接使用。
            // P12：offset-aware 匹配（lead 位置 + delta = 该词应有的位置）。
            let matched_starts = {
                let lead_positions: &[u32] = self.lead.positions().unwrap_or(&[]);
                let mut cnt = 0u32;
                for &p in lead_positions {
                    let mut all = true;
                    for (f, delta) in self.followers.iter_mut() {
                        let want_i = p as i64 + *delta as i64;
                        if want_i < 0 {
                            all = false;
                            break;
                        }
                        let positions = f.positions().unwrap_or(&[]);
                        if !positions.contains(&(want_i as u32)) {
                            all = false;
                            break;
                        }
                    }
                    if all {
                        cnt += 1;
                    }
                }
                cnt
            };
            if matched_starts > 0 {
                return Some((doc, matched_starts));
            }
            // 未命中：lead 前进一个 doc 继续
            if self.lead.advance().is_none() {
                return None;
            }
        }
    }
}

impl<'a> DocIterator for PhraseIterator<'a> {
    fn advance(&mut self) -> Option<DocId> {
        if self.lead.advance().is_none() {
            self.cur = None;
            return None;
        }
        match self.scan() {
            Some((doc, freq)) => {
                self.phrase_freq = freq;
                self.cur = Some(doc);
                Some(doc)
            }
            None => {
                self.cur = None;
                None
            }
        }
    }

    fn seek(&mut self, target: DocId) -> Option<DocId> {
        if self.lead.seek(target).is_none() {
            self.cur = None;
            return None;
        }
        match self.scan() {
            Some((doc, freq)) => {
                self.phrase_freq = freq;
                self.cur = Some(doc);
                Some(doc)
            }
            None => {
                self.cur = None;
                None
            }
        }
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
