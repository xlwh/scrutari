//! 打分器：BM25 / TFIDF（对齐 iresearch 公式形态；norm 字节 = 量化 doc 长度）。

use crate::index::segment_reader::SegmentReader;

/// BM25 默认 k1。
pub const BM25_K1: f32 = 1.2;
/// BM25 默认 b。
pub const BM25_B: f32 = 0.75;

/// 打分器类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScorerKind {
    /// BM25（默认）。
    #[default]
    Bm25,
    /// TFIDF：`sqrt(freq) * idf`。
    TfIdf,
    /// 不打分（filter 语义，score = 0）。
    None,
}

/// 单 term 在某段上的打分上下文（预计算 idf 与 avg_len）。
#[derive(Debug, Clone, Copy)]
pub struct TermScorer {
    kind: ScorerKind,
    idf: f32,
    /// avg_len = total_term_freq / docs_with_field（norm 语义：norm 字节 = 量化长度）。
    avg_len_inv: f32,
    boost: f32,
}

impl TermScorer {
    /// 构建 term 打分器（BM25 idf：`ln(1 + (N - n + 0.5) / (n + 0.5))`，Lucene/iresearch 同形）。
    pub fn new(
        reader: &SegmentReader,
        field_id: u32,
        docs_with_term: u32,
        kind: ScorerKind,
        boost: f32,
    ) -> Self {
        let (docs_with_field, total_term_freq) = reader.field_stats(field_id);
        let n = docs_with_term as f32;
        let nf = docs_with_field.max(1) as f32;
        let idf = (1.0 + (nf - n + 0.5) / (n + 0.5)).ln();
        let avg = if docs_with_field > 0 {
            total_term_freq as f32 / docs_with_field as f32
        } else {
            1.0
        };
        TermScorer {
            kind,
            idf,
            avg_len_inv: 1.0 / avg.max(1.0),
            boost,
        }
    }

    /// doc 长度（norm 字节 = 量化长度；0 → 1）。
    fn doc_len(&self, reader: &SegmentReader, field_id: u32, doc: u32) -> f32 {
        match reader.norm(field_id, doc) {
            Ok(Some(v)) if v > 0 => v as f32,
            _ => 1.0,
        }
    }

    /// WAND 上界：`idf * (k1 + 1) * boost`（分母恒 ≥ tf → 比值 < k1+1，安全上界）。
    pub fn upper_bound(&self) -> f32 {
        self.idf * (BM25_K1 + 1.0) * self.boost
    }

    /// 计算当前 doc 分数。
    pub fn score(&self, reader: &SegmentReader, field_id: u32, freq: u32, doc: u32) -> f32 {
        let tf = freq as f32;
        match self.kind {
            ScorerKind::None => 0.0,
            ScorerKind::Bm25 => {
                let len = self.doc_len(reader, field_id, doc);
                let norm_term = 1.0 - BM25_B + BM25_B * len * self.avg_len_inv;
                self.boost * self.idf * (tf * (BM25_K1 + 1.0)) / (tf + BM25_K1 * norm_term)
            }
            ScorerKind::TfIdf => {
                let len = self.doc_len(reader, field_id, doc);
                self.boost * tf.sqrt() * self.idf / len.max(1.0).sqrt()
            }
        }
    }
}

/// 无统计的常数打分（all/boost 语义）。
#[derive(Debug, Clone, Copy)]
pub struct ConstantScorer {
    pub value: f32,
}

impl ConstantScorer {
    /// 构造。
    pub fn new(value: f32) -> Self {
        ConstantScorer { value }
    }

    /// 常数值。
    pub fn score(&self) -> f32 {
        self.value
    }
}

/// M10d：去虚化 term 评分上下文（替代 `Box<dyn Fn(u32, DocId) -> f32>` 闭包
/// ——每 doc 每 term 的虚调用 + reader 传参是 or4/and/prefix 查询的剩余
/// 热点；norm 整列缓存直读消除 per-doc Result/Option 链）。
///
/// 公式与 [`TermScorer::score`] 逐位一致（WAND 一致性 golden 保护）。
pub struct TermScorerCtx<'a> {
    kind: ScorerKind,
    idf: f32,
    avg_len_inv: f32,
    boost: f32,
    /// norm 列直读（None = 无 norms → len=1，与 TermScorer::doc_len 一致）。
    norms: Option<&'a [u8]>,
}

