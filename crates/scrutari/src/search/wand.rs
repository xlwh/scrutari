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
///
/// P4 原型：`slots` 持有迭代器本体，`order` 仅保存按下标排序（u32），
/// 避免每轮按 doc 排序搬运大的 `(TermLeaf, f32)`（原实现 sort+memmove 占 ~54%）。
fn wand_segment<'a>(
    seg: &'a SegmentReader,
    field_id: u32,
    terms: &[WandTerm],
    k: usize,
) -> Result<Vec<(f32, u32)>> {
    /// 有序槽位（12 字节热数据）：pivot 扫描/候选选择只触碰本数组；
    /// TermLeaf 本体按 idx 间接访问，只在 advance/seek/score 时触碰。
    #[derive(Clone, Copy)]
    struct Ent {
        idx: u32,
        doc: u32,
        ub: f32,
    }
    let mut slots: Vec<TermLeaf<'a>> = Vec::with_capacity(terms.len());
    let mut ents: Vec<Ent> = Vec::with_capacity(terms.len());
    for t in terms {
        let Some(meta) = seg.term_info(field_id, &t.term)? else {
            continue;
        };
        let sc = crate::search::scorer::TermScorerCtx::new(
            seg,
            field_id,
            meta.docs_count,
            crate::search::scorer::ScorerKind::Bm25,
            1.0,
        );
        let ub = sc.upper_bound();
        let mut it = TermLeaf::new(seg, field_id, meta, sc, true);
        it.advance();
        let doc = it.doc();
        if doc != u32::MAX {
            let idx = slots.len() as u32;
            slots.push(it);
            ents.push(Ent { idx, doc, ub });
        }
    }
    ents.sort_by_key(|e| e.doc);
    let mut topk = TopK::new(k);
    let mut scratch: Vec<Ent> = Vec::with_capacity(ents.len());
    loop {
        if ents.is_empty() {
            break;
        }
        let theta = topk.theta();
        let mut acc = 0.0f32;
        let mut p = None;
        for (pos, e) in ents.iter().enumerate() {
            acc += e.ub;
            if acc >= theta {
                p = Some(pos);
                break;
            }
        }
        let Some(p) = p else { break };
        let pivot_doc = ents[p].doc;
        // 有序性：ents[0].doc == pivot_doc ⇔ ents[..=p] 全部位于 pivot_doc
        if ents[0].doc == pivot_doc {
            // 位于 pivot_doc 的条目是 ents 的前缀（含 i>p 的同 doc 者）
            let mut m = 1usize;
            while m < ents.len() && ents[m].doc == pivot_doc {
                m += 1;
            }
            let mut score = 0.0f32;
            for e in &ents[..m] {
                score += slots[e.idx as usize].score();
            }
            topk.push(score, pivot_doc);
            // 推进前缀 m 个迭代器并重新插入有序 ents（复用 scratch 避免每轮分配）
            scratch.clear();
            scratch.extend(ents.drain(..m));
            while let Some(mut e) = scratch.pop() {
                let it = &mut slots[e.idx as usize];
                it.advance();
                e.doc = it.doc();
                if e.doc == u32::MAX {
                    continue;
                }
                let pos = ents.partition_point(|x| x.doc <= e.doc);
                ents.insert(pos, e);
            }
        } else {
            // curDoc < pivot 中上界最大者 seek 到 pivot
            let mut best: Option<(usize, Ent)> = None;
            for (pos, e) in ents[..=p].iter().enumerate() {
                if e.doc < pivot_doc && best.map(|(_, b)| e.ub >= b.ub).unwrap_or(true) {
                    best = Some((pos, *e));
                }
            }
            if let Some((pos, mut e)) = best {
                let it = &mut slots[e.idx as usize];
                it.seek(pivot_doc);
                e.doc = it.doc();
                ents.remove(pos);
                if e.doc != u32::MAX {
                    let new_pos = ents.partition_point(|x| x.doc <= e.doc);
                    ents.insert(new_pos, e);
                }
            } else {
                // 理论上不可达（ents[0].doc < pivot_doc 时必有候选）；保守推进首个
                let mut e = ents.remove(0);
                let it = &mut slots[e.idx as usize];
                it.advance();
                e.doc = it.doc();
                if e.doc != u32::MAX {
                    let new_pos = ents.partition_point(|x| x.doc <= e.doc);
                    ents.insert(new_pos, e);
                }
            }
        }
    }
    Ok(topk.into_vec())
}

