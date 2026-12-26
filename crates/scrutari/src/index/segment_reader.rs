//! SegmentReader：段只读视图（FST term 查找 + postings/skip + stored + norms + docs_mask）。

use crate::common::bitmap::{mask_deserialize, DocsMask};
use crate::directory::{Directory, FileSlice};
use fst::IntoStreamer;

/// fst::map::Stream → std Iterator 适配器（key 拷贝为 owned）。
struct FstStreamAdapter<'m>(fst::map::Stream<'m, fst::automaton::AlwaysMatch>);

/// 跳过 4 字节 field_id 前缀后再把字节喂给查询自动机（fst 流式求交用）。
struct FieldPrefixedAutomaton<'a, A: fst::Automaton> {
    prefix: &'a [u8],
    aut: &'a A,
}

impl<A: fst::Automaton> fst::Automaton for FieldPrefixedAutomaton<'_, A>
where
    A::State: Clone,
{
    type State = Option<(usize, A::State)>;

    fn start(&self) -> Self::State {
        Some((0, fst::Automaton::start(self.aut)))
    }

    fn is_match(&self, st: &Self::State) -> bool {
        match st {
            Some((i, s)) => *i == self.prefix.len() && fst::Automaton::is_match(self.aut, s),
            None => false,
        }
    }

    fn can_match(&self, st: &Self::State) -> bool {
        match st {
            Some((i, _)) if *i < self.prefix.len() => true,
            Some((_, s)) => fst::Automaton::can_match(self.aut, s),
            None => false,
        }
    }

    fn accept(&self, st: &Self::State, byte: u8) -> Self::State {
        let (i, s) = st.as_ref()?;
        if *i < self.prefix.len() {
            if self.prefix[*i] == byte {
                Some((*i + 1, s.clone()))
            } else {
                None
            }
        } else {
            Some((*i, fst::Automaton::accept(self.aut, s, byte)))
        }
    }
}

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
use std::sync::Arc;

/// P13：term 块缓存容量（块解码后条目；每 reader 固定上限）。
const TERM_BLOCK_CACHE_CAP: usize = 48;

/// P13：解码后的 term 块（SegmentReader 内共享缓存条目，Arc 只读复用）。
#[derive(Debug)]
pub struct TermBlockView {
    /// 块所属字段 id。
    pub field_id: u32,
    /// 块内全部 term（升序）。
    pub entries: Vec<TermEntry>,
}

/// P13：term 块级 LRU 缓存（每 reader 一份，跨查询复用）。
///
/// FsDirectory 下每次 `term_info` 都要 pread 整个 .trm 块 + 解码分配
/// Vec<TermEntry>（or4 一次查询 4 词 × 5 段 = 20 次块读）；同一 reader 的
/// 重复查询（or/term 高频路径）几乎全部命中缓存。
#[derive(Debug)]
struct TermBlockLru {
    cap: usize,
    /// 最近使用在前。
    entries: Vec<(usize, Arc<TermBlockView>)>,
}

impl TermBlockLru {
    fn new(cap: usize) -> Self {
        TermBlockLru {
            cap: cap.max(1),
            entries: Vec::new(),
        }
    }

    /// P14：只读命中查找（不动 LRU 顺序 → 读锁即可并发）。
    fn peek(&self, block_idx: usize) -> Option<Arc<TermBlockView>> {
        self.entries
            .iter()
            .find(|(i, _)| *i == block_idx)
            .map(|(_, v)| v.clone())
    }

    fn insert(&mut self, block_idx: usize, view: Arc<TermBlockView>) {
        if let Some(pos) = self.entries.iter().position(|(i, _)| *i == block_idx) {
            self.entries.remove(pos);
        }
        if self.entries.len() >= self.cap {
            self.entries.pop();
        }
        self.entries.insert(0, (block_idx, view));
    }
}

