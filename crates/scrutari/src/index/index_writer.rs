//! IndexWriter：并发批量写入 + MVCC 提交（对齐 iresearch IndexWriter 语义）。
//!
//! 并发模型（对齐设计文档 §5，D12）：
//! - `get_batch()` 返回线程独占的 [`WriterBatch`]；每个 batch 持有
//!   sealed（已封存待提交）+ active（当前写入）双 SegmentCtx。
//! - 全局 tick 单调时钟：按 generation 分域（`(gen+1) << 40` 起），
//!   文档 tick 在 `start_doc` 时分配；删除查询 tick 取分配时刻。
//! - `commit()`：串行锁内——封存边界时刻的 active（原子换段，写入者
//!   随后写入新 active，永不阻塞）；flush 全部 sealed 段；pending 查询
//!   对全部段（新 + 旧）应用后退役；两阶段写 index_meta；cleaner 清理。
//!
//! 删除语义：查询 Q(tick) 遮蔽所有 `doc.tick < Q.tick` 的匹配文档；
//! 同 batch 内 replace 需在写入替换文档**之前**调用 `remove`。
//! 本版本单写者（无跨进程 write.lock，M5 补）。

use crate::analysis::Token;
use crate::common::bitmap::mask_serialize;
use crate::common::bitmap::DocsMask;
use crate::directory::Directory;
use crate::error::{Result, ScrutariError};
use crate::formats::meta::{FieldMeta, SegmentMeta};
use crate::formats::{write_footer, write_header, FileKind};
use crate::index::index_meta::{read_index_meta, write_index_meta, IndexMeta, SegmentEntry};
use crate::index::merge::MergePolicy;
use crate::index::segment_writer::SegmentWriter;
use crate::index::FieldFeatures;
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

/// 写入器选项。
#[derive(Debug, Clone)]
pub struct IndexOptions {
    /// 单段文档数上限（达到即封存新段）。
    pub segment_docs_max: usize,
    /// 读路径 checksum 校验（writer 内部 reader 默认关闭以提速）。
    pub verify_checksums: bool,
    /// P8：提交后自动合并策略（None = 关闭，保持原语义）。
    pub auto_merge: Option<crate::index::merge::AutoMergePolicy>,
}

impl Default for IndexOptions {
    fn default() -> Self {
        IndexOptions {
            segment_docs_max: 100_000,
            verify_checksums: false,
            auto_merge: None,
        }
    }
}

/// 删除/替换谓词（M3：term 等值；M4 扩展为完整查询）。
#[derive(Debug, Clone)]
pub struct DeleteQuery {
    pub field: String,
    pub term: Vec<u8>,
    /// 发出时刻的 tick（遮蔽所有更早文档）。
    pub tick: u64,
}

/// 段上下文：内存 invert 缓冲 + per-doc tick。
#[derive(Debug)]
struct SegmentCtx {
    writer: SegmentWriter,
    /// doc_id → tick（0 起连续）。
    doc_ticks: Vec<u64>,
    /// 是否有 start_doc 未 end_doc 的进行中文档（commit 只在边界封存）。
    doc_open: bool,
}

impl SegmentCtx {
    fn new(fields: &[FieldMeta]) -> Self {
        let mut writer = SegmentWriter::new(String::new());
        for f in fields {
            let features = FieldFeatures {
                freq: true,
                pos: f.pos,
                offsets: f.offsets,
                norms: f.norms,
                values: f
                    .ff_type
                    .and_then(crate::formats::fastfield::FFType::from_u8),
            };
            // id 已由全局注册表固定；此处按全局 id 顺序注册
            writer
                .field_or_register(&f.name, features)
                .expect("field bind");
        }
        SegmentCtx {
            writer,
            doc_ticks: Vec::new(),
            doc_open: false,
        }
    }

    fn is_empty(&self) -> bool {
        self.writer.doc_count() == 0
    }

    /// 是否处于可封存边界（无进行中文档）。
    fn at_boundary(&self) -> bool {
        !self.doc_open
    }
}

/// batch 内部状态。
#[derive(Debug)]
struct BatchState {
    sealed: Vec<SegmentCtx>,
    active: SegmentCtx,
}

