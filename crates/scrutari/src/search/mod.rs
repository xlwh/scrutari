//! 查询引擎：Query DSL + per-segment 执行 + TopK 归并（M4a 核心：term/all/布尔）。

pub mod iterator;
pub mod scorer;

use crate::error::{Result, ScrutariError};
use crate::formats::terms::TermMeta;
use crate::index::index_reader::IndexState;
use crate::index::segment_reader::SegmentReader;
use iterator::{Conjunction, Disjunction, DocId, DocIterator, Exclusion, TermLeaf};
use scorer::{ScorerKind, TermScorer};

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
}

/// 搜索选项。
#[derive(Debug, Clone)]
pub struct SearchOptions {
    /// Top-K 大小（usize::MAX = 全量收集）。
    pub top_k: usize,
    /// 打分器。
    pub scorer: ScorerKind,
}

impl Default for SearchOptions {
    fn default() -> Self {
        SearchOptions {
            top_k: 10,
            scorer: ScorerKind::Bm25,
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
        Query::All => {}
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
    // Top-K：score 降序，并列按 (segment, doc) 升序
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
            let sc = TermScorer::new(seg, fid, meta.docs_count, scorer_kind, *boost);
            let leaf = TermLeaf::new(
                seg,
                fid,
                meta,
                Box::new(move |freq, doc| sc.score(seg, fid, freq, doc)),
                true,
            );
            Ok(Box::new(leaf))
        }
        Query::All => Ok(Box::new(iterator::AllIterator::new(seg, 0.0))),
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
