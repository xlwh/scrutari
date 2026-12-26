//! 文档迭代器体系：叶子（term/all）+ 布尔组合器（conjunction/disjunction/
//! min_match/exclusion），对齐 iresearch 执行模型（pull iterator + lazy score）。

use crate::formats::postings::PostingsIter;
use crate::index::segment_reader::SegmentReader;
use std::collections::BinaryHeap;

/// 文档 id（段内 0 起）。
pub type DocId = u32;

/// 文档迭代器抽象。
///
/// 生命周期约定：`advance()`/`seek()` 后 `doc()`/`freq()`/`score()` 指向当前 doc；
/// `seek(target)` = 前进到首个 ≥ target 的 doc（幂等于 advance 语义，成本可优化）。
pub trait DocIterator: Send {
    /// 前进到下一个 doc；None = 耗尽。
    fn advance(&mut self) -> Option<DocId>;

    /// 前进到首个 ≥ target 的 doc；None = 耗尽（target 之后无 doc）。
    fn seek(&mut self, target: DocId) -> Option<DocId>;

    /// 当前 doc（advance/seek 成功后有效）。
    fn doc(&self) -> DocId;

    /// 当前 doc 的词频（叶子实现；组合器 = 首个子迭代器或专用值）。
    fn freq(&self) -> u32 {
        1
    }

    /// 当前 doc 的匹配位置序列（phrase/高亮用）。
    fn positions(&mut self) -> Option<&[u32]> {
        None
    }

    /// 当前 doc 的匹配 offsets 序列。
    fn offsets(&mut self) -> Option<&[(u32, u32)]> {
        None
    }

    /// 当前 doc 的打分（叶子实现带统计；组合器按 merge 语义合成）。
    fn score(&self) -> f32 {
        0.0
    }

    /// cost 估计（越小越先做 lead；u64::MAX = 未知）。
    fn size_hint(&self) -> u64 {
        u64::MAX
    }
}

/// 空迭代器（缺字段/缺 term 查询的统一空结果）。
pub struct EmptyIterator {
    cur: Option<DocId>,
}

impl EmptyIterator {
    /// 创建。
    pub fn new() -> Self {
        EmptyIterator { cur: None }
    }
}

impl Default for EmptyIterator {
    fn default() -> Self {
        Self::new()
    }
}

impl DocIterator for EmptyIterator {
    fn advance(&mut self) -> Option<DocId> {
        None
    }
    fn seek(&mut self, _target: DocId) -> Option<DocId> {
        None
    }
    fn doc(&self) -> DocId {
        self.cur.unwrap_or(u32::MAX)
    }
    fn score(&self) -> f32 {
        0.0
    }
    fn size_hint(&self) -> u64 {
        0
    }
}

/// 文档列表迭代器（column_existence 等静态 doc 集合；分数恒 0，freq 1）。
///
/// 遵守耗尽契约：耗尽后 `doc()` 返回 `u32::MAX`。
pub struct DocListIterator {
    /// 升序 doc 列表（构造时已过滤被删 doc）。
    docs: Vec<DocId>,
    idx: usize,
    cur: Option<DocId>,
}

impl DocListIterator {
    /// 创建（`docs` 必须升序且无重复）。
    pub fn new(docs: Vec<DocId>) -> Self {
        DocListIterator {
            docs,
            idx: 0,
            cur: None,
        }
    }
}

impl DocIterator for DocListIterator {
    fn advance(&mut self) -> Option<DocId> {
        if self.idx < self.docs.len() {
            let d = self.docs[self.idx];
            self.idx += 1;
            self.cur = Some(d);
            Some(d)
        } else {
            self.cur = None;
            None
        }
    }

    fn seek(&mut self, target: DocId) -> Option<DocId> {
        // 已在 ≥ target 的 doc 上：直接返回（与 TermLeaf::seek 契约一致）
        if let Some(cur) = self.cur {
            if cur >= target {
                return Some(cur);
            }
        }
        match self.docs[self.idx.min(self.docs.len())..].binary_search(&target) {
            Ok(i) => {
                self.idx += i + 1;
                self.cur = Some(target);
                Some(target)
            }
            Err(i) => {
                let pos = self.idx + i;
                if pos < self.docs.len() {
                    self.idx = pos + 1;
                    self.cur = Some(self.docs[pos]);
                    Some(self.docs[pos])
                } else {
                    self.idx = self.docs.len();
                    self.cur = None;
                    None
                }
            }
        }
    }