/// 写入器内部共享态。
#[derive(Debug)]
struct IndexWriterInner {
    dir: Box<dyn Directory>,
    options: IndexOptions,
    /// 全局 tick 时钟（按 generation 分域）。
    tick_counter: AtomicU64,
    commit_lock: Mutex<()>,
    /// pending 删除查询（每轮 commit 全量应用后退役）。
    pending_queries: Mutex<Vec<DeleteQuery>>,
    /// 活跃 batch 注册表（Weak）。
    batches: Mutex<Vec<Weak<Mutex<BatchState>>>>,
    /// 全局字段注册表。
    fields: RwLock<Vec<FieldMeta>>,
    fields_map: RwLock<HashMap<String, u32>>,
    /// 最近一次提交的 IndexMeta（恢复与增量构建基线）。
    last_meta: RwLock<IndexMeta>,
    /// 文件引用计数（cleaner；与 open_reader 共享）。
    refs: Arc<crate::directory::cleaner::FileRefs>,
    /// 当前已提交 meta 全部文件的守卫（iresearch 语义：最新版本文件永不清除）。
    meta_guards: Mutex<Vec<crate::directory::cleaner::FileGuard>>,
    /// 段名计数器（来自 last_meta.segment_counter）。
    seg_counter: AtomicU64,
    /// 提交代。
    generation: AtomicU64,
    /// P14：后台 auto-merge 线程句柄（最多 1 个在跑）。
    bg_merge: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for IndexWriterInner {
    fn drop(&mut self) {
        if let Some(h) = self.bg_merge.lock().take() {
            if h.thread().id() != std::thread::current().id() {
                let _ = h.join();
            }
        }
    }
}

/// 索引写入器（单实例）。
#[derive(Debug, Clone)]
pub struct IndexWriter {
    inner: Arc<IndexWriterInner>,
}

impl IndexWriter {
    /// 打开（或创建）索引；从 index_meta 恢复（忽略 .tmp）。
    pub fn open(dir: Box<dyn Directory>, options: IndexOptions) -> Result<Self> {
        let meta = read_index_meta(dir.as_ref())?;
        let tick_base = (meta.generation as u64 + 1) << 40;
        let fields = meta.fields.clone();
        let fields_map: HashMap<String, u32> =
            fields.iter().map(|f| (f.name.clone(), f.id)).collect();
        let generation = meta.generation;
        let seg_counter = meta.segment_counter;
        let writer = IndexWriter {
            inner: Arc::new(IndexWriterInner {
                dir,
                options,
                tick_counter: AtomicU64::new(tick_base),
                commit_lock: Mutex::new(()),
                pending_queries: Mutex::new(Vec::new()),
                batches: Mutex::new(Vec::new()),
                fields: RwLock::new(fields),
                fields_map: RwLock::new(fields_map),
                last_meta: RwLock::new(meta),
                refs: Arc::new(crate::directory::cleaner::FileRefs::new()),
                meta_guards: Mutex::new(Vec::new()),
                seg_counter: AtomicU64::new(seg_counter),
                generation: AtomicU64::new(generation),
                bg_merge: Mutex::new(None),
            }),
        };
        Ok(writer)
    }

    /// 全局字段声明（幂等；特征不一致报错）。
    pub fn declare_field(&self, name: &str, features: FieldFeatures) -> Result<u32> {
        let mut map = self.inner.fields_map.write();
        if let Some(&id) = map.get(name) {
            let have = self.inner.fields.read()[id as usize].clone();
            // freq 不持久化（postings 恒带 freq，语义位不落盘），reopen 比对
            // 以请求侧为准；pos/offsets/norms/ff_type 才是持久化特征。
            // 此前硬编码 freq=true 导致 freq=false 字段（Number 等）reopen
            // 必然 mismatch（M-compare 多进程 reopen 路径首次暴露）。
            let have_f = FieldFeatures {
                freq: features.freq,
                pos: have.pos,
                offsets: have.offsets,
                norms: have.norms,
                values: have
                    .ff_type
                    .and_then(crate::formats::fastfield::FFType::from_u8),
            };
            if have_f != features {
                return Err(ScrutariError::InvalidArgument(format!(
                    "field '{name}' features mismatch"
                )));
            }
            return Ok(id);
        }
        let id = map.len() as u32;
        map.insert(name.to_string(), id);
        self.inner.fields.write().push(FieldMeta {
            ff_type: features.values.map(|t| t.as_u8()),
            ..FieldMeta::new(id, name, features.pos, features.offsets, features.norms)
        });
        Ok(id)
    }