/// 段只读视图。
#[derive(Debug)]
pub struct SegmentReader {
    dir: Box<dyn Directory>,
    meta: SegmentMeta,
    fst: fst::Map<Vec<u8>>,
    terms: TermsReader,
    /// P13：解码 term 块 LRU（跨查询复用；读路径共享）。
    /// P14：RwLock 读多写少——命中路径只持读锁，多线程并发查询无互斥竞争。
    terms_cache: parking_lot::RwLock<TermBlockLru>,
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
            terms_cache: parking_lot::RwLock::new(TermBlockLru::new(TERM_BLOCK_CACHE_CAP)),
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
        // P13：走块级 LRU 缓存（跨查询复用；不再每次 pread + 解码分配）
        let blk = self.terms_block(block_idx as usize)?;
        Ok(blk
            .entries
            .iter()
            .find(|e| e.term == term)
            .map(|e| e.meta))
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
        let blk = self.terms_block(block_idx as usize)?;
        Ok(blk
            .entries
            .iter()
            .find(|e| e.term == term)
            .cloned())
    }

    /// 收集字段中所有匹配自动机的 term（M4b 多词查询：prefix/wildcard/fuzzy/range）。
    ///
    /// P2 原型：fst 流式求交（跳过 4 字节 field_id 前缀后交给查询自动机），
    /// 不匹配子树直接剪枝，避免线性扫描字段内全部 term。
    pub fn terms_matching<A: fst::Automaton>(
        &self,
        field_id: u32,
        aut: &A,
    ) -> Result<Vec<TermEntry>>
    where
        A::State: Clone,
    {
        use fst::{IntoStreamer, Streamer};
        let prefix = field_id.to_be_bytes();
        let wrapped = FieldPrefixedAutomaton {
            prefix: &prefix,
            aut,
        };
        let mut out = Vec::new();
        let mut stream = self.fst.search(wrapped).into_stream();
        while let Some((key, block_idx)) = stream.next() {
            let term = &key[prefix.len()..];
            let blk = self.terms_block(block_idx as usize)?;
            if let Some(e) = blk.entries.iter().find(|e| e.term.as_slice() == term) {
                out.push(e.clone());
            }
        }
        Ok(out)
    }

    /// P5：仅返回匹配 term 的 meta（零 term 克隆分配 + 同块缓存游标复用）。
    ///
    /// FST 输出 key 全局升序；同块内 term 升序 → 块内游标单调前移。
    pub fn terms_matching_metas<A: fst::Automaton>(
        &self,
        field_id: u32,
        aut: &A,
    ) -> Result<Vec<TermMeta>>
    where
        A::State: Clone,
    {
        use fst::{IntoStreamer, Streamer};
        let prefix = field_id.to_be_bytes();
        let wrapped = FieldPrefixedAutomaton {
            prefix: &prefix,
            aut,
        };
        let mut out = Vec::new();
        let mut cached_idx: Option<usize> = None;
        let mut cached: Option<Arc<TermBlockView>> = None;
        let mut cursor = 0usize;
        let mut stream = self.fst.search(wrapped).into_stream();
        while let Some((key, block_idx)) = stream.next() {
            let term = &key[prefix.len()..];
            let bidx = block_idx as usize;
            if cached_idx != Some(bidx) {
                let blk = self.terms_block(bidx)?;
                cursor = blk
                    .entries
                    .partition_point(|e| e.term.as_slice() < term);
                cached = Some(blk);
                cached_idx = Some(bidx);
            } else {
                let list = &cached.as_ref().expect("cached block").entries;
                while cursor < list.len() && list[cursor].term.as_slice() < term {
                    cursor += 1;
                }
            }
            let list = &cached.as_ref().expect("cached block").entries;
            if cursor < list.len() && list[cursor].term == term {
                out.push(list[cursor].meta);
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
            cache_block: usize::MAX,
            cache: Vec::new(),
            cache_pos: 0,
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

    /// P13：读取 term 块（reader 内 LRU 缓存；锁不跨 pread/解码，命中零 IO
    /// 零分配）。P14：命中只持读锁（并发查询可共享）。
    pub fn terms_block(&self, block_idx: usize) -> Result<Arc<TermBlockView>> {
        if let Some(v) = self.terms_cache.read().peek(block_idx) {
            return Ok(v);
        }
        let (field_id, entries) = self.terms.block(block_idx)?;
        let view = Arc::new(TermBlockView { field_id, entries });
        self.terms_cache.write().insert(block_idx, view.clone());
        Ok(view)
    }

    /// P6：读取 term 块原始字节到复用缓冲（零分配）。
    pub fn terms_read_block(&self, block_idx: usize, buf: &mut Vec<u8>) -> Result<()> {
        self.terms.read_block_bytes(block_idx, buf)
    }

    /// P6：term 块总数。
    pub fn terms_num_blocks(&self) -> usize {
        self.terms.num_blocks()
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
    last: Option<(usize, Arc<TermBlockView>, usize)>,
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
        if self.last.as_ref().map(|(i, _, _)| *i) != Some(block_idx) {
            let blk = seg.terms_block(block_idx)?;
            self.last = Some((block_idx, blk, 0));
        }
        let (_, blk, _) = self.last.as_ref().expect("cache filled");
        Ok(blk
            .entries
            .iter()
            .find(|e| e.term.as_slice() == term)
            .cloned())
    }

    /// P3 原型：返回 `TermMeta` 拷贝（零分配），块内用顺序游标（FST 流按 key
    /// 升序访问，同块内 term 单调递增 → 游标只需向前扫）。
    pub fn find_meta(
        &mut self,
        seg: &SegmentReader,
        block_idx: usize,
        term: &[u8],
    ) -> Result<Option<TermMeta>> {
        if self.last.as_ref().map(|(i, _, _)| *i) != Some(block_idx) {
            let blk = seg.terms_block(block_idx)?;
            self.last = Some((block_idx, blk, 0));
        }
        let (_, blk, cur) = self.last.as_mut().expect("cache filled");
        let list = &blk.entries;
        let mut i = *cur;
        while i < list.len() && list[i].term.as_slice() < term {
            i += 1;
        }
        *cur = i;
        Ok(if i < list.len() && list[i].term == term {
            Some(list[i].meta)
        } else {
            None
        })
    }
}

/// 字段 term 顺序迭代器。
pub struct TermIter<'r> {
    reader: &'r SegmentReader,
    prefix: Vec<u8>,
    stream: FstStreamAdapter<'r>,
    /// P10：当前块缓存（同块后续 FST key 按游标顺序取）。原实现每 key 都
    /// 整块解码 `terms.block`（pk/num/price 百万级 term → 海量重复解码+分配）。
    cache_block: usize,
    cache: Vec<TermEntry>,
    cache_pos: usize,
    done: bool,
}

impl std::fmt::Debug for TermIter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TermIter")
            .field("cache_block", &self.cache_block)
            .field("cache_pos", &self.cache_pos)
            .field("done", &self.done)
            .finish()
    }
}

impl TermIter<'_> {
    /// 下一个 term。
    pub fn next_entry(&mut self) -> Result<Option<TermEntry>> {
        loop {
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
            let term = &key[self.prefix.len()..];
            let bidx = block_idx as usize;
            if bidx != self.cache_block {
                let (_, entries) = self.reader.terms.block(bidx)?;
                self.cache = entries;
                self.cache_block = bidx;
                self.cache_pos = 0;
            }
            // FST key 序 == 块内 term 序：命中游标直接返回（避免块内线性查找）
            if let Some(e) = self.cache.get(self.cache_pos) {
                if e.term.as_slice() == term {
                    self.cache_pos += 1;
                    return Ok(Some(e.clone()));
                }
            }
            // 回退：块内查找（防御 FST 与块内容不一致的非顺序场景）
            if let Some(pos) = self.cache.iter().position(|e| e.term.as_slice() == term) {
                self.cache_pos = pos + 1;
                return Ok(Some(self.cache[pos].clone()));
            }
            // 未命中：跳过该 key（与旧语义一致）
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
