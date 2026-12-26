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
use iterator::{Conjunction, Disjunction, DocId, DocIterator, Exclusion, TermLeaf, TermUnion};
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
/// P9：regex 自动机（dense DFA）在 prepare 期编译一次，各段/多次搜索复用。
#[derive(Clone)]
pub struct PreparedQuery {
    query: Query,
    regex: Option<std::sync::Arc<automaton::RegexAutomaton>>,
}

impl std::fmt::Debug for PreparedQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedQuery")
            .field("query", &self.query)
            .field("regex_cached", &self.regex.is_some())
            .finish()
    }
}

/// 编译查询。
pub fn prepare(query: &Query) -> Result<PreparedQuery> {
    let mut regex = None;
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
            // fail-fast：编译期拒绝非法/超限模式；编译产物缓存供执行期复用
            let aut = crate::search::automaton::RegexAutomaton::new(pat)
                .map_err(ScrutariError::InvalidArgument)?;
            regex = Some(std::sync::Arc::new(aut));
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
        regex,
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
    // P1 原型：FieldExists 恒 0 分 → 结果 = 按 (seg, doc) 升序的前 k 个存活 doc，
    // 无需物化全量存在性列/遍历 TopK。
    if let Query::FieldExists { field } = &prepared.query {
        return search_field_exists(state, field, opts.top_k);
    }
    // P5：并集 top-k 专用路径（Or-of-terms / Terms / Prefix / Wildcard / Fuzzy /
    // Regex）：具体类型 TermUnion（去 Box<dyn> 逐子虚调用 + 紧凑小 k 线性/大 k 堆）
    // + 紧致 topk 循环；语义与通用路径逐命中一致（同 per-segment TopK + 全局
    // (score, seg, doc) tie-break）。
    if opts.top_k != usize::MAX && opts.top_k > 0 && opts.scorer != ScorerKind::None
        && union_topk_applicable(&prepared.query)
    {
        return search_union_topk(state, &prepared.query, prepared.regex.as_deref(), opts);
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
            let mut it = execute_segment_impl(
                seg,
                &prepared.query,
                opts.scorer,
                prepared.regex.as_deref(),
            )?;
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
        let mut it = execute_segment_impl(
            seg,
            &prepared.query,
            opts.scorer,
            prepared.regex.as_deref(),
        )?;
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

/// FieldExists 专用路径：分数恒 0，全局 tie-break 为 (segment, doc) 升序；
/// 有界 top-k 只需前 k 个存活 doc（top_k=MAX 时为全部按序 doc）。
fn search_field_exists(state: &IndexState, field: &str, top_k: usize) -> Result<Vec<Hit>> {
    let mut hits: Vec<Hit> = Vec::new();
    if top_k == 0 {
        return Ok(hits);
    }
    'outer: for (seg_idx, seg) in state.segments().iter().enumerate() {
        let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
            continue;
        };
        let Some(ex) = seg.field_exists_docs(fid) else {
            continue;
        };
        for d in ex.iter() {
            if seg.is_masked(d) {
                continue;
            }
            hits.push(Hit {
                segment: seg_idx,
                doc: d,
                score: 0.0,
            });
            if hits.len() >= top_k {
                break 'outer;
            }
        }
    }
    Ok(hits)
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
        let leaf = TermLeaf::new(seg, fid, meta, sc, true);
        let local = wand::leaf_topk(leaf, opts.top_k)?;
        for (s, d) in local {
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

/// P5：并集 top-k 专用路径适用性判定（仅纯并集查询；其余走通用执行器）。
fn union_topk_applicable(q: &Query) -> bool {
    match q {
        Query::Terms { terms, .. } => !terms.is_empty(),
        Query::Prefix { .. }
        | Query::Wildcard { .. }
        | Query::Fuzzy { .. }
        | Query::Regex { .. } => true,
        Query::Or(subs) => {
            !subs.is_empty()
                && subs
                    .iter()
                    .all(|s| matches!(s, Query::Term { .. }))
        }
        _ => false,
    }
}

/// P9：并集 top-k 专用路径（BM25 走 block-max WAND；其余打分器走具体类型
/// TermUnion）。
///
/// 与通用路径结果完全一致：per-segment TopK（并列保留 doc 小者）+ 全局
/// (score desc, seg asc, doc asc) 排序截断。
fn search_union_topk(
    state: &IndexState,
    query: &Query,
    regex_aut: Option<&automaton::RegexAutomaton>,
    opts: &SearchOptions,
) -> Result<Vec<Hit>> {
    let mut hits: Vec<Hit> = Vec::new();
    // BM25 才有安全的全局/块上界（TfIdf 的 sqrt(tf) 无界 → 走普通并集引擎）
    let use_bmw = opts.scorer == ScorerKind::Bm25;
    for (seg_idx, seg) in state.segments().iter().enumerate() {
        let leaves = build_union_leaves(seg, query, opts.scorer, regex_aut)?;
        if leaves.is_empty() {
            continue;
        }
        let local: Vec<(f32, u32)> = if leaves.len() == 1 {
            // 单叶并集：走单 term 的 block-max 整块跳过路径
            let leaf = leaves.into_iter().next().unwrap();
            wand::leaf_topk(leaf, opts.top_k)?
        } else if use_bmw && leaves.len() >= 5 {
            // P9：多叶（regex/prefix 等）才用 block-max WAND——小 k 同频并集
            // 剪枝收益低于每步窗口/pivot 维护开销，保留扁平 TermUnion
            wand::union_wand_topk(leaves, opts.top_k)
        } else {
            let mut union = TermUnion::new(leaves);
            let mut local = wand::TopK::new(opts.top_k);
            while let Some(doc) = union.advance() {
                let score = union.score();
                local.push(score, doc);
            }
            local.into_vec()
        };
        for (s, d) in local {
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

/// P5：按查询形状解析并集叶子（term、自动机匹配 term 集合；缺字段/缺 term 跳过）。
fn build_union_leaves<'a>(
    seg: &'a SegmentReader,
    query: &Query,
    scorer_kind: ScorerKind,
    regex_aut: Option<&automaton::RegexAutomaton>,
) -> Result<Vec<TermLeaf<'a>>> {
    let mut leaves: Vec<TermLeaf<'a>> = Vec::new();
    let push_term = |fid: u32, meta: TermMeta, boost: f32, leaves: &mut Vec<TermLeaf<'a>>| {
        let sc = crate::search::scorer::TermScorerCtx::new(
            seg,
            fid,
            meta.docs_count,
            scorer_kind,
            boost,
        );
        leaves.push(TermLeaf::new(seg, fid, meta, sc, true));
    };
    match query {
        Query::Terms { field, terms } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(leaves);
            };
            for t in terms {
                if let Some(meta) = seg.term_info(fid, t)? {
                    push_term(fid, meta, 1.0, &mut leaves);
                }
            }
        }
        Query::Or(subs) => {
            for s in subs {
                if let Query::Term { field, term, boost } = s {
                    let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                        continue;
                    };
                    if let Some(meta) = seg.term_info(fid, term)? {
                        push_term(fid, meta, *boost, &mut leaves);
                    }
                }
            }
        }
        Query::Prefix { field, prefix } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(leaves);
            };
            let aut = automaton::prefix_automaton(prefix);
            for meta in seg.terms_matching_metas(fid, &aut)? {
                push_term(fid, meta, 1.0, &mut leaves);
            }
        }
        Query::Wildcard { field, pattern } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(leaves);
            };
            let Some(aut) = automaton::WildcardAutomaton::new(pattern) else {
                return Err(ScrutariError::InvalidArgument(
                    "wildcard pattern > 64 bytes".into(),
                ));
            };
            for meta in seg.terms_matching_metas(fid, &aut)? {
                push_term(fid, meta, 1.0, &mut leaves);
            }
        }
        Query::Fuzzy {
            field,
            term,
            max_edits,
        } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(leaves);
            };
            let term_str = String::from_utf8_lossy(term).into_owned();
            let aut = automaton::FuzzyAutomaton::new(&term_str, *max_edits);
            for meta in seg.terms_matching_metas(fid, &aut)? {
                push_term(fid, meta, 1.0, &mut leaves);
            }
        }
        Query::Regex { field, pattern } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(leaves);
            };
            let compiled;
            let aut = match regex_aut {
                Some(a) => a,
                None => {
                    let pat = std::str::from_utf8(pattern).map_err(|_| {
                        ScrutariError::InvalidArgument("regex pattern must be valid UTF-8".into())
                    })?;
                    compiled = automaton::RegexAutomaton::new(pat)
                        .map_err(ScrutariError::InvalidArgument)?;
                    &compiled
                }
            };
            for meta in seg.terms_matching_metas(fid, aut)? {
                push_term(fid, meta, 1.0, &mut leaves);
            }
        }
        _ => {}
    }
    Ok(leaves)
}