    fn doc(&self) -> DocId {
        self.cur.unwrap_or(u32::MAX)
    }

    fn size_hint(&self) -> u64 {
        self.docs.len() as u64
    }
}

/// 过滤迭代器：包装内层迭代器，仅放行 `allow`（升序无重复）中的 doc。
///
/// 分数透传内层（ByNestedFilter 保留 group 打分）；耗尽契约 `doc()` =
/// `u32::MAX`。`allow` 为空 → 直接空迭代器语义。
pub struct FilteringIterator<'a> {
    inner: Box<dyn DocIterator + Send + 'a>,
    allow: Vec<DocId>,
    cur: Option<DocId>,
}

impl<'a> FilteringIterator<'a> {
    /// 创建（`allow` 升序且无重复；内部去重排序保证）。
    pub fn new(inner: Box<dyn DocIterator + Send + 'a>, allow: Vec<DocId>) -> Self {
        let mut allow = allow;
        allow.sort_unstable();
        allow.dedup();
        FilteringIterator {
            inner,
            allow,
            cur: None,
        }
    }

    /// 首个 ≥ target 的允许 doc。
    fn next_allowed_ge(&self, target: DocId) -> Option<DocId> {
        let i = self.allow.partition_point(|&d| d < target);
        self.allow.get(i).copied()
    }
}

impl DocIterator for FilteringIterator<'_> {
    fn advance(&mut self) -> Option<DocId> {
        loop {
            match self.inner.advance() {
                Some(d) if self.allow.contains(&d) => {
                    self.cur = Some(d);
                    return Some(d);
                }
                Some(_) => continue,
                None => {
                    self.cur = None;
                    return None;
                }
            }
        }
    }

    fn seek(&mut self, target: DocId) -> Option<DocId> {
        // 已在 ≥ target 的允许 doc 上：直接返回（与叶子 seek 契约一致）
        if let Some(cur) = self.cur {
            if cur >= target {
                return Some(cur);
            }
        }
        let Some(mut next_allowed) = self.next_allowed_ge(target) else {
            self.cur = None;
            return None;
        };
        loop {
            match self.inner.seek(next_allowed) {
                Some(d) if d == next_allowed => {
                    self.cur = Some(d);
                    return Some(d);
                }
                Some(d) => {
                    // 内层跳过了 next_allowed → 下一个允许 doc ≥ d
                    match self.next_allowed_ge(d) {
                        Some(a) => next_allowed = a,
                        None => {
                            self.cur = None;
                            return None;
                        }
                    }
                }
                None => {
                    self.cur = None;
                    return None;
                }
            }
        }
    }

    fn doc(&self) -> DocId {
        self.cur.unwrap_or(u32::MAX)
    }

    fn score(&self) -> f32 {
        self.inner.score()
    }

    fn size_hint(&self) -> u64 {
        self.inner.size_hint()
    }
}

/// term 叶子迭代器（借用段 reader）。
pub struct TermLeaf<'a> {
    it: PostingsIter<'a>,
    reader: &'a SegmentReader,
    /// 当前 doc（None = 未启动/耗尽）。
    cur: Option<DocId>,
    /// 当前 doc 的 term freq。
    freq: u32,
    /// 去虚化评分上下文（M10d：freq + doc → score，公式与 TermScorer 一致）。
    scorer: crate::search::scorer::TermScorerCtx<'a>,
    /// 跳过已删除文档。
    live_only: bool,
    /// P9：block-max 缓存（当前块号 → 块末 doc 与块分数上界；块变化时重算）。
    blk_id: usize,
    blk_last: u32,
    blk_ub: f32,
}

