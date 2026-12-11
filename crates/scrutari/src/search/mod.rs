//! 查询引擎：Query DSL + per-segment 执行 + TopK 归并（M4a 核心：term/all/布尔）。

pub mod automaton;
pub mod iterator;
pub mod multi;
pub mod scorer;
pub mod wand;

use crate::analysis::TokenStream as _;
use crate::error::{Result, ScrutariError};
use crate::formats::terms::TermMeta;
use crate::index::index_reader::IndexState;
use crate::index::segment_reader::SegmentReader;
use iterator::{Conjunction, Disjunction, DocId, DocIterator, Exclusion, TermLeaf};
pub use scorer::ScorerKind;

/// 单条命中。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    /// 快照内段序号。
    pub segment: usize,
    /// 段内 doc id。
    pub doc: u32,
    /// 分数（无打分语义时为 0）。
    pub score: f32,
}

/// 查询 DSL（M4a：term/all/布尔；M4b 扩展多词/短语/范围）。
#[derive(Debug, Clone)]
pub enum Query {
    /// term 等值。
    Term {
        field: String,
        term: Vec<u8>,
        boost: f32,
    },
    /// 全量匹配。
    All,
    /// 合取。
    And(Vec<Query>),
    /// 析取。
    Or(Vec<Query>),
    /// 排除：incl − excl。
    Not { incl: Box<Query>, excl: Box<Query> },
    /// 常数提升。
    Boost { inner: Box<Query>, boost: f32 },
    /// 多 term 并集（by_terms）。
    Terms { field: String, terms: Vec<Vec<u8>> },
    /// min_match：≥ min_match 个子查询命中。
    MinMatch { subs: Vec<Query>, min_match: usize },
    /// 前缀。
    Prefix { field: String, prefix: Vec<u8> },
    /// 通配符（`*` / `?`）。
    Wildcard { field: String, pattern: Vec<u8> },
    /// 编辑距离（Levenshtein ≤ max_edits）。
    Fuzzy {
        field: String,
        term: Vec<u8>,
        max_edits: u8,
    },
    /// 正则（Rust regex 语法；**全 term 匹配**——模式须匹配整个 term，
    /// 对齐 wildcard 语义；M9）。
    Regex { field: String, pattern: Vec<u8> },
    /// term 字节序范围。
    Range {
        field: String,
        low: Option<Vec<u8>>,
        high: Option<Vec<u8>>,
        include_low: bool,
        include_high: bool,
    },
    /// 数值范围（zvfloat 顺序保持字节 → Range）。
    GranularRange {
        field: String,
        low: Option<f64>,
        high: Option<f64>,
        include_low: bool,
        include_high: bool,
    },
    /// 短语（连续位置）。
    Phrase { field: String, terms: Vec<Vec<u8>> },
    /// 字段存在（column_existence；M5b，仅数值 fastfield 字段精确支持，
    /// 非 ff 字段执行时空结果）。
    FieldExists { field: String },
    /// ngram 相似度（M5d）：查询文本 ngram 化（min..=max，UTF-8 字符粒度，
    /// 去重）→ MinMatch(terms, ceil(distinct × threshold))；文档侧由 ngram
    /// 分析器产生同参 term（对齐 iresearch by_ngram_similarity 语义）。
    NgramSimilarity {
        field: String,
        text: Vec<u8>,
        min_gram: usize,
        max_gram: usize,
        threshold: f32,
    },
    /// 嵌套过滤（M6c，对齐 iresearch by_nested_filter）：匹配 group 子查询
    /// 命中且 `key_field` 上的 join key term 与某个 nested 命中文档共享的
    /// 文档（分数 = group 分数）。
    ByNestedFilter {
        /// join key 字段（group 与 nested 文档在该字段写入同一 key term）。
        key_field: String,
        /// 父/组过滤。
        group: Box<Query>,
        /// 子/嵌套过滤。
        nested: Box<Query>,
    },
}

/// 搜索选项。
#[derive(Debug, Clone)]
pub struct SearchOptions {
    /// Top-K 大小（usize::MAX = 全量收集）。
    pub top_k: usize,
    /// 打分器。
    pub scorer: ScorerKind,
    /// Or-of-terms 查询走 WAND pivot 剪枝（结果与关闭一致，仅 BM25）。
    pub use_wand: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        SearchOptions {
            top_k: 10,
            scorer: ScorerKind::Bm25,
            use_wand: false,
        }
    }
}