/// P9：并集 block-max WAND（BMW 剪枝的简化安全版）。
///
/// 输入为已构造的并集叶子（同段、BM25）；返回与「全量并集 + TopK」完全一致
/// 的 per-segment TopK（(score desc, doc asc) 平局规则）。
///
/// 正确性：
/// - 每个叶子维护当前块的 `(块末 doc, 块分数上界 ub)`（ub ≥ 块内任意 doc 实际分）；
/// - 叶子按 cur doc 升序排列；设窗口 `w = min(各叶块末 doc)`。任意 `doc ≤ w`
///   命中某叶 `i`（`cur_i ≤ doc`）时必落在该叶当前块内（`cur_i ≥ 块首` 且
///   `doc ≤ w ≤ blk_last_i`），故该叶贡献 ≤ `ub_i`；
/// - pivot（前缀 Σub 首次 ≥ θ）之前的所有 doc 贡献 ≤ Σ前缀 ub < θ，可跳过；
///   若所有 `cur ≤ w` 的叶子前缀和都 < θ，则整个 `≤ w` 区间不可达，整体 seek 到 w+1；
/// - emit 时若命中叶子的 Σub ≤ θ 则实际分 ≤ θ，跳过打分/入堆（剩余 doc 更大，
///   平局亦不能入堆）。
pub(crate) fn union_wand_topk<'a>(leaves: Vec<TermLeaf<'a>>, k: usize) -> Vec<(f32, u32)> {
    #[derive(Clone, Copy)]
    struct Ent {
        idx: u32,
        doc: u32,
        ub: f32,
        blk_last: u32,
    }
    let mut slots: Vec<TermLeaf<'a>> = Vec::with_capacity(leaves.len());
    let mut ents: Vec<Ent> = Vec::with_capacity(leaves.len());
    for mut leaf in leaves {
        if leaf.advance().is_none() {
            continue;
        }
        let (blk_last, ub) = leaf.block_bounds();
        let idx = slots.len() as u32;
        ents.push(Ent {
            idx,
            doc: leaf.doc(),
            ub,
            blk_last,
        });
        slots.push(leaf);
    }
    ents.sort_by_key(|e| e.doc);
    let mut topk = TopK::new(k);
    let mut scratch: Vec<Ent> = Vec::with_capacity(ents.len());
    while !ents.is_empty() {
        let theta = topk.theta();
        // 窗口：各叶当前块末 doc 的最小值
        let mut w = u32::MAX;
        for e in &ents {
            if e.blk_last < w {
                w = e.blk_last;
            }
        }
        // pivot：按 cur doc 升序累加块上界，首个 ≥ θ 的位置（仅统计 cur ≤ w）
        let mut acc = 0.0f32;
        let mut p = None;
        for (i, e) in ents.iter().enumerate() {
            if e.doc > w {
                break;
            }
            acc += e.ub;
            if acc >= theta {
                p = Some(i);
                break;
            }
        }
        let Some(p) = p else {
            // cur ≤ w 的前缀和 < θ：区间 [min_cur, w] 无 doc 可达 θ
            if w == u32::MAX {
                break; // 全部叶子为单块且全局上界和 < θ：剩余不可达
            }
            let target = w + 1;
            let cut = ents.partition_point(|e| e.doc <= w);
            scratch.clear();
            scratch.extend(ents.drain(..cut));
            while let Some(mut e) = scratch.pop() {
                let leaf = &mut slots[e.idx as usize];
                if leaf.seek(target).is_some() {
                    let (blk_last, ub) = leaf.block_bounds();
                    e.doc = leaf.doc();
                    e.blk_last = blk_last;
                    e.ub = ub;
                    let pos = ents.partition_point(|x| x.doc <= e.doc);
                    ents.insert(pos, e);
                }
            }
            continue;
        };
        let pivot_doc = ents[p].doc;
        if ents[0].doc == pivot_doc {
            // 所有位于 pivot_doc 的叶子构成前缀 ents[..m]
            let mut m = 1usize;
            while m < ents.len() && ents[m].doc == pivot_doc {
                m += 1;
            }
            let mut ub_sum = 0.0f32;
            for e in &ents[..m] {
                ub_sum += e.ub;
            }
            if ub_sum > theta || theta <= 0.0 {
                let mut score = 0.0f32;
                for e in &ents[..m] {
                    score += slots[e.idx as usize].score();
                }
                topk.push(score, pivot_doc);
            }
            // 推进命中叶子并重排
            scratch.clear();
            scratch.extend(ents.drain(..m));
            while let Some(mut e) = scratch.pop() {
                let leaf = &mut slots[e.idx as usize];
                if leaf.advance().is_some() {
                    let (blk_last, ub) = leaf.block_bounds();
                    e.doc = leaf.doc();
                    e.blk_last = blk_last;
                    e.ub = ub;
                    let pos = ents.partition_point(|x| x.doc <= e.doc);
                    ents.insert(pos, e);
                }
            }
        } else {
            // ents[0].doc < pivot_doc：前缀中块上界最大者 seek 到 pivot_doc
            let mut best_pos = 0usize;
            let mut best_ub = f32::NEG_INFINITY;
            for (i, e) in ents[..=p].iter().enumerate() {
                if e.doc < pivot_doc && e.ub > best_ub {
                    best_ub = e.ub;
                    best_pos = i;
                }
            }
            let mut e = ents.remove(best_pos);
            let leaf = &mut slots[e.idx as usize];
            if leaf.seek(pivot_doc).is_some() {
                let (blk_last, ub) = leaf.block_bounds();
                e.doc = leaf.doc();
                e.blk_last = blk_last;
                e.ub = ub;
                let pos = ents.partition_point(|x| x.doc <= e.doc);
                ents.insert(pos, e);
            }
        }
    }
    topk.into_vec()
}