    /// 当前字段注册表快照。
    pub fn fields(&self) -> Vec<FieldMeta> {
        self.inner.fields.read().clone()
    }

    /// 创建写入 batch（线程独占）。
    pub fn get_batch(&self) -> WriterBatch {
        let state = Arc::new(Mutex::new(BatchState {
            sealed: Vec::new(),
            active: SegmentCtx::new(&self.inner.fields.read()),
        }));
        self.inner.batches.lock().push(Arc::downgrade(&state));
        WriterBatch {
            state,
            writer: Arc::clone(&self.inner),
        }
    }

    /// 打开一个指向当前已提交状态的 reader。
    ///
    /// reader 与 writer 共享文件引用计数（其快照存续期间引用的文件不会被 cleaner 删除）。
    pub fn open_reader(&self) -> Result<crate::index::index_reader::IndexReader> {
        crate::index::index_reader::IndexReader::open_with_refs(
            self.inner.dir.clone_box(),
            Arc::clone(&self.inner.refs),
        )
    }

    /// 最近提交的 IndexMeta（诊断用）。
    pub fn index_meta(&self) -> IndexMeta {
        self.inner.last_meta.read().clone()
    }

    /// 提交：返回新 generation。
    ///
    /// 边界 = 提交开始时的 tick；各 batch 的 active 在边界时刻原子换段，
    /// 之后写入的文档进入新 active（下一轮提交）。
    pub fn commit(&self) -> Result<u64> {
        let inner = &self.inner;
        let _commit = inner.commit_lock.lock();
        // 注：无需显式 tick 边界——swap 语义下，"哪个 doc 属于本次提交"由
        // 封存动作决定；删除遮蔽按 doc.tick < query.tick 逐 doc 判定，天然正确。
        let fields = inner.fields.read().clone();

        // 1. 封存 + 收集（batch 锁持有时间 = 一次 swap；仅 doc 边界可封存）
        let mut sealed: Vec<SegmentCtx> = Vec::new();
        {
            let mut batches = inner.batches.lock();
            batches.retain(|w| w.strong_count() > 0);
            for weak in batches.iter() {
                let Some(b) = weak.upgrade() else { continue };
                let mut st = b.lock();
                if !st.active.is_empty() && st.active.at_boundary() {
                    let fresh = SegmentCtx::new(&fields);
                    sealed.push(std::mem::replace(&mut st.active, fresh));
                }
                sealed.append(&mut st.sealed);
            }
        }

        // 2. pending 查询快照
        let pending = inner.pending_queries.lock().clone();

        // 3. flush sealed 段（内存态直接应用查询 → docs_mask）
        let mut new_entries: Vec<SegmentEntry> = Vec::new();
        for ctx in sealed {
            let entry = self.flush_segment_ctx(ctx, &pending, &fields)?;
            new_entries.push(entry);
        }

        // 4. 对旧段应用 pending 查询（mask 单调合并；变更则 version += 2 重写）
        let mut old_entries = inner.last_meta.read().segments.clone();
        if !pending.is_empty() {
            for entry in &mut old_entries {
                self.apply_queries_to_segment(entry, &pending, &fields)?;
            }
        }

        // 5. 组装并两阶段提交 IndexMeta
        let generation = inner.generation.load(Ordering::Relaxed) + 1;
        let meta = IndexMeta {
            generation,
            segment_counter: inner.seg_counter.load(Ordering::Relaxed),
            fields,
            segments: [old_entries, new_entries].concat(),
        };
        write_index_meta(inner.dir.as_ref(), &meta)?;
        *inner.last_meta.write() = meta;
        inner.generation.store(generation, Ordering::Relaxed);

        // 5.5 保护最新已提交版本的全部文件（iresearch 语义：至少保留最新版本）；
        //     旧守卫释放后，未被任何 reader/新 meta 引用的文件可被 cleaner 删除
        {
            let mut guards = inner.meta_guards.lock();
            guards.clear();
            let cleaner = crate::directory::cleaner::DirectoryCleaner::new(Arc::clone(&inner.refs));
            for seg in &inner.last_meta.read().segments {
                for f in &seg.files {
                    guards.push(cleaner.guard(f.clone()));
                }
                // 段级 meta.json 同样受保护（旧段 meta.json 随旧段清理）
                guards.push(cleaner.guard(format!("{}.meta.json", seg.name)));
            }
        }

        // 6. 退役 pending 查询（未来文档 tick 必然 > 所有已应用查询 tick）
        inner.pending_queries.lock().clear();

        // 7. 清理无引用文件（活跃 reader 的 FileGuard 保护其文件）
        let cleaner = crate::directory::cleaner::DirectoryCleaner::new(Arc::clone(&inner.refs));
        cleaner.clean(inner.dir.as_ref())?;

        // 8. P8：自动段合并（若配置）：超过段数阈值 → 合并最小批段
        //    （与手动 consolidate 同一路径；每轮段数至少 -1，循环至阈值内）
        if let Some(policy) = inner.options.auto_merge.clone() {
            if policy.background {
                // P14：后台异步合并（不阻塞 commit 返回；不改变本次 generation）
                self.spawn_bg_merge(policy);
            } else {
                let mut merged_gen = None;
                while let Some(gen2) = self.consolidate_locked(&policy)? {
                    merged_gen = Some(gen2);
                }
                if let Some(gen2) = merged_gen {
                    return Ok(gen2);
                }
            }
        }

        Ok(generation)
    }