/// 在单段上执行查询 → doc 迭代器（含打分）。
pub fn execute_segment<'a>(
    seg: &'a SegmentReader,
    query: &Query,
    scorer_kind: ScorerKind,
) -> Result<Box<dyn DocIterator + Send + 'a>> {
    execute_segment_impl(seg, query, scorer_kind, None)
}

/// P9：带预编译 regex 自动机的段执行入口（search 路径复用 prepare 缓存）。
fn execute_segment_impl<'a>(
    seg: &'a SegmentReader,
    query: &Query,
    scorer_kind: ScorerKind,
    regex_aut: Option<&automaton::RegexAutomaton>,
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
                iters.push(execute_segment_impl(seg, s, scorer_kind, regex_aut)?);
            }
            Ok(Box::new(Conjunction::new(iters)))
        }
        Query::Or(subs) => {
            let mut iters = Vec::with_capacity(subs.len());
            for s in subs {
                iters.push(execute_segment_impl(seg, s, scorer_kind, regex_aut)?);
            }
            Ok(Box::new(Disjunction::new(iters)))
        }
        Query::Not { incl, excl } => {
            let incl_it = execute_segment_impl(seg, incl, scorer_kind, regex_aut)?;
            let excl_it = execute_segment_impl(seg, excl, scorer_kind, regex_aut)?;
            Ok(Box::new(Exclusion::new(incl_it, excl_it)))
        }
        Query::Boost { inner, boost } => {
            // 提升语义：分数 × boost
            let inner_it = execute_segment_impl(seg, inner, scorer_kind, regex_aut)?;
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
            execute_segment_impl(seg, &Query::Or(or), scorer_kind, regex_aut)
        }
        Query::MinMatch { subs, min_match } => {
            let mut iters = Vec::with_capacity(subs.len());
            for s in subs {
                iters.push(execute_segment_impl(seg, s, scorer_kind, regex_aut)?);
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
            execute_segment_impl(
                seg,
                &Query::MinMatch { subs, min_match },
                scorer_kind,
                regex_aut,
            )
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
            let mut nested_it = execute_segment_impl(seg, nested, scorer_kind, regex_aut)?;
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
            let group_it = execute_segment_impl(seg, group, scorer_kind, regex_aut)?;
            Ok(Box::new(iterator::FilteringIterator::new(
                group_it, group_ok,
            )))
        }
        Query::Prefix { field, prefix } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            let aut = automaton::prefix_automaton(prefix);
            let metas = seg.terms_matching_metas(fid, &aut)?;
            let scorer_for = make_scorer_for(seg, fid, scorer_kind);
            multi::multi_term_union_metas(seg, metas, scorer_for, fid)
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
            let metas = seg.terms_matching_metas(fid, &aut)?;
            let scorer_for = make_scorer_for(seg, fid, scorer_kind);
            multi::multi_term_union_metas(seg, metas, scorer_for, fid)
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
            let metas = seg.terms_matching_metas(fid, &aut)?;
            let scorer_for = make_scorer_for(seg, fid, scorer_kind);
            multi::multi_term_union_metas(seg, metas, scorer_for, fid)
        }
        Query::Regex { field, pattern } => {
            let Some(fid) = seg.meta().field_by_name(field).map(|f| f.id) else {
                return Ok(Box::new(iterator::EmptyIterator::new()));
            };
            // P9：优先复用 prepare 缓存的自动机；无缓存时现场编译
            let compiled;
            let aut = match regex_aut {
                Some(a) => a,
                None => {
                    let pat = std::str::from_utf8(pattern).map_err(|_| {
                        ScrutariError::InvalidArgument("regex pattern must be valid UTF-8".into())
                    })?;
                    compiled = automaton::RegexAutomaton::new(pat)
                        .map_err(ScrutariError::InvalidArgument)?;
                    &compiled
                }
            };
            let metas = seg.terms_matching_metas(fid, aut)?;
            let scorer_for = make_scorer_for(seg, fid, scorer_kind);
            multi::multi_term_union_metas(seg, metas, scorer_for, fid)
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
                return execute_segment_impl(
                    seg,
                    &Query::Term {
                        field: field.clone(),
                        term: terms[0].clone(),
                        boost: 1.0,
                    },
                    scorer_kind,
                    regex_aut,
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
            // P12：lead 取 docs_count 最小的词（最少文档迭代；原固定首词，首词
            // 高频时 lead 文档量巨大），follower 记录相对 lead 的词位偏移 delta。
            let mut lead_idx = 0usize;
            for (i, m) in metas.iter().enumerate() {
                if m.docs_count < metas[lead_idx].docs_count {
                    lead_idx = i;
                }
            }
            let lead = TermLeaf::new(
                seg,
                fid,
                metas[lead_idx],
                make_scorer_for(seg, fid, scorer_kind)(fid, &metas[lead_idx]),
                true,
            );
            let mut followers: Vec<(TermLeaf<'a>, i32)> = Vec::with_capacity(metas.len() - 1);
            for (i, m) in metas.iter().enumerate() {
                if i == lead_idx {
                    continue;
                }
                followers.push((
                    TermLeaf::new(
                        seg,
                        fid,
                        *m,
                        make_scorer_for(seg, fid, scorer_kind)(fid, m),
                        true,
                    ),
                    i as i32 - lead_idx as i32,
                ));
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