impl<'a> TermLeaf<'a> {
    /// θ 块剪枝（M10 block-max score 版；原 M7c freq 阈值版弃用）：三态结果
    /// 透传（Continue = 当前块仍可达，正常继续；Repositioned = 已定位待处理
    /// doc，调用方须消费——块首命中不得丢失；Exhausted = 剩余全部块
    /// ub ≤ θ）。重定位项经 live 过滤。
    pub fn prune_to_min_score(
        &mut self,
        theta: f32,
    ) -> crate::error::Result<crate::formats::postings::SkipPrune> {
        let cur = self.cur.unwrap_or(0);
        let ub_of = self.scorer.block_ub_of();
        match self.it.skip_to_min_score(cur, theta, &ub_of)? {
            crate::formats::postings::SkipPrune::Continue => {
                Ok(crate::formats::postings::SkipPrune::Continue)
            }
            crate::formats::postings::SkipPrune::Repositioned(doc, freq) => {
                let mut doc = doc;
                let mut f = freq;
                loop {
                    if !self.live_only || !self.reader.is_masked(doc) {
                        self.cur = Some(doc);
                        self.freq = f;
                        return Ok(crate::formats::postings::SkipPrune::Repositioned(doc, f));
                    }
                    match self.it.advance() {
                        Some((d, fr)) => {
                            doc = d;
                            f = fr;
                        }
                        None => {
                            self.cur = None;
                            self.freq = 0;
                            return Ok(crate::formats::postings::SkipPrune::Exhausted);
                        }
                    }
                }
            }
            crate::formats::postings::SkipPrune::Exhausted => {
                self.cur = None;
                self.freq = 0;
                Ok(crate::formats::postings::SkipPrune::Exhausted)
            }
        }
    }

    /// 创建 term 叶子迭代器（term 须存在；否则用 [`SegmentReader::term_info`] 先判）。
    pub fn new(
        reader: &'a SegmentReader,
        field_id: u32,
        meta: crate::formats::terms::TermMeta,
        scorer: crate::search::scorer::TermScorerCtx<'a>,
        live_only: bool,
    ) -> Self {
        let has_pos = reader.field_meta_pos(field_id);
        let has_off = reader.field_meta_offsets(field_id);
        let (docs, pos, pay) = reader.postings_slices();
        let it = PostingsIter::new(docs, pos, pay, meta, has_pos, has_off);
        TermLeaf {
            it,
            reader,
            cur: None,
            freq: 0,
            scorer,
            live_only,
            blk_id: usize::MAX,
            blk_last: u32::MAX,
            blk_ub: 0.0,
        }
    }

    /// P9：当前块的 `(块末 doc, 块分数上界)`（仅在 cur 有效时语义明确）。
    ///
    /// 块上界取自 skip 元数据 `(max_freq, min_len)`；单块 term 用全局上界且
    /// 块末视为 `u32::MAX`（剩余 doc 全在该块内）。块号未变时走缓存。
    pub fn block_bounds(&mut self) -> (u32, f32) {
        let id = self.it.cur_block_id();
        if id != self.blk_id {
            let (last, ub) = match self.it.cur_block_meta() {
                Some((mf, ml)) => (self.it.cur_block_last(), self.scorer.block_ub(mf, ml)),
                None => (u32::MAX, self.scorer.upper_bound()),
            };
            self.blk_id = id;
            self.blk_last = last;
            self.blk_ub = ub;
        }
        (self.blk_last, self.blk_ub)
    }

    /// P9：全局分数上界（BM25: `idf*(k1+1)*boost`）。
    pub fn upper_bound(&self) -> f32 {
        self.scorer.upper_bound()
    }

    fn next_alive(&mut self) -> Option<(DocId, u32)> {
        loop {
            let (doc, freq) = self.it.advance()?;
            if self.live_only && self.reader.is_masked(doc) {
                continue;
            }
            return Some((doc, freq));
        }
    }
}

impl<'a> DocIterator for TermLeaf<'a> {
    fn advance(&mut self) -> Option<DocId> {
        // 耗尽契约：doc() 须返回 u32::MAX（WAND retain 依赖）
        let Some((doc, freq)) = self.next_alive() else {
            self.cur = None;
            self.freq = 0;
            return None;
        };
        self.cur = Some(doc);
        self.freq = freq;
        Some(doc)
    }

