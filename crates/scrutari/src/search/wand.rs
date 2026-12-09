//! WAND（M4c）：Or-of-terms 查询的 pivot 剪枝 Top-K。
//!
//! 经典 WAND：迭代器按 curDoc 升序，从尾部累加 per-iterator 上界
//! `idf*(k1+1)*boost`（BM25 分母恒 ≥ tf → 比值 < k1+1，安全上界），
//! 找到累加 ≥ θ（= 当前第 k 名分数）的最小 pivot；pivot doc 处打分入堆
//! 并整体越过，否则把 curDoc < pivot 中上界最大者 seek 到 pivot。
//! 结果与普通 search 完全一致（一致性测试锁定；并列分数按 doc 小者保留，
//! 与全量收集后 sort+truncate 的平局规则一致）。

use crate::error::Result;
use crate::index::index_reader::IndexState;
use crate::index::segment_reader::SegmentReader;
use crate::search::iterator::{DocIterator, TermLeaf};
use crate::search::scorer::TermScorer;
use crate::search::{Hit, Query, SearchOptions};
use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// WAND 适用的 term 信息（term 字节 + 段内 docs_count）。
#[derive(Debug, Clone)]
pub struct WandTerm {
    pub term: Vec<u8>,
    pub docs_count: u32,
}

/// f32 全序包装（分数均为有限值）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct F32Ord(f32);
impl Eq for F32Ord {}
impl PartialOrd for F32Ord {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for F32Ord {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.0
            .partial_cmp(&o.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    }
}

/// Top-K 最小堆：并列分数保留 doc 小者（与 sort+truncate 平局规则一致）。
#[derive(Debug)]
pub(crate) struct TopK {
    heap: BinaryHeap<Reverse<(F32Ord, u32)>>,
    k: usize,
}

impl TopK {
    pub(crate) fn new(k: usize) -> Self {
        TopK {
            heap: BinaryHeap::with_capacity(k + 1),
            k,
        }
    }

    pub(crate) fn theta(&self) -> f32 {
        if self.heap.len() < self.k {
            0.0
        } else {
            self.heap
                .peek()
                .map(|Reverse((F32Ord(s), _))| *s)
                .unwrap_or(0.0)
        }
    }

    pub(crate) fn push(&mut self, score: f32, doc: u32) {
        if self.k == 0 {
            return;
        }
        if self.heap.len() < self.k {
            self.heap.push(Reverse((F32Ord(score), doc)));
            return;
        }
        if let Some(Reverse((F32Ord(top), top_doc))) = self.heap.peek().copied() {
            if score > top || (score == top && doc < top_doc) {
                self.heap.pop();
                self.heap.push(Reverse((F32Ord(score), doc)));
            }
        }
    }

    pub(crate) fn into_vec(mut self) -> Vec<(f32, u32)> {
        let mut out = Vec::with_capacity(self.heap.len());
        while let Some(Reverse((F32Ord(s), d))) = self.heap.pop() {
            out.push((s, d));
        }
        out
    }
}

/// 判定查询是否为 Or-of-terms（Term / Or(Term..) / Terms，同字段，BM25），
/// 返回每段适用的 term 列表（与段内词典求交）。
pub fn wand_applicable(
    state: &IndexState,
    query: &Query,
    scorer: crate::search::scorer::ScorerKind,
) -> Option<Vec<Vec<WandTerm>>> {
    if scorer != crate::search::scorer::ScorerKind::Bm25 {
        return None; // TfIdf 无安全上界（sqrt(tf) 无界），走普通路径
    }
    let terms: Vec<(String, Vec<u8>)> = match query {
        Query::Term { field, term, .. } => vec![(field.clone(), term.clone())],
        Query::Terms { field, terms } => terms.iter().map(|t| (field.clone(), t.clone())).collect(),
        Query::Or(subs) => {
            let mut out = Vec::with_capacity(subs.len());
            for s in subs {
                match s {
                    Query::Term { field, term, .. } => out.push((field.clone(), term.clone())),
                    _ => return None,
                }
            }
            out
        }
        _ => return None,
    };
    let field = terms.first()?.0.clone();
    if terms.is_empty() || terms.iter().any(|(f, _)| *f != field) {
        return None;
    }
    let mut by_seg = Vec::with_capacity(state.segments().len());
    for seg in state.segments() {
        let Some(fid) = seg.meta().field_by_name(&field).map(|f| f.id) else {
            by_seg.push(Vec::new());
            continue;
        };
        let mut list = Vec::with_capacity(terms.len());
        for (_, term) in &terms {
            if let Ok(Some(meta)) = seg.term_info(fid, term) {
                list.push(WandTerm {
                    term: term.clone(),
                    docs_count: meta.docs_count,
                });
            }
        }
        by_seg.push(list);
    }
    Some(by_seg)
}

/// WAND Top-K 搜索（语义 = 普通 Or 全量收集后的 Top-K）。
pub fn wand_search(
    state: &IndexState,
    terms_by_seg: Vec<Vec<WandTerm>>,
    field: &str,
    opts: &SearchOptions,
) -> Result<Vec<Hit>> {
    let k = opts.top_k;
    let mut hits: Vec<Hit> = Vec::new();
    for (seg_idx, terms) in terms_by_seg.into_iter().enumerate() {
        if terms.is_empty() {
            continue;
        }
        let seg = &state.segments()[seg_idx];
        let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
            continue;
        };
        for (score, doc) in wand_segment(seg, fid, &terms, k)? {
            hits.push(Hit {
                segment: seg_idx,
                doc,
                score,
            });
        }
    }
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.segment.cmp(&b.segment))
            .then(a.doc.cmp(&b.doc))
    });
    hits.truncate(k);
    Ok(hits)
}