/// 查询编译产物：per-segment 可执行的工厂。
///
/// 段无关的部分（Query 树）保留原样；执行时按段绑定统计与迭代器。
#[derive(Debug, Clone)]
pub struct PreparedQuery {
    query: Query,
}

/// 编译查询。
pub fn prepare(query: &Query) -> Result<PreparedQuery> {
    match query {
        Query::Term { field, term, boost } => {
            if term.is_empty() {
                return Err(ScrutariError::InvalidArgument("empty term".into()));
            }
            if field.is_empty() {
                return Err(ScrutariError::InvalidArgument("empty field".into()));
            }
            let _ = boost;
        }
        Query::And(subs) | Query::Or(subs) => {
            if subs.is_empty() {
                return Err(ScrutariError::InvalidArgument(
                    "boolean query requires subs".into(),
                ));
            }
            for s in subs {
                prepare(s)?;
            }
        }
        Query::Not { incl, excl } => {
            prepare(incl)?;
            prepare(excl)?;
        }
        Query::Boost { inner, .. } => {
            prepare(inner)?;
        }
        Query::Terms { field, terms } => {
            if field.is_empty() || terms.is_empty() {
                return Err(ScrutariError::InvalidArgument(
                    "terms query requires field/terms".into(),
                ));
            }
        }
        Query::MinMatch { subs, min_match } => {
            if *min_match == 0 {
                return Err(ScrutariError::InvalidArgument(
                    "min_match must be > 0".into(),
                ));
            }
            for s in subs {
                prepare(s)?;
            }
        }
        Query::Prefix { field, prefix } => {
            if field.is_empty() || prefix.is_empty() {
                return Err(ScrutariError::InvalidArgument(
                    "prefix requires field/prefix".into(),
                ));
            }
        }
        Query::Wildcard { field, pattern } => {
            if field.is_empty() || pattern.is_empty() {
                return Err(ScrutariError::InvalidArgument(
                    "wildcard requires field/pattern".into(),
                ));
            }
        }
        Query::Fuzzy { field, term, .. } => {
            if field.is_empty() || term.is_empty() {
                return Err(ScrutariError::InvalidArgument(
                    "fuzzy requires field/term".into(),
                ));
            }
        }
        Query::Regex { field, pattern } => {
            if field.is_empty() || pattern.is_empty() {
                return Err(ScrutariError::InvalidArgument(
                    "regex requires field/pattern".into(),
                ));
            }
            let pat = std::str::from_utf8(pattern).map_err(|_| {
                ScrutariError::InvalidArgument("regex pattern must be valid UTF-8".into())
            })?;
            // fail-fast：编译期拒绝非法/超限模式（执行期各段重复编译仅耗 CPU）
            crate::search::automaton::RegexAutomaton::new(pat)
                .map_err(ScrutariError::InvalidArgument)?;
        }
        Query::Range { field, .. } | Query::GranularRange { field, .. } => {
            if field.is_empty() {
                return Err(ScrutariError::InvalidArgument(
                    "range requires field".into(),
                ));
            }
        }
        Query::Phrase { field, terms } => {
            if field.is_empty() || terms.is_empty() {
                return Err(ScrutariError::InvalidArgument(
                    "phrase requires field/terms".into(),
                ));
            }
        }
        Query::All => {}
        Query::FieldExists { field } => {
            if field.is_empty() {
                return Err(ScrutariError::InvalidArgument("empty field".into()));
            }
        }
        Query::NgramSimilarity {
            field,
            text,
            min_gram,
            max_gram,
            threshold,
        } => {
            if field.is_empty() {
                return Err(ScrutariError::InvalidArgument("empty field".into()));
            }
            if *min_gram == 0 || *min_gram > *max_gram {
                return Err(ScrutariError::InvalidArgument(
                    "min_gram must be > 0 and <= max_gram".into(),
                ));
            }
            if !(*threshold > 0.0 && *threshold <= 1.0) {
                return Err(ScrutariError::InvalidArgument(
                    "threshold must be in (0, 1]".into(),
                ));
            }
            if text.is_empty() || std::str::from_utf8(text).is_err() {
                return Err(ScrutariError::InvalidArgument(
                    "ngram text must be non-empty valid UTF-8".into(),
                ));
            }
        }
        Query::ByNestedFilter {
            key_field,
            group,
            nested,
        } => {
            if key_field.is_empty() {
                return Err(ScrutariError::InvalidArgument("empty key_field".into()));
            }
            prepare(group)?;
            prepare(nested)?;
        }
    }
    Ok(PreparedQuery {
        query: query.clone(),
    })
}