    fn seek(&mut self, target: DocId) -> Option<DocId> {
        // 已在 ≥ target 的 doc 上：直接返回
        if let Some(d) = self.cur {
            if d >= target {
                return Some(d);
            }
        }
        // 底层 seek 直接返回首个 ≥ target 的原始 doc（解码错误视同耗尽）
        let (mut doc, mut freq) = match self.it.seek(target) {
            Ok(Some(x)) => x,
            _ => {
                self.cur = None;
                return None;
            }
        };
        // 跳过 masked
        loop {
            if !self.live_only || !self.reader.is_masked(doc) {
                self.cur = Some(doc);
                self.freq = freq;
                return Some(doc);
            }
            match self.it.advance() {
                Some(x) => {
                    doc = x.0;
                    freq = x.1;
                }
                None => {
                    self.cur = None;
                    return None;
                }
            }
        }
    }

    fn doc(&self) -> DocId {
        self.cur.unwrap_or(u32::MAX)
    }

    fn freq(&self) -> u32 {
        self.freq
    }

    fn positions(&mut self) -> Option<&[u32]> {
        self.it.positions()
    }

    fn offsets(&mut self) -> Option<&[(u32, u32)]> {
        self.it.offsets()
    }

    fn score(&self) -> f32 {
        match self.cur {
            Some(doc) => self.scorer.score(self.freq, doc),
            None => 0.0,
        }
    }

    fn size_hint(&self) -> u64 {
        self.it.meta().docs_count as u64
    }
}

/// all 迭代器：全量存活文档。
pub struct AllIterator<'a> {
    reader: &'a SegmentReader,
    next_doc: DocId,
    scorer_value: f32,
    exhausted: bool,
}

impl<'a> AllIterator<'a> {
    /// 创建全量迭代器（scorer_value 通常为 boost 或 0）。
    pub fn new(reader: &'a SegmentReader, scorer_value: f32) -> Self {
        AllIterator {
            reader,
            next_doc: 0,
            scorer_value,
            exhausted: false,
        }
    }
}

impl<'a> DocIterator for AllIterator<'a> {
    fn advance(&mut self) -> Option<DocId> {
        loop {
            let doc = self.next_doc;
            if doc >= self.reader.doc_count() {
                self.exhausted = true;
                return None;
            }
            self.next_doc += 1;
            if !self.reader.is_masked(doc) {
                return Some(doc);
            }
        }
    }

    fn seek(&mut self, target: DocId) -> Option<DocId> {
        self.next_doc = self.next_doc.max(target);
        self.advance()
    }

    fn doc(&self) -> DocId {
        if self.exhausted {
            u32::MAX
        } else {
            self.next_doc.saturating_sub(1)
        }
    }

    fn score(&self) -> f32 {
        self.scorer_value
    }

    fn size_hint(&self) -> u64 {
        self.reader.live_doc_count() as u64
    }
}

/// 代价比较用的最小堆节点（disjunction）。
struct HeapNode {
    doc: DocId,
    idx: usize,
}

impl PartialEq for HeapNode {
    fn eq(&self, other: &Self) -> bool {
        self.doc == other.doc && self.idx == other.idx
    }
}
impl Eq for HeapNode {}
impl PartialOrd for HeapNode {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapNode {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // BinaryHeap 是最大堆：反转 doc 使其成为最小堆
        other.doc.cmp(&self.doc)
    }
}

/// 并集引擎最小堆/数组节点（P5：8 字节紧凑槽位，替代 BinaryHeap<HeapNode>——
/// perf 实证 or4/prefix/zh or2 热路径 BinaryHeap pop/push 占 9–14%）。
#[derive(Clone, Copy)]
struct UNode {
    doc: u32,
    idx: u32,
}

/// 并集小 k 阈值：≤ 此值用无序数组线性扫描（k≤8 时 O(k) 常数远小于堆 sift）。
const SMALL_UNION_K: usize = 8;