    /// P14：触发后台合并线程（已有任务未结束则跳过；最多 1 个在跑）。
    fn spawn_bg_merge(&self, policy: crate::index::merge::AutoMergePolicy) {
        let mut slot = self.inner.bg_merge.lock();
        if let Some(h) = slot.as_ref() {
            if !h.is_finished() {
                return;
            }
        }
        if let Some(old) = slot.take() {
            let _ = old.join();
        }
        let inner = Arc::clone(&self.inner);
        *slot = Some(std::thread::spawn(move || {
            let w = IndexWriter { inner };
            loop {
                match w.bg_merge_once(&policy) {
                    Ok(true) => continue,
                    Ok(false) => break,
                    // 后台合并失败不打断写侧（下次 commit 再触发）
                    Err(_e) => break,
                }
            }
        }));
    }

    /// P14：等待后台 auto-merge 完成（同步点；无后台任务立即返回）。
    pub fn wait_background_merge(&self) {
        loop {
            let h = self.inner.bg_merge.lock().take();
            match h {
                Some(h) => {
                    let _ = h.join();
                }
                None => break,
            }
        }
    }

    /// P14：后台合并一轮。
    ///
    /// 合并（源段读取 + merge_segments 写新段）在 commit_lock 之外执行，
    /// 不阻塞写提交；安装阶段重新加锁并校验选中段 version 未被并发 commit
    /// 修改，冲突则丢弃新段文件（cleaner 清理），下一轮 commit 再触发。
    /// 合并期间持源段文件守卫，防止并发 commit 的 cleaner 删除旧版本文件。
    fn bg_merge_once(&self, policy: &crate::index::merge::AutoMergePolicy) -> Result<bool> {
        use crate::directory::cleaner::DirectoryCleaner;
        let inner = &self.inner;
        // 1) 锁内选段快照 + 建文件守卫
        let (picked, current, fields, guards) = {
            let _g = inner.commit_lock.lock();
            let current = inner.last_meta.read().clone();
            let picked = policy.pick(&current.segments);
            if picked.len() < 2 {
                return Ok(false);
            }
            let fields = inner.fields.read().clone();
            let cleaner = DirectoryCleaner::new(Arc::clone(&inner.refs));
            let mut guards = Vec::new();
            for name in &picked {
                if let Some(entry) = current.segments.iter().find(|s| &s.name == name) {
                    for f in &entry.files {
                        guards.push(cleaner.guard(f.clone()));
                    }
                    guards.push(cleaner.guard(format!("{}.meta.json", entry.name)));
                }
            }
            (picked, current, fields, guards)
        };
        // 2) 无锁合并（源段 reader 打开 + merge_segments 写新段文件）
        let mut sources = Vec::with_capacity(picked.len());
        for name in &picked {
            let entry = current
                .segments
                .iter()
                .find(|s| &s.name == name)
                .ok_or_else(|| ScrutariError::corrupted_msg("bg merge: picked missing"))?;
            let smeta = crate::formats::meta::SegmentMeta {
                name: entry.name.clone(),
                doc_count: entry.doc_count,
                live_doc_count: entry.live_doc_count,
                version: entry.version,
                files: entry.files.clone(),
                fields: fields.clone(),
            };
            sources.push(crate::index::segment_reader::SegmentReader::open(
                inner.dir.as_ref(),
                smeta,
                inner.options.verify_checksums,
            )?);
        }
        let name = self.next_seg_name();
        let (mut entry, _doc_ticks) =
            crate::index::merge::merge_segments(inner.dir.as_ref(), &name, &fields, &sources)?;
        entry.byte_size = crate::index::merge::segment_byte_size(inner.dir.as_ref(), &name)?;
        // 源段文件不再读取，释放守卫（安装清理旧段时不再被误保护）
        drop(guards);
        // 3) 锁内校验 + 安装
        let installed = {
            let _g = inner.commit_lock.lock();
            let latest = inner.last_meta.read().clone();
            let unchanged = picked.iter().all(|pn| {
                let old = current.segments.iter().find(|s| &s.name == pn);
                let now = latest.segments.iter().find(|s| &s.name == pn);
                match (old, now) {
                    (Some(a), Some(b)) => a.version == b.version && a.doc_count == b.doc_count,
                    _ => false,
                }
            });
            if !unchanged {
                // 并发变更：丢弃新段（cleaner 清理未引用文件）
                let cleaner = DirectoryCleaner::new(Arc::clone(&inner.refs));
                let _ = cleaner.clean(inner.dir.as_ref());
                false
            } else {
                let mut segments: Vec<SegmentEntry> = latest
                    .segments
                    .iter()
                    .filter(|s| !picked.contains(&s.name))
                    .cloned()
                    .collect();
                segments.push(entry);
                let generation = inner.generation.load(Ordering::Relaxed) + 1;
                let meta = IndexMeta {
                    generation,
                    segment_counter: inner.seg_counter.load(Ordering::Relaxed),
                    fields: fields.clone(),
                    segments,
                };
                write_index_meta(inner.dir.as_ref(), &meta)?;
                *inner.last_meta.write() = meta;
                inner.generation.store(generation, Ordering::Relaxed);
                {
                    let mut gs = inner.meta_guards.lock();
                    gs.clear();
                    let cleaner = DirectoryCleaner::new(Arc::clone(&inner.refs));
                    for seg in &inner.last_meta.read().segments {
                        for f in &seg.files {
                            gs.push(cleaner.guard(f.clone()));
                        }
                        gs.push(cleaner.guard(format!("{}.meta.json", seg.name)));
                    }
                }
                let cleaner = DirectoryCleaner::new(Arc::clone(&inner.refs));
                cleaner.clean(inner.dir.as_ref())?;
                true
            }
        };
        Ok(installed)
    }