/// 在快照上执行查询，返回 Top-K 命中（score 降序；并列按 segment/doc 升序）。
pub fn search(
    state: &IndexState,
    prepared: &PreparedQuery,
    opts: &SearchOptions,
) -> Result<Vec<Hit>> {
    if opts.use_wand {
        if let Some(terms_by_seg) = wand::wand_applicable(state, &prepared.query, opts.scorer) {
            let field = match &prepared.query {
                Query::Term { field, .. } => field.clone(),
                Query::Terms { field, .. } => field.clone(),
                Query::Or(subs) => match subs.first() {
                    Some(Query::Term { field, .. }) => field.clone(),
                    _ => unreachable!("wand_applicable 已校验"),
                },
                _ => unreachable!("wand_applicable 已校验"),
            };
            return wand::wand_search(state, terms_by_seg, &field, opts);
        }
    }
    // M7c：单 term top-k 专用路径（skip 块 max_freq θ 剪枝）；
    // top_k=MAX（全量收集）或无打分语义时走通用路径。
    if opts.top_k != usize::MAX && opts.scorer != ScorerKind::None {
        if let Query::Term { field, term, boost } = &prepared.query {
            return search_term_topk(state, field, term, *boost, opts);
        }
    }
    // M10e：有界 TopK（perf 实证 prefix 26672 Hits 全排序为该 case 第一热点；
    // 通用路径此前收集全部命中再 sort+truncate，O(N log N)）。
    // 与 M7c 单 term 路径同构：per-segment TopK（平局保留 doc 小者）+
    // 全局同规则 (score desc, seg asc, doc asc) tie-break——与全排序
    // +truncate 的结果集与顺序完全一致（total order，k×nseg 小量合并）。
    // top_k=MAX（count 全量收集）保持原路径。
    if opts.top_k == usize::MAX {
        // 全量收集（count 语义）；契约：仍按分数降序返回（M7c topk 等价
        // golden 依赖 full 参照 = score 排序序列）
        let mut hits: Vec<Hit> = Vec::new();
        for (seg_idx, seg) in state.segments().iter().enumerate() {
            let mut it = execute_segment(seg, &prepared.query, opts.scorer)?;
            while let Some(_doc) = it.advance() {
                let score = it.score();
                hits.push(Hit {
                    segment: seg_idx,
                    doc: it.doc(),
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
        return Ok(hits);
    }
    let mut merged: Vec<Hit> = Vec::new();
    for (seg_idx, seg) in state.segments().iter().enumerate() {
        let mut it = execute_segment(seg, &prepared.query, opts.scorer)?;
        let mut topk = wand::TopK::new(opts.top_k);
        while let Some(_doc) = it.advance() {
            let score = it.score();
            topk.push(score, it.doc());
        }
        for (s, d) in topk.into_vec() {
            merged.push(Hit {
                segment: seg_idx,
                doc: d,
                score: s,
            });
        }
    }
    merged.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.segment.cmp(&b.segment))
            .then(a.doc.cmp(&b.doc))
    });
    merged.truncate(opts.top_k);
    Ok(merged)
}

/// 单 term top-k 专用路径（M7c）：per-segment TopK + skip 块 max_freq θ 剪枝。
///
/// 与通用路径结果完全一致：per-segment top-k（并列保留 doc 小者，与全局
/// sort 的 (segment, doc) tie-break 一致）+ 全局同规则排序截断。
fn search_term_topk(
    state: &IndexState,
    field: &str,
    term: &[u8],
    boost: f32,
    opts: &SearchOptions,
) -> Result<Vec<Hit>> {
    let mut hits: Vec<Hit> = Vec::new();
    for (seg_idx, seg) in state.segments().iter().enumerate() {
        let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
            continue;
        };
        let Some(meta) = seg.term_info(fid, term)? else {
            continue;
        };
        let sc = crate::search::scorer::TermScorerCtx::new(
            seg,
            fid,
            meta.docs_count,
            opts.scorer,
            boost,
        );
        let mut leaf = TermLeaf::new(seg, fid, meta, sc, true);
        let mut local = wand::TopK::new(opts.top_k);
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
                crate::formats::postings::SkipPrune::Exhausted => {
                    break; // 本段剩余全部块 ub ≤ θ
                }
            }
        }
        for (s, d) in local.into_vec() {
            hits.push(Hit {
                segment: seg_idx,
                doc: d,
                score: s,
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
    hits.truncate(opts.top_k);
    Ok(hits)
}

/// 在单段上执行查询 → doc 迭代器（含打分）。
pub fn execute_segment<'a>(
    seg: &'a SegmentReader,
    query: &Query,
    scorer_kind: ScorerKind,
) -> Result<Box<dyn DocIterator + Send + 'a>> {
    match query {
        Query::Term { field, term, boost } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            let Some(meta) = seg.term_info(fid, term)? else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            let sc = crate::search::scorer::TermScorerCtx::new(
                seg,
                fid,
                meta.docs_count,
                scorer_kind,
                *boost,
            );
            let leaf = TermLeaf::new(seg, fid, meta, sc, true);
            Ok(Box::new(leaf))
        }
        Query::All => Ok(Box::new(iterator::AllIterator::new(seg, 0.0))),
        Query::FieldExists { field } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            let Some(ex) = seg.field_exists_docs(fid) else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            // 存在性列含删除 doc；查询层过滤（分数恒 0，freq 1）
            let docs: Vec<u32> = ex.iter().filter(|d| !seg.is_masked(*d)).collect();
            Ok(Box::new(iterator::DocListIterator::new(docs)))
        }
        Query::And(subs) => {
            let mut iters = Vec::with_capacity(subs.len());
            for s in subs {
                iters.push(execute_segment(seg, s, scorer_kind)?);
            }
            Ok(Box::new(Conjunction::new(iters)))
        }
        Query::Or(subs) => {
            let mut iters = Vec::with_capacity(subs.len());
            for s in subs {
                iters.push(execute_segment(seg, s, scorer_kind)?);
            }
            Ok(Box::new(Disjunction::new(iters)))
        }
        Query::Not { incl, excl } => {
            let incl_it = execute_segment(seg, incl, scorer_kind)?;
            let excl_it = execute_segment(seg, excl, scorer_kind)?;
            Ok(Box::new(Exclusion::new(incl_it, excl_it)))
        }
        Query::Boost { inner, boost } => {
            // 提升语义：分数 × boost
            let inner_it = execute_segment(seg, inner, scorer_kind)?;
            let b = *boost;
            Ok(Box::new(BoostIterator {
                inner: inner_it,
                boost: b,
            }))
        }
        Query::Terms { field, terms } => {
            if terms.is_empty() {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            }
            let or: Vec<Query> = terms
                .iter()
                .map(|t| Query::Term {
                    field: field.clone(),
                    term: t.clone(),
                    boost: 1.0,
                })
                .collect();
            execute_segment(seg, &Query::Or(or), scorer_kind)
        }
        Query::MinMatch { subs, min_match } => {
            let mut iters = Vec::with_capacity(subs.len());
            for s in subs {
                iters.push(execute_segment(seg, s, scorer_kind)?);
            }
            Ok(Box::new(iterator::MinMatch::new(iters, *min_match)))
        }
        Query::NgramSimilarity {
            field,
            text,
            min_gram,
            max_gram,
            threshold,
        } => {
            // 查询文本 ngram 化（UTF-8 字符粒度、无 marker、去重）
            let s = std::str::from_utf8(text).expect("prepare validated utf-8");
            let opts = crate::analysis::ngram::NgramOptions {
                min_gram: *min_gram,
                max_gram: *max_gram,
                preserve_original: false,
                binary: false,
                start_marker: String::new(),
                end_marker: String::new(),
            };
            let mut stream = crate::analysis::ngram::NgramStream::new(opts)
                .map_err(|e| ScrutariError::InvalidArgument(format!("ngram: {e}")))?;
            if !stream.reset(s.as_bytes()) {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            }
            let mut grams: std::collections::BTreeSet<Vec<u8>> = std::collections::BTreeSet::new();
            while let Some(tok) = stream.next() {
                grams.insert(tok.term.clone());
            }
            if grams.is_empty() {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            }
            // 阈值 → min_match（命中 ngram 数 / distinct 总数 ≥ threshold）
            let min_match = ((*threshold * grams.len() as f32).ceil() as usize).max(1);
            let subs: Vec<Query> = grams
                .into_iter()
                .map(|g| Query::Term {
                    field: field.clone(),
                    term: g,
                    boost: 1.0,
                })
                .collect();
            execute_segment(seg, &Query::MinMatch { subs, min_match }, scorer_kind)
        }
        Query::ByNestedFilter {
            key_field,
            group,
            nested,
        } => {
            let Some(kfid) = seg.meta().field_by_name(key_field).map(|f| f.id) else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            // 1. nested 命中物化（叶子迭代器均为 live-only）
            let mut nested_it = execute_segment(seg, nested, scorer_kind)?;
            let mut nested_docs = std::collections::HashSet::new();
            while let Some(d) = nested_it.advance() {
                nested_docs.insert(d);
            }
            if nested_docs.is_empty() {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            }
            // 2. key 反查：nested docs 拥有的 key term（一次 key_field term 扫描）
            let mut keys: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
            let mut titer = seg.terms_iter(kfid)?;
            while let Some(e) = titer.next_entry()? {
                let mut it = seg.postings(kfid, &e.meta)?;
                while let Some((d, _)) = it.advance() {
                    if nested_docs.contains(&d) {
                        keys.insert(e.term.clone());
                        break;
                    }
                }
            }
            if keys.is_empty() {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            }
            // 3. group docs = 拥有这些 key 的 live docs
            let mut group_ok: Vec<u32> = Vec::new();
            for term in &keys {
                if let Some(tm) = seg.term_info(kfid, term)? {
                    let mut it = seg.postings(kfid, &tm)?;
                    while let Some((d, _)) = it.advance() {
                        if !seg.is_masked(d) {
                            group_ok.push(d);
                        }
                    }
                }
            }
            group_ok.sort_unstable();
            group_ok.dedup();
            if group_ok.is_empty() {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            }
            // 4. group 子查询 + 过滤（分数 = group）
            let group_it = execute_segment(seg, group, scorer_kind)?;
            Ok(Box::new(iterator::FilteringIterator::new(
                group_it, group_ok,
            )))
        }
        Query::Prefix { field, prefix } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            let aut = automaton::prefix_automaton(prefix);
            let entries = seg.terms_matching(fid, &aut)?;
            let metas: Vec<(Vec<u8>, TermMeta)> =
                entries.into_iter().map(|e| (e.term, e.meta)).collect();
            let scorer_for = make_scorer_for(seg, fid, scorer_kind);
            multi::multi_term_union(seg, metas, scorer_for, fid)
        }
        Query::Wildcard { field, pattern } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            let Some(aut) = automaton::WildcardAutomaton::new(pattern) else {
                return Err(ScrutariError::InvalidArgument(
                    "wildcard pattern > 64 bytes".into(),
                ));
            };
            let entries = seg.terms_matching(fid, &aut)?;
            let metas: Vec<(Vec<u8>, TermMeta)> =
                entries.into_iter().map(|e| (e.term, e.meta)).collect();
            let scorer_for = make_scorer_for(seg, fid, scorer_kind);
            multi::multi_term_union(seg, metas, scorer_for, fid)
        }
        Query::Fuzzy {
            field,
            term,
            max_edits,
        } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            let term_str = String::from_utf8_lossy(term).into_owned();
            let aut = automaton::FuzzyAutomaton::new(&term_str, *max_edits);
            let entries = seg.terms_matching(fid, &aut)?;
            let metas: Vec<(Vec<u8>, TermMeta)> =
                entries.into_iter().map(|e| (e.term, e.meta)).collect();
            let scorer_for = make_scorer_for(seg, fid, scorer_kind);
            multi::multi_term_union(seg, metas, scorer_for, fid)
        }
        Query::Regex { field, pattern } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            // prepare 已校验 UTF-8 与可编译；此处再编译一次（PreparedQuery
            // 为段无关克隆，不缓存 DFA——多段场景重复编译仅耗 CPU，M9 限制）
            let pat = std::str::from_utf8(pattern).map_err(|_| {
                ScrutariError::InvalidArgument("regex pattern must be valid UTF-8".into())
            })?;
            let aut =
                automaton::RegexAutomaton::new(pat).map_err(ScrutariError::InvalidArgument)?;
            let entries = seg.terms_matching(fid, &aut)?;
            let metas: Vec<(Vec<u8>, TermMeta)> =
                entries.into_iter().map(|e| (e.term, e.meta)).collect();
            let scorer_for = make_scorer_for(seg, fid, scorer_kind);
            multi::multi_term_union(seg, metas, scorer_for, fid)
        }
        Query::Range {
            field,
            low,
            high,
            include_low,
            include_high,
        } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            // M7c：ff 快路径（字段有 I64/F64 ff 列 + freq=1 守卫），失败回退 term 路径
            if let Some(it) = multi::ff_range_fastpath(
                seg,
                fid,
                low.as_deref(),
                high.as_deref(),
                *include_low,
                *include_high,
                scorer_kind,
            )? {
                return Ok(it);
            }
            let scorer_for = make_scorer_for(seg, fid, scorer_kind);
            multi::term_range_union(
                seg,
                fid,
                low.as_deref(),
                high.as_deref(),
                *include_low,
                *include_high,
                scorer_for,
            )
        }
        Query::GranularRange {
            field,
            low,
            high,
            include_low,
            include_high,
        } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            let lo = low.map(crate::common::zv::encode_zvfloat_be);
            let hi = high.map(crate::common::zv::encode_zvfloat_be);
            if let Some(it) = multi::ff_range_fastpath(
                seg,
                fid,
                lo.as_ref().map(|b| b.as_slice()),
                hi.as_ref().map(|b| b.as_slice()),
                *include_low,
                *include_high,
                scorer_kind,
            )? {
                return Ok(it);
            }
            let scorer_for = make_scorer_for(seg, fid, scorer_kind);
            multi::term_range_union(
                seg,
                fid,
                lo.as_ref().map(|b| b.as_slice()),
                hi.as_ref().map(|b| b.as_slice()),
                *include_low,
                *include_high,
                scorer_for,
            )
        }
        Query::Phrase { field, terms } => {
            if terms.is_empty() {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            }
            if terms.len() == 1 {
                return execute_segment(
                    seg,
                    &Query::Term {
                        field: field.clone(),
                        term: terms[0].clone(),
                        boost: 1.0,
                    },
                    scorer_kind,
                );
            }
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            let mut metas = Vec::with_capacity(terms.len());
            for t in terms {
                let Some(m) = seg.term_info(fid, t)? else {
                    return Ok(Box::new(iterator::EmptyIterator::new()));
                };
                metas.push(m);
            }
            let lead = TermLeaf::new(
                seg,
                fid,
                metas[0],
                make_scorer_for(seg, fid, scorer_kind)(fid, &metas[0]),
                true,
            );
            let mut followers: Vec<Box<dyn DocIterator + Send>> =
                Vec::with_capacity(metas.len() - 1);
            for m in &metas[1..] {
                followers.push(Box::new(TermLeaf::new(
                    seg,
                    fid,
                    *m,
                    make_scorer_for(seg, fid, scorer_kind)(fid, m),
                    true,
                )));
            }
            // M10d：phrase 评分上下文预计算（此前每 doc 重建 TermScorer：
            // field_stats + ln()；语义 = docs_with_term 取 docs_with_field）
            let (docs_with_field, _) = seg.field_stats(fid);
            let phrase_sc = crate::search::scorer::TermScorerCtx::new(
                seg,
                fid,
                docs_with_field,
                scorer_kind,
                1.0,
            );
            Ok(Box::new(multi::PhraseIterator::new(
                lead, followers, phrase_sc,
            )))
        }
    }
}