/// 最小堆下沉（UNode 按 doc 比较；稳定不影响语义——同 doc 节点全部合并）。
#[inline]
fn unode_sift_down(nodes: &mut [UNode], mut i: usize) {
    let n = nodes.len();
    let item = nodes[i];
    loop {
        let mut c = 2 * i + 1;
        if c >= n {
            break;
        }
        if c + 1 < n && nodes[c + 1].doc < nodes[c].doc {
            c += 1;
        }
        if nodes[c].doc >= item.doc {
            break;
        }
        nodes[i] = nodes[c];
        i = c;
    }
    nodes[i] = item;
}

/// 原地建堆（Floyd）。
fn unode_heapify(nodes: &mut [UNode]) {
    let n = nodes.len();
    if n < 2 {
        return;
    }
    for i in (0..n / 2).rev() {
        unode_sift_down(nodes, i);
    }
}

/// disjunction（k 路并集，最小堆驱动；score = Σ 命中子分）。
///
/// P5：小 k（≤ [`SMALL_UNION_K`]）无序数组线性合并（无堆操作）；大 k 自研
/// 紧凑堆 + 原地替换根后 sift_down（每次推进 1 次 sift 而非 pop+push 2 次）。
pub struct Disjunction<'a> {
    subs: Vec<Box<dyn DocIterator + Send + 'a>>,
    nodes: Vec<UNode>,
    heap_mode: bool,
    cur: Option<DocId>,
    /// advance 时捕获的合成分数（命中子迭代器推进走之后仍可读）。
    last_score: f32,
}

impl<'a> Disjunction<'a> {
    /// 创建并集迭代器（按 cost 升序排列子迭代器可提升剪枝效率）。
    pub fn new(mut subs: Vec<Box<dyn DocIterator + Send + 'a>>) -> Self {
        let mut nodes = Vec::with_capacity(subs.len());
        for (idx, it) in subs.iter_mut().enumerate() {
            if let Some(doc) = it.advance() {
                nodes.push(UNode {
                    doc,
                    idx: idx as u32,
                });
            }
        }
        let heap_mode = nodes.len() > SMALL_UNION_K;
        if heap_mode {
            unode_heapify(&mut nodes);
        }
        Disjunction {
            subs,
            nodes,
            heap_mode,
            cur: None,
            last_score: 0.0,
        }
    }
}

impl<'a> DocIterator for Disjunction<'a> {
    fn advance(&mut self) -> Option<DocId> {
        if self.nodes.is_empty() {
            self.cur = None;
            self.last_score = 0.0;
            return None;
        }
        if !self.heap_mode {
            // 小 k：线性扫最小 doc，再合并所有同 doc 子迭代器（先捕分再推进）
            let mut min_doc = u32::MAX;
            for n in &self.nodes {
                if n.doc < min_doc {
                    min_doc = n.doc;
                }
            }
            if min_doc == u32::MAX {
                self.nodes.clear();
                self.cur = None;
                self.last_score = 0.0;
                return None;
            }
            let mut score = 0.0f32;
            for n in self.nodes.iter_mut() {
                if n.doc == min_doc {
                    let idx = n.idx as usize;
                    score += self.subs[idx].score();
                    n.doc = match self.subs[idx].advance() {
                        Some(d) => d,
                        None => u32::MAX,
                    };
                }
            }
            self.cur = Some(min_doc);
            self.last_score = score;
            return Some(min_doc);
        }
        // 大 k：堆顶即最小 doc；同 doc 节点循环合并。
        let doc = self.nodes[0].doc;
        let mut score = 0.0f32;
        loop {
            let idx = self.nodes[0].idx as usize;
            score += self.subs[idx].score();
            match self.subs[idx].advance() {
                Some(next) => {
                    self.nodes[0].doc = next;
                    unode_sift_down(&mut self.nodes, 0);
                }
                None => {
                    let last = self.nodes.pop().expect("non-empty heap");
                    if self.nodes.is_empty() {
                        break;
                    }
                    self.nodes[0] = last;
                    unode_sift_down(&mut self.nodes, 0);
                }
            }
            if self.nodes.is_empty() || self.nodes[0].doc != doc {
                break;
            }
        }
        self.cur = Some(doc);
        self.last_score = score;
        Some(doc)
    }