    /// 下一个段名。
    fn next_seg_name(&self) -> String {
        let n = self.inner.seg_counter.fetch_add(1, Ordering::Relaxed);
        format!("seg_{n:06}")
    }

    /// 合并段（consolidation，D13）：policy 选取待合并段 → merge_segments
    /// 重建（doc id 重映射 + live 过滤 + stored/norms/ff/存在性/ticks 重写）
    /// → 两阶段 meta 提交 → meta_guards 刷新 + cleaner 清理旧文件。
    ///
    /// 与 commit 互斥（commit_lock）；pending 删除查询不受影响（下次 commit
    /// 对合并后的段照常应用——段保留源 doc tick）。返回 Some(新 generation)；
    /// policy 选取不足 2 段 → None（无操作）。
    pub fn consolidate(
        &self,
        policy: &dyn crate::index::merge::MergePolicy,
    ) -> Result<Option<u64>> {
        let _commit = self.inner.commit_lock.lock();
        self.consolidate_locked(policy)
    }

    /// 合并段（调用方已持有 commit_lock）。
    fn consolidate_locked(
        &self,
        policy: &dyn crate::index::merge::MergePolicy,
    ) -> Result<Option<u64>> {
        let inner = &self.inner;
        let fields = inner.fields.read().clone();
        let current = inner.last_meta.read().clone();

        let picked = policy.pick(&current.segments);
        if picked.len() < 2 {
            return Ok(None);
        }

        // 源段 reader（verify 语义与 writer 内部一致）
        let mut sources = Vec::with_capacity(picked.len());
        for name in &picked {
            let entry = current
                .segments
                .iter()
                .find(|s| &s.name == name)
                .ok_or_else(|| ScrutariError::corrupted_msg("consolidate: picked missing"))?;
            let smeta = crate::formats::meta::SegmentMeta {
                name: entry.name.clone(),
                doc_count: entry.doc_count,
                live_doc_count: entry.live_doc_count,
                version: entry.version,
                files: entry.files.clone(),
                fields: fields.clone(),
            };
            sources.push(crate::index::segment_reader::SegmentReader::open(
                inner.dir.as_ref(),
                smeta,
                inner.options.verify_checksums,
            )?);
        }

        // 合并 → 新段
        let name = self.next_seg_name();
        let (mut entry, _doc_ticks) =
            crate::index::merge::merge_segments(inner.dir.as_ref(), &name, &fields, &sources)?;
        entry.byte_size = crate::index::merge::segment_byte_size(inner.dir.as_ref(), &name)?;

        // 新 segments = 未选中 + merged（保持原顺序，merged 追加）
        let mut segments: Vec<SegmentEntry> = current
            .segments
            .iter()
            .filter(|s| !picked.contains(&s.name))
            .cloned()
            .collect();
        segments.push(entry);

        // 两阶段提交
        let generation = inner.generation.load(Ordering::Relaxed) + 1;
        let meta = IndexMeta {
            generation,
            segment_counter: inner.seg_counter.load(Ordering::Relaxed),
            fields,
            segments,
        };
        write_index_meta(inner.dir.as_ref(), &meta)?;
        *inner.last_meta.write() = meta;
        inner.generation.store(generation, Ordering::Relaxed);

        // meta_guards 刷新 + cleaner（与 commit 相同语义）
        {
            let mut guards = inner.meta_guards.lock();
            guards.clear();
            let cleaner = crate::directory::cleaner::DirectoryCleaner::new(Arc::clone(&inner.refs));
            for seg in &inner.last_meta.read().segments {
                for f in &seg.files {
                    guards.push(cleaner.guard(f.clone()));
                }
                // 段级 meta.json 同样受保护（旧段 meta.json 随旧段清理）
                guards.push(cleaner.guard(format!("{}.meta.json", seg.name)));
            }
        }
        let cleaner = crate::directory::cleaner::DirectoryCleaner::new(Arc::clone(&inner.refs));
        cleaner.clean(inner.dir.as_ref())?;

        Ok(Some(generation))
    }