/// 为段+字段构造「term meta → 去虚化评分上下文」工厂（借用 seg，生命周期
/// 随查询调用；M10d：原 Box<dyn Fn> 双层闭包工厂已去虚化）。
fn make_scorer_for<'a>(
    seg: &'a SegmentReader,
    field_id: u32,
    kind: ScorerKind,
) -> impl Fn(u32, &TermMeta) -> crate::search::scorer::TermScorerCtx<'a> + 'a {
    move |_fid: u32, meta: &TermMeta| {
        crate::search::scorer::TermScorerCtx::new(seg, field_id, meta.docs_count, kind, 1.0)
    }
}

/// boost 包装迭代器。
struct BoostIterator<'a> {
    inner: Box<dyn DocIterator + Send + 'a>,
    boost: f32,
}

impl<'a> DocIterator for BoostIterator<'a> {
    fn advance(&mut self) -> Option<DocId> {
        self.inner.advance()
    }
    fn seek(&mut self, target: DocId) -> Option<DocId> {
        self.inner.seek(target)
    }
    fn doc(&self) -> DocId {
        self.inner.doc()
    }
    fn freq(&self) -> u32 {
        self.inner.freq()
    }
    fn positions(&mut self) -> Option<&[u32]> {
        self.inner.positions()
    }
    fn offsets(&mut self) -> Option<&[(u32, u32)]> {
        self.inner.offsets()
    }
    fn score(&self) -> f32 {
        self.inner.score() * self.boost
    }
    fn size_hint(&self) -> u64 {
        self.inner.size_hint()
    }
}

/// term meta 的便捷引用（供 M4b 扩展使用）。
#[allow(dead_code)]
type _TermMetaRef = TermMeta;