    fn seek(&mut self, target: DocId) -> Option<DocId> {
        // 对所有子迭代器 seek(target) 后重建堆/数组
        self.nodes.clear();
        for (idx, it) in self.subs.iter_mut().enumerate() {
            if let Some(doc) = it.seek(target) {
                self.nodes.push(UNode {
                    doc,
                    idx: idx as u32,
                });
            }
        }
        self.heap_mode = self.nodes.len() > SMALL_UNION_K;
        if self.heap_mode {
            unode_heapify(&mut self.nodes);
        }
        self.advance()
    }

    fn doc(&self) -> DocId {
        self.cur.unwrap_or(u32::MAX)
    }

    fn score(&self) -> f32 {
        // advance 时捕获的合成（Σ 命中子分）；推进后子迭代器 doc 已越界不可回读
        self.last_score
    }

    fn size_hint(&self) -> u64 {
        self.subs
            .iter()
            .map(|s| s.size_hint())
            .sum::<u64>()
            .min(u64::MAX / 2)
    }
}

/// P5：term 并集专用引擎（去虚化：直接持有 `Vec<TermLeaf>`，无 Box<dyn>
/// 逐子虚调用；合并算法与 [`Disjunction`] 相同：小 k 线性 / 大 k 紧凑堆）。
pub struct TermUnion<'a> {
    leaves: Vec<TermLeaf<'a>>,
    nodes: Vec<UNode>,
    heap_mode: bool,
    cur: Option<DocId>,
    last_score: f32,
}

impl<'a> TermUnion<'a> {
    /// 创建（叶子须已按 term 构造，live 过滤在叶内）。
    pub fn new(mut leaves: Vec<TermLeaf<'a>>) -> Self {
        let mut nodes = Vec::with_capacity(leaves.len());
        for (idx, leaf) in leaves.iter_mut().enumerate() {
            if let Some(doc) = leaf.advance() {
                nodes.push(UNode {
                    doc,
                    idx: idx as u32,
                });
            }
        }
        let heap_mode = nodes.len() > SMALL_UNION_K;
        if heap_mode {
            unode_heapify(&mut nodes);
        }
        TermUnion {
            leaves,
            nodes,
            heap_mode,
            cur: None,
            last_score: 0.0,
        }
    }
}

impl<'a> DocIterator for TermUnion<'a> {
    fn advance(&mut self) -> Option<DocId> {
        if self.nodes.is_empty() {
            self.cur = None;
            self.last_score = 0.0;
            return None;
        }
        if !self.heap_mode {
            let mut min_doc = u32::MAX;
            for n in &self.nodes {
                if n.doc < min_doc {
                    min_doc = n.doc;
                }
            }
            if min_doc == u32::MAX {
                self.nodes.clear();
                self.cur = None;
                self.last_score = 0.0;
                return None;
            }
            let mut score = 0.0f32;
            for n in self.nodes.iter_mut() {
                if n.doc == min_doc {
                    let idx = n.idx as usize;
                    score += self.leaves[idx].score();
                    n.doc = match self.leaves[idx].advance() {
                        Some(d) => d,
                        None => u32::MAX,
                    };
                }
            }
            self.cur = Some(min_doc);
            self.last_score = score;
            return Some(min_doc);
        }
        let doc = self.nodes[0].doc;
        let mut score = 0.0f32;
        loop {
            let idx = self.nodes[0].idx as usize;
            score += self.leaves[idx].score();
            match self.leaves[idx].advance() {
                Some(next) => {
                    self.nodes[0].doc = next;
                    unode_sift_down(&mut self.nodes, 0);
                }
                None => {
                    let last = self.nodes.pop().expect("non-empty heap");
                    if self.nodes.is_empty() {
                        break;
                    }
                    self.nodes[0] = last;
                    unode_sift_down(&mut self.nodes, 0);
                }
            }
            if self.nodes.is_empty() || self.nodes[0].doc != doc {
                break;
            }
        }
        self.cur = Some(doc);
        self.last_score = score;
        Some(doc)
    }