    /// flush 一个内存段上下文：应用查询 → SegmentWriter::finish → ticks/mask/meta。
    fn flush_segment_ctx(
        &self,
        mut ctx: SegmentCtx,
        pending: &[DeleteQuery],
        fields: &[FieldMeta],
    ) -> Result<SegmentEntry> {
        let name = self.next_seg_name();
        ctx.writer.rename_segment(&name);

        // 内存态 mask：doc.tick < q.tick 且 term 命中
        let mut mask = DocsMask::new();
        for q in pending {
            let Some(fid) = fields.iter().find(|f| f.name == q.field).map(|f| f.id) else {
                continue;
            };
            // 借用拆分：先取命中 docs
            let hits: Option<Vec<u32>> = ctx.writer.field_buffer_docs(fid, &q.term);
            if let Some(docs) = hits {
                for doc in docs {
                    if ctx.doc_ticks[doc as usize] < q.tick {
                        mask.insert(doc);
                    }
                }
            }
        }
        let doc_count = ctx.writer.doc_count();
        let mut meta = ctx.writer.finish(self.inner.dir.as_ref())?;

        // ticks 列
        let ticks_name = format!("{name}.ticks");
        let mut out = Vec::with_capacity(24 + ctx.doc_ticks.len() * 8);
        write_header(&mut out, FileKind::Ticks, b"");
        let body_off = out.len();
        for t in &ctx.doc_ticks {
            out.extend_from_slice(&t.to_le_bytes());
        }
        write_footer(&mut out, body_off);
        crate::formats::write_bytes(self.inner.dir.as_ref(), Path::new(&ticks_name), &out)?;
        meta.files.push(ticks_name);

        // mask 文件（版本化命名：{seg}.mask.v{version}）
        let live = doc_count - mask.len() as u32;
        if !mask.is_empty() {
            let mask_name = format!("{name}.mask.v{}", meta.version);
            crate::formats::write_bytes(
                self.inner.dir.as_ref(),
                Path::new(&mask_name),
                &mask_serialize(&mask),
            )?;
            meta.files.push(mask_name);
        }
        meta.live_doc_count = live;
        // 回写段 meta json（files/live 更新后）
        let json = meta.to_json()?;
        crate::formats::write_bytes(
            self.inner.dir.as_ref(),
            Path::new(&format!("{name}.meta.json")),
            &json,
        )?;

        let byte_size = crate::index::merge::segment_byte_size(self.inner.dir.as_ref(), &name)?;
        Ok(SegmentEntry {
            name,
            live_doc_count: live,
            version: meta.version,
            files: meta.files,
            doc_count,
            byte_size,
        })
    }