impl<'a> TermScorerCtx<'a> {
    /// 构建（预计算 idf / avg_len_inv；norm 列借段缓存）。
    pub fn new(
        seg: &'a SegmentReader,
        field_id: u32,
        docs_with_term: u32,
        kind: ScorerKind,
        boost: f32,
    ) -> Self {
        let (docs_with_field, total_term_freq) = seg.field_stats(field_id);
        let n = docs_with_term as f32;
        let nf = docs_with_field.max(1) as f32;
        let idf = (1.0 + (nf - n + 0.5) / (n + 0.5)).ln();
        let avg = if docs_with_field > 0 {
            total_term_freq as f32 / docs_with_field as f32
        } else {
            1.0
        };
        TermScorerCtx {
            kind,
            idf,
            avg_len_inv: 1.0 / avg.max(1.0),
            boost,
            norms: seg.norm_slice(field_id),
        }
    }

    /// doc 长度（norm 字节 = 量化长度；0/越界 → 1，与 TermScorer 一致）。
    #[inline]
    fn doc_len(&self, doc: u32) -> f32 {
        match self.norms.and_then(|n| n.get(doc as usize).copied()) {
            Some(v) if v > 0 => v as f32,
            _ => 1.0,
        }
    }

    /// 计算当前 doc 分数（与 TermScorer::score 公式逐位一致）。
    #[inline]
    pub fn score(&self, freq: u32, doc: u32) -> f32 {
        let tf = freq as f32;
        match self.kind {
            ScorerKind::None => 0.0,
            ScorerKind::Bm25 => {
                let len = self.doc_len(doc);
                let norm_term = 1.0 - BM25_B + BM25_B * len * self.avg_len_inv;
                self.boost * self.idf * (tf * (BM25_K1 + 1.0)) / (tf + BM25_K1 * norm_term)
            }
            ScorerKind::TfIdf => {
                let len = self.doc_len(doc);
                self.boost * tf.sqrt() * self.idf / len.max(1.0).sqrt()
            }
        }
    }

    /// WAND 上界：`idf * (k1 + 1) * boost`（与 TermScorer::upper_bound 一致）。
    pub fn upper_bound(&self) -> f32 {
        self.idf * (BM25_K1 + 1.0) * self.boost
    }

    /// P9 block-max：单块分数上界 `boost·idf·core(max_freq, min_len)`（与
    /// [`block_ub_of`](Self::block_ub_of) 逐位一致；并集 block-max WAND 热路径
    /// 直接调用，免闭包间接跳转）。
    #[inline]
    pub fn block_ub(&self, max_freq: u32, min_len: u32) -> f32 {
        let f = max_freq as f32;
        let len = (min_len as f32).max(1.0);
        match self.kind {
            ScorerKind::None => 0.0,
            ScorerKind::Bm25 => {
                let nt = 1.0 - BM25_B + BM25_B * len * self.avg_len_inv;
                self.boost * self.idf * (f * (BM25_K1 + 1.0)) / (f + BM25_K1 * nt)
            }
            ScorerKind::TfIdf => self.boost * self.idf * f.sqrt() / len.max(1.0).sqrt(),
        }
    }

    /// M10 block-max：块分数上界闭包 `ub(max_freq, min_len)`——
    /// `boost·idf·core(f, len)`（core 对 f 单调增、对 len 单调减 →
    /// 块内任何 doc 分数 ≤ ub，严格）。供 skip 块剪枝（postings 层经
    /// 闭包注入，无层间依赖）。
    pub fn block_ub_of(&self) -> impl Fn(u32, u32) -> f32 + '_ {
        let kind = self.kind;
        let boost = self.boost;
        let idf = self.idf;
        let avg_len_inv = self.avg_len_inv;
        move |max_freq: u32, min_len: u32| {
            let f = max_freq as f32;
            let len = (min_len as f32).max(1.0);
            match kind {
                ScorerKind::None => 0.0,
                ScorerKind::Bm25 => {
                    let nt = 1.0 - BM25_B + BM25_B * len * avg_len_inv;
                    boost * idf * (f * (BM25_K1 + 1.0)) / (f + BM25_K1 * nt)
                }
                ScorerKind::TfIdf => boost * idf * f.sqrt() / len.max(1.0).sqrt(),
            }
        }
    }
}