    fn seek(&mut self, target: DocId) -> Option<DocId> {
        self.nodes.clear();
        for (idx, leaf) in self.leaves.iter_mut().enumerate() {
            if let Some(doc) = leaf.seek(target) {
                self.nodes.push(UNode {
                    doc,
                    idx: idx as u32,
                });
            }
        }
        self.heap_mode = self.nodes.len() > SMALL_UNION_K;
        if self.heap_mode {
            unode_heapify(&mut self.nodes);
        }
        self.advance()
    }

    fn doc(&self) -> DocId {
        self.cur.unwrap_or(u32::MAX)
    }

    fn score(&self) -> f32 {
        self.last_score
    }

    fn size_hint(&self) -> u64 {
        self.leaves
            .iter()
            .map(|l| l.size_hint())
            .sum::<u64>()
            .min(u64::MAX / 2)
    }
}

/// conjunction（k 路交集：least-cost lead + 其余 seek；score = Σ 子分）。
pub struct Conjunction<'a> {
    subs: Vec<Box<dyn DocIterator + Send + 'a>>,
    cur: Option<DocId>,
    done: bool,
}

impl<'a> Conjunction<'a> {
    /// 创建交集迭代器（内部按 cost 升序：lead = size_hint 最小者）。
    pub fn new(mut subs: Vec<Box<dyn DocIterator + Send + 'a>>) -> Self {
        subs.sort_by_key(|s| s.size_hint());
        let done = subs.is_empty();
        Conjunction {
            subs,
            cur: None,
            done,
        }
    }
}

impl<'a> DocIterator for Conjunction<'a> {
    fn advance(&mut self) -> Option<DocId> {
        if self.done {
            return None;
        }
        // lead 推进；其余 converge。
        // 关键不变量：candidate 变化（follower 或 lead 前移）时双方都必须
        // 收敛到新 candidate，emit 前全部子迭代器精确位于 candidate。
        let Some(mut candidate) = self.subs[0].advance() else {
            self.done = true;
            self.cur = None;
            return None;
        };
        'outer: loop {
            for it in self.subs[1..].iter_mut() {
                match it.seek(candidate) {
                    Some(d) if d == candidate => {}
                    Some(d) => {
                        candidate = d;
                        // lead 也要收敛；若 lead 越过新候选则继续收敛 follower
                        match self.subs[0].seek(candidate) {
                            Some(d2) => {
                                candidate = d2;
                                continue 'outer;
                            }
                            None => {
                                self.done = true;
                                self.cur = None;
                                return None;
                            }
                        }
                    }
                    None => {
                        self.done = true;
                        self.cur = None;
                        return None;
                    }
                }
            }
            break;
        }
        self.cur = Some(candidate);
        Some(candidate)
    }

    fn seek(&mut self, target: DocId) -> Option<DocId> {
        if self.done {
            return None;
        }
        let Some(mut candidate) = self.subs[0].seek(target) else {
            self.done = true;
            self.cur = None;
            return None;
        };
        'outer: loop {
            for it in self.subs[1..].iter_mut() {
                match it.seek(candidate) {
                    Some(d) if d == candidate => {}
                    Some(d) => {
                        candidate = d;
                        match self.subs[0].seek(candidate) {
                            Some(d2) => {
                                candidate = d2;
                                continue 'outer;
                            }
                            None => {
                                self.done = true;
                                self.cur = None;
                                return None;
                            }
                        }
                    }
                    None => {
                        self.done = true;
                        self.cur = None;
                        return None;
                    }
                }
            }
            break;
        }
        self.cur = Some(candidate);
        Some(candidate)
    }

    fn doc(&self) -> DocId {
        self.cur.unwrap_or(u32::MAX)
    }

    fn score(&self) -> f32 {
        let mut s = 0.0;
        for it in &self.subs {
            s += it.score();
        }
        s
    }

    fn size_hint(&self) -> u64 {
        self.subs
            .iter()
            .map(|s| s.size_hint())
            .min()
            .unwrap_or(u64::MAX)
    }
}