    /// 对已提交段应用 pending 查询：mask 单调合并；变更则重写（version += 2）。
    fn apply_queries_to_segment(
        &self,
        entry: &mut SegmentEntry,
        pending: &[DeleteQuery],
        fields: &[FieldMeta],
    ) -> Result<()> {
        // 合成 SegmentMeta 打开旧段
        let smeta = SegmentMeta {
            name: entry.name.clone(),
            doc_count: entry.doc_count,
            live_doc_count: entry.live_doc_count,
            version: entry.version,
            files: entry.files.clone(),
            fields: fields.to_vec(),
        };
        let reader = crate::index::segment_reader::SegmentReader::open(
            self.inner.dir.as_ref(),
            smeta,
            self.inner.options.verify_checksums,
        )?;
        let mut new_mask = reader.docs_mask().cloned().unwrap_or_default();
        let before = new_mask.len();
        for q in pending {
            let Some(fid) = fields.iter().find(|f| f.name == q.field).map(|f| f.id) else {
                continue;
            };
            let Some(meta) = reader.term_info(fid, &q.term)? else {
                continue;
            };
            let mut it = reader.postings(fid, &meta)?;
            while let Some((doc, _)) = it.advance() {
                // 已被旧 mask 遮蔽的跳过；tick 判定
                if new_mask.contains(doc) {
                    continue;
                }
                if let Ok(Some(t)) = reader.tick(doc) {
                    if t < q.tick {
                        new_mask.insert(doc);
                    }
                }
            }
        }
        if new_mask.len() == before {
            return Ok(());
        }
        let new_version = entry.version + 2;
        let mask_name = format!("{}.mask.v{new_version}", entry.name);
        crate::formats::write_bytes(
            self.inner.dir.as_ref(),
            Path::new(&mask_name),
            &mask_serialize(&new_mask),
        )?;
        // files：移除旧 mask，加入新 mask
        entry.files.retain(|f| !f.contains(".mask.v"));
        entry.files.push(mask_name);
        entry.version = new_version;
        entry.live_doc_count = entry.doc_count - new_mask.len() as u32;
        // 回写段 meta json（供单独打开段的工具使用；index 读取走 IndexMeta）
        let smeta = SegmentMeta {
            name: entry.name.clone(),
            doc_count: entry.doc_count,
            live_doc_count: entry.live_doc_count,
            version: entry.version,
            files: entry.files.clone(),
            fields: fields.to_vec(),
        };
        let json = smeta.to_json()?;
        crate::formats::write_bytes(
            self.inner.dir.as_ref(),
            Path::new(&format!("{}.meta.json", entry.name)),
            &json,
        )?;
        Ok(())
    }
}

/// 线程独占写入 batch。
#[derive(Debug, Clone)]
pub struct WriterBatch {
    state: Arc<Mutex<BatchState>>,
    writer: Arc<IndexWriterInner>,
}

impl WriterBatch {
    /// 声明字段（幂等；委托 writer 全局注册表）。
    pub fn declare_field(&self, name: &str, features: FieldFeatures) -> Result<u32> {
        // 通过一个轻量 writer 句柄声明：直接访问 inner
        let mut map = self.writer.fields_map.write();
        if let Some(&id) = map.get(name) {
            return Ok(id);
        }
        let id = map.len() as u32;
        map.insert(name.to_string(), id);
        self.writer.fields.write().push(FieldMeta {
            ff_type: features.values.map(|t| t.as_u8()),
            ..FieldMeta::new(id, name, features.pos, features.offsets, features.norms)
        });
        Ok(id)
    }