/// 单段 WAND 主循环：返回 (score, doc) Top-K。
fn wand_segment<'a>(
    seg: &'a SegmentReader,
    field_id: u32,
    terms: &[WandTerm],
    k: usize,
) -> Result<Vec<(f32, u32)>> {
    // 构建叶子迭代器（live 过滤）+ 各自上界
    let mut es: Vec<(TermLeaf<'a>, f32)> = Vec::with_capacity(terms.len());
    for t in terms {
        let Some(meta) = seg.term_info(field_id, &t.term)? else {
            continue;
        };
        let sc = TermScorer::new(
            seg,
            field_id,
            meta.docs_count,
            crate::search::scorer::ScorerKind::Bm25,
            1.0,
        );
        let ub = sc.upper_bound();
        let mut it = TermLeaf::new(
            seg,
            field_id,
            meta,
            Box::new(move |freq, doc| sc.score(seg, field_id, freq, doc)),
            true,
        );
        it.advance();
        if it.doc() != u32::MAX {
            es.push((it, ub));
        }
    }
    let mut topk = TopK::new(k);
    loop {
        // 丢弃耗尽迭代器并按 curDoc 排序
        es.retain(|(it, _)| it.doc() != u32::MAX);
        if es.is_empty() {
            break;
        }
        es.sort_by_key(|(it, _)| it.doc());
        // 经典 WAND：从头累加 UB 找首个前缀和 ≥ θ 的 pivot。
        // 前缀最小性（Σ_{i<p} UB < θ）保证 pivot 之前的 doc 分数必 < θ，
        // 候选 seek 跳过这些 doc 是安全的（后缀累加无此保证，会丢文档）。
        let theta = topk.theta();
        let mut acc = 0.0f32;
        let mut pivot = None;
        for (i, (_, ub)) in es.iter().enumerate() {
            acc += *ub;
            if acc >= theta {
                pivot = Some(i);
                break;
            }
        }
        let Some(p) = pivot else { break };
        let pivot_doc = es[p].0.doc();
        if pivot_doc == u32::MAX {
            break;
        }
        // pivot doc 处迭代器是否齐备（[0..=p] 全部位于 pivot_doc）
        let all_at_pivot = es[..=p].iter().all(|(it, _)| it.doc() == pivot_doc);
        if all_at_pivot {
            // 打分：所有位于 pivot_doc 的迭代器（含 i>p 的同 doc 者）求和
            let score: f32 = es
                .iter()
                .filter(|(it, _)| it.doc() == pivot_doc)
                .map(|(it, _)| it.score())
                .sum();
            topk.push(score, pivot_doc);
            for (it, _) in es.iter_mut() {
                if it.doc() == pivot_doc {
                    it.advance();
                }
            }
        } else {
            // curDoc < pivot 中上界最大者 seek 到 pivot
            let cand = es[..=p]
                .iter_mut()
                .filter(|(it, _)| it.doc() < pivot_doc)
                .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
            match cand {
                Some((it, _)) => {
                    it.seek(pivot_doc);
                }
                None => {
                    es[0].0.advance();
                }
            }
        }
    }
    Ok(topk.into_vec())
}