/// exclusion（incl − excl；score = incl 分数）。
pub struct Exclusion<'a> {
    incl: Box<dyn DocIterator + Send + 'a>,
    excl: Box<dyn DocIterator + Send + 'a>,
    cur: Option<DocId>,
}

impl<'a> Exclusion<'a> {
    /// 创建排除迭代器。
    pub fn new(
        incl: Box<dyn DocIterator + Send + 'a>,
        excl: Box<dyn DocIterator + Send + 'a>,
    ) -> Self {
        Exclusion {
            incl,
            excl,
            cur: None,
        }
    }
}

impl<'a> DocIterator for Exclusion<'a> {
    fn advance(&mut self) -> Option<DocId> {
        loop {
            let Some(doc) = self.incl.advance() else {
                self.cur = None;
                return None;
            };
            // excl 已越过 doc 则无须 seek
            if self.excl.doc() == doc || self.excl.seek(doc) == Some(doc) {
                continue;
            }
            self.cur = Some(doc);
            return Some(doc);
        }
    }

    fn seek(&mut self, target: DocId) -> Option<DocId> {
        let Some(mut doc) = self.incl.seek(target) else {
            self.cur = None;
            return None;
        };
        loop {
            if self.excl.doc() == doc || self.excl.seek(doc) == Some(doc) {
                let Some(next) = self.incl.advance() else {
                    self.cur = None;
                    return None;
                };
                doc = next;
                continue;
            }
            self.cur = Some(doc);
            return Some(doc);
        }
    }

    fn doc(&self) -> DocId {
        self.cur.unwrap_or(u32::MAX)
    }

    fn score(&self) -> f32 {
        self.incl.score()
    }

    fn size_hint(&self) -> u64 {
        self.incl.size_hint()
    }
}

/// min_match：≥ `min` 个子迭代器命中的 doc（score = Σ 命中子分）。
pub struct MinMatch<'a> {
    subs: Vec<Box<dyn DocIterator + Send + 'a>>,
    min: usize,
    cur: Option<DocId>,
}

impl<'a> MinMatch<'a> {
    /// 创建 min-match 迭代器。
    pub fn new(subs: Vec<Box<dyn DocIterator + Send + 'a>>, min: usize) -> Self {
        MinMatch {
            subs,
            min: min.max(1),
            cur: None,
        }
    }
}

impl<'a> DocIterator for MinMatch<'a> {
    fn advance(&mut self) -> Option<DocId> {
        // 全部推进到候选 doc，取最小；计数命中数
        loop {
            // 推进所有未对齐的子迭代器
            let mut heap: BinaryHeap<HeapNode> = BinaryHeap::with_capacity(self.subs.len());
            for (idx, it) in self.subs.iter_mut().enumerate() {
                // 每次推进到不小于上一个候选的 doc
                let floor = self.cur.map(|c| c + 1).unwrap_or(0);
                if let Some(d) = it.seek(floor) {
                    heap.push(HeapNode { doc: d, idx });
                }
            }
            let Some(top) = heap.peek() else {
                self.cur = None;
                return None;
            };
            let candidate = top.doc;
            // 计数命中 candidate 的子迭代器数
            let mut hits = 0usize;
            for it in self.subs.iter_mut() {
                if it.seek(candidate) == Some(candidate) {
                    hits += 1;
                }
            }
            if hits >= self.min {
                self.cur = Some(candidate);
                return Some(candidate);
            }
            self.cur = Some(candidate); // 供下一轮 floor 前进
        }
    }

    fn seek(&mut self, target: DocId) -> Option<DocId> {
        self.cur = Some(target.saturating_sub(1));
        self.advance()
    }

    fn doc(&self) -> DocId {
        self.cur.unwrap_or(u32::MAX)
    }

    fn score(&self) -> f32 {
        let mut s = 0.0;
        let cur = self.cur.unwrap_or(u32::MAX);
        for it in &self.subs {
            if it.doc() == cur {
                s += it.score();
            }
        }
        s
    }

    fn size_hint(&self) -> u64 {
        self.subs
            .iter()
            .map(|s| s.size_hint())
            .min()
            .unwrap_or(u64::MAX)
    }
}