    /// 开始一个新文档（分配 tick）。
    pub fn start_doc(&mut self) {
        let tick = self.writer.tick_counter.fetch_add(1, Ordering::Relaxed);
        let mut st = self.state.lock();
        st.active.doc_open = true;
        st.active.writer.start_doc();
        st.active.doc_ticks.push(tick);
    }

    /// 结束当前文档；达到段阈值时封存。
    pub fn end_doc(&mut self) {
        let mut st = self.state.lock();
        st.active.doc_open = false;
        st.active.writer.end_doc();
        if st.active.writer.doc_count() as usize >= self.writer.options.segment_docs_max {
            let fresh = SegmentCtx::new(&self.writer.fields.read());
            let sealed = std::mem::replace(&mut st.active, fresh);
            st.sealed.push(sealed);
        }
    }

    /// 为当前 doc 追加 token（字段须已声明；延迟声明的字段在段内自动对齐）。
    pub fn add_tokens(&mut self, field: &str, tokens: &[Token]) -> Result<()> {
        let fid = self
            .writer
            .fields_map
            .read()
            .get(field)
            .copied()
            .ok_or_else(|| ScrutariError::InvalidArgument(format!("undeclared field '{field}'")))?;
        let mut st = self.state.lock();
        st.active.writer.ensure_fields(&self.writer.fields.read());
        st.active.writer.add_tokens(fid, tokens);
        Ok(())
    }

    /// 设置当前 doc 的 norm。
    pub fn set_norm(&mut self, field: &str, value: u8) -> Result<()> {
        let fid = self
            .writer
            .fields_map
            .read()
            .get(field)
            .copied()
            .ok_or_else(|| ScrutariError::InvalidArgument(format!("undeclared field '{field}'")))?;
        let mut st = self.state.lock();
        st.active.writer.ensure_fields(&self.writer.fields.read());
        st.active.writer.set_norm(fid, value)
    }

    /// 为当前 doc 设置 fastfield 数值（字段须声明 values 特征且类型一致）。
    pub fn add_value(
        &mut self,
        field: &str,
        value: crate::formats::fastfield::FFValue,
    ) -> Result<()> {
        let fid = self
            .writer
            .fields_map
            .read()
            .get(field)
            .copied()
            .ok_or_else(|| ScrutariError::InvalidArgument(format!("undeclared field '{field}'")))?;
        let mut st = self.state.lock();
        st.active.writer.ensure_fields(&self.writer.fields.read());
        st.active.writer.add_value(fid, value)
    }

    /// 为当前 doc 追加 stored 字段值。
    pub fn add_stored(&mut self, field: &str, value: &[u8]) -> Result<()> {
        let fid = self
            .writer
            .fields_map
            .read()
            .get(field)
            .copied()
            .ok_or_else(|| ScrutariError::InvalidArgument(format!("undeclared field '{field}'")))?;
        let mut st = self.state.lock();
        st.active.writer.ensure_fields(&self.writer.fields.read());
        st.active.writer.add_stored(fid as u16, value);
        Ok(())
    }

    /// 发出删除/替换谓词：遮蔽所有 tick 更早的匹配文档。
    ///
    /// replace 用法：先 `remove(pk)`，再写入替换文档（其 tick 更晚，不被遮蔽）。
    pub fn remove(&mut self, field: &str, term: &[u8]) {
        let tick = self.writer.tick_counter.fetch_add(1, Ordering::Relaxed);
        self.writer.pending_queries.lock().push(DeleteQuery {
            field: field.to_string(),
            term: term.to_vec(),
            tick,
        });
    }

    /// 本 batch 已写入但未提交的文档数（诊断用）。
    pub fn buffered_docs(&self) -> u32 {
        let st = self.state.lock();
        st.active.writer.doc_count() + st.sealed.iter().map(|s| s.writer.doc_count()).sum::<u32>()
    }

    /// 丢弃本 batch 全部未提交内容。
    pub fn rollback(self) {
        // Arc 释放后 writer 注册表的 Weak 失效，commit 不再收集
    }
}