/// P9：单叶 top-k（带 block-max 整块跳过）——单 term 查询与单叶并集共用。
///
/// 每次入堆后取 θ，交由 [`TermLeaf::prune_to_min_score`] 按跳表条目的
/// `(max_freq, min_len)` 块上界跳到下一个可能进堆的块；`Repositioned` 返回
/// 的块首命中作为 pending 继续处理（不得丢失）。
pub(crate) fn leaf_topk<'a>(
    mut leaf: TermLeaf<'a>,
    k: usize,
) -> crate::error::Result<Vec<(f32, u32)>> {
    let mut local = TopK::new(k);
    // pending：剪枝重定位后待处理的 doc（块首命中不得丢失）
    let mut pending: Option<u32> = None;
    loop {
        let doc = match pending.take() {
            Some(d) => d,
            None => match leaf.advance() {
                Some(d) => d,
                None => break,
            },
        };
        let score = leaf.score();
        local.push(score, doc);
        let theta = local.theta();
        if theta <= 0.0 {
            continue; // 堆未满
        }
        // M10 block-max：skip 条目携带 (max_freq, min_len)，块分数上界
        // ub = boost·idf·core(max_freq, min_len)——core 对 freq 单调增、
        // 对 len 单调减 → ub ≥ 块内任何 doc 实际分数。ub ≤ θ 的整块
        // 不可能进堆（score == θ 的平局 doc 因 doc 升序 tie-break——
        // 剩余 doc 恒大于已入堆 doc——同样不可能）。可证正确且无需
        // 任何 x/ceil/floor 数学逆推（原 M7c min_freq_for_theta 弃用）。
        match leaf.prune_to_min_score(theta)? {
            crate::formats::postings::SkipPrune::Continue => {}
            crate::formats::postings::SkipPrune::Repositioned(d, _) => pending = Some(d),
            crate::formats::postings::SkipPrune::Exhausted => break, // 本段剩余全部块 ub ≤ θ
        }
    }
    Ok(local.into_vec())
}
