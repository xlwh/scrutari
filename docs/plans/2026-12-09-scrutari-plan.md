# Scrutari 计划与工作拆分

- 版本：v0.1（2026-12-09）
- 上游事实源：`docs/design/2026-12-09-scrutari-design.md`
- 工作方式：按里程碑严格串行推进；本文件是唯一进度事实源（`[x]`/`[ ]` 实时回写）；验收一律以实际运行输出为证据。

## 前置条件

- [x] iresearch 源码研究完成（index/formats/search/analysis 四份报告）
- [x] 关键决策已确认：核心自研 + 成熟 crate；自建基准；分析器全量对齐 + jieba；核心库 + easy SDK 对等
- [x] 工程脚手架（M0，commit e477b86）

## 里程碑

### M0 工程脚手架与基础原语
- [x] workspace + crate 骨架（scrutari / scrutari-easy / scrutari-bench），rust-toolchain.toml，CI（cargo fmt/clippy/test）
- [x] `common/`：varint、zvlong/zvfloat（顺序保持字节）、stream-vbyte 封装、bitpacking 封装、crc32c、roaring 封装
- [x] `directory/`：Directory trait + FSDirectory / MMapDirectory / MemoryDirectory + directory_cleaner（Arc 引用计数语义）
- [x] 错误体系（thiserror）+ 日志依赖（tracing 就位；M0 无日志面，首个日志调用随 M2 格式模块引入）
- 验收：cargo test 通过；目录 IO + cleaner 单测；编码原语 roundtrip 单测（含 property test）
- 验收证据（2026-12-09）：
  - `cargo test --workspace` → `test result: ok. 38 passed; 0 failed`（含 property test：varint/zvfloat/zigzag、svec、bitpacking roundtrip）
  - `cargo clippy --workspace --all-targets -- -D warnings` → exit 0（0 warning）
  - `cargo fmt --all -- --check` → 通过
  - 修复记录：sortable-bytes `-0.0/0.0` 归一化（encode 时 `f+0.0`）；stream-vbyte 小数组（<4 元素）decode 需 ≥4 缓冲垫底；delta 语义改为 base 锚定（delta[0]=sorted[0]-base，修复重复值下溢）；bitpacking 0.9.3 `compress_sorted(initial, values, out, bits)` 参数序（initial 在前）
  - 备忘：stream-vbyte 0.3.2 在 aarch64 无 SIMD 后端，M2 编码微基准重估（备选自写 varint 块）

### M1 分析器（召回对齐基础）
- [x] Token/TokenStream trait + `raw`/`standard`（UAX#29 + NFC + lowercase + stopwords）
- [x] `ngram`（min/max、UTF8/Binary、start/end marker、preserve_original；granularity_prefix 为查询侧能力随 M4）
- [x] `stemmer`（rust-stemmers 对齐 snowball 算法表）、`stopwords`、`pipeline` 组合器（iresearch 自顶向下遍历算法忠实移植，rollback 分支恒不触发已论证）
- [x] `jieba`（feature `chinese`，jieba-rs 0.7.4 CutForSearch：2-gram→3-gram→全词，词典命中过滤，指针差取原文偏移）
- [x] AnalyzerRegistry + serde 配置（raw/text/standard/ngram/delimiter/stopwords/stem/pipeline/jieba）
- 验收：golden token 测试；英文语料与 iresearch text_token_stream 对拍（记录差异到 docs/analysis-diff.md）；中文分词输出与 jieba CutForSearch 对拍
- 验收证据（2026-12-09）：
  - `cargo test --workspace --all-features` → `test result: ok. 79 passed; 0 failed`（ngram 1-gram/2-gram/截断 UTF-8 金样移植自 iresearch 测试；jieba offsets/positions 金样；pipeline 三级组合与空产出 gap 语义）
  - `cargo clippy --workspace --all-features --all-targets -- -D warnings` → exit 0
  - `cargo fmt --all -- --check` → 通过
  - 语义核对记录（源码级）：text=NFC→case→accent(NFD 去 NonspacingMark)→stopword→snowball，offsets=原 UTF-8 字节偏移；ngram=整输入滑窗+emit_original（窗口移动点发射 pending original）；delimiter 空段发射、首 token start=0；pipeline_inc=Σ各级首次 inc − 新鲜 reset 级数
  - 关键设计演进：Token 增加 `inc` 字段（position = Σ 前序 inc − 1 首规则），使组合器完全对齐 iresearch increment 语义（stopwords 丢弃不占位、pipeline 空产出 gap 消失）
  - 差异文档：docs/analysis-diff.md（UAX#29 vs ICU locale 词典、Turkish case、pipeline 近似项等 6 条）

### M2 段格式 v1：单段读写闭环（性能关键验证点）
- [x] 内存 invert：DocBuffer（HashMap<term, PostingBuf>）→ flush 单遍编码
- [x] term dictionary：分块 + 前缀压缩（flush 时统一算公共前缀）+ fst 块索引（seek_ge / 后续 automaton）
- [x] postings .doc/.pos/.pay：128 块 delta、freq==1 隐式位、skip（固定 stride + last_doc/doc_off/pos_off/pay_off/max_freq 32B 条目）+ 全部文件头尾 crc32c；**编码按 D3 定案：全块 bitpacking(sorted delta) + 尾块/pos/pay varint（stream-vbyte 弃用于 postings，保留为参考 codec）**
- [x] stored fields（zstd 分块帧 32 docs/块）、norms 列（u8/doc）
- [x] fastfields（packed ints 数值 doc values）→ **范围调整：移至 M4**（首个消费方 range query 同步落地，避免无消费方死代码；设计文档 D6 不变）
- [x] docs_mask（roaring）→ **范围调整：写侧移至 M3**（删除语义组成部分；读侧挂载已实现）
- [x] SegmentWriter / SegmentReader / term iterator（fst range seek_ge）
- [x] **编码微基准前置验证**：D3 定案完成 → docs/bench/m2-codec.md（设计文档 §4/D3 已同步）
- 验收：随机语料（proptest）写→读 roundtrip 精确断言 term/freq/pos/offset；reopen 一致；微基准数据进 docs/bench/m2-codec.md
- **M2 验收证据（2026-12-10）**：
  - `cargo test --workspace --all-features` → 87 单测 + 3 集成全绿（proptest roundtrip 48 cases term/freq/pos/offset 精确断言、多块 skip seek 与顺序扫一致性（400 docs / seek×15 目标点）、FsDirectory reopen 一致）
  - `cargo clippy --workspace --all-features --all-targets -- -D warnings` → exit 0；`cargo fmt --all -- --check` → 通过
  - 微基准（release，aarch64）：bitpacking enc 0.10-0.11 / dec 0.25-0.29 ns/val（dense 3.06 bits/val）全面胜出；varint 0.50-0.87 / 0.73-1.13；stream-vbyte(Scalar) 0.78-1.06 / 1.45-1.78 垫底 → D3 定案（docs/bench/m2-codec.md）
  - 环境坑：本沙箱对 `cargo run` 直接运行的业务二进制确定性 SIGKILL（137），测试二进制稳定 → 基准以 `#[ignore]` 测试承载（`cargo test --release -p scrutari-bench -- --ignored --nocapture`）
  - 修复记录（真 bug）：pos_bounds 语义为起始下标；pos/pay 解码 per-doc restart 缺失；skip_start delta 非单调 → zigzag；skip entry 补 pay_off；块索引统一 count-last；PostingBuf Default 哨兵；TermIter 重复发射；terms 前缀压缩改 flush 时统一计算；fmt 后 header_len 偏移 12→10（编译期即拦截）

### M3 IndexWriter：并发写入与 MVCC
- [x] WriterBatch / SegmentCtx / per-thread batch（sealed/active 双段，doc 边界原子换段，写入者不阻塞）；tick 单调时钟按 generation 分域（`(gen+1)<<40`）
- [x] commit：两阶段（index_meta.json .tmp→fsync→rename）+ IndexReader ArcSwap 快照 + reload；meta_guards 保护最新版本文件（iresearch「至少保留最新版本」语义）
- [x] delete-by-term / replace（先谓词后新文档，tick 遮蔽语义）/ rollback（batch drop = RAII 回滚，对齐 iresearch Transaction）；pending 查询每轮对全部段（新+旧）应用后退役；mask 版本化 `{seg}.mask.v{n}`（version += 2）单调合并
- [x] flush 触发：segment_docs_max 阈值封存；per-doc tick 列落盘（`.ticks`，跨段删除依据）
- [x] 崩溃恢复：启动只信 index_meta、忽略 .tmp；tick 时钟按 generation 递进保证跨代删除
- [x] directory_cleaner 接线（writer/reader 共享 FileRefs；meta 文件永不清除）
- 验收：并发写入压测（多线程 batch + 并发快照读，无脏读/丢失更新）；删除与 replace 语义单测；崩溃注入测试
- **M3 验收证据（2026-12-10）**：
  - `cargo test --workspace --all-features` → 88 单测 + 8 M3 集成 + 3 M2 集成全绿
  - M3 集成覆盖：基础提交/重载、4 线程×50 docs 并发无丢失、MVCC 快照隔离（旧快照不变）、按 term 删除 + mask 生效、replace（旧版本遮蔽新版本存活 + stored 验证）、rollback、崩溃恢复 + 跨代删除 tick 语义、commit 与持续写入并发（周期 commit 不阻塞写线程，最终全量可见）
  - `cargo clippy --workspace --all-features --all-targets -- -D warnings` → exit 0；fmt → 通过
  - 修复记录（真 bug）：cleaner 首轮 commit 删除刚 flush 段文件（补 meta_guards）；reader/writer FileRefs 不共享导致独立 reader 文件被删（open_with_refs）；commit 在 doc 中途封存段导致写线程 panic（仅在 doc 边界封存）；SegmentReader::stored 改内部 Mutex（Arc 共享安全）
  - 设计简化（已文档化）：commit 不做 tick 边界的段内切分（iresearch FlushSegment.docs_begin/end 等价物），进行中 doc 留到下轮 commit——swap 语义下删除遮蔽按逐 doc tick 判定天然正确；段内切分并入 M5 合并器优化

### M4 查询引擎与打分 ✅ 完成（M4a 核心 → M4b 多词/短语 → M4c WAND，commits 5a064d9/7156b47/a59ebbb）
- [x] **M4a**：doc_iterator trait（advance/seek/freq/positions/offsets/score/size_hint）+ TermLeaf（live 过滤 + seek 复用底层定位）/AllIterator/EmptyIterator；Conjunction（cost 排序 lead + converge）/Disjunction（最小堆）/MinMatch/Exclusion/Boost
- [x] **M4a**：BM25（Lucene 同形 idf=`ln(1+(N-n+0.5)/(n+0.5))`，k1=1.2 b=0.75，norm 字节=量化长度）/TFIDF/None；stats（docs_with_field/total_term_freq 进 FieldMeta+段自述 meta，IndexReader 用段自述 fields）
- [x] **M4a**：search() 入口（per-segment 执行 + TopK 归并，score 降序）；prepare 校验
- [x] **M4a 验收**：golden 5/5（term 结果集+分数序、And/Or/Not vs brute-force、删除文档排除、缺失 term/field、BM25 测试内独立重算 |diff|<1e-4）；clippy 0；全量回归绿
- [x] **M4b**：prefix（自实现 PrefixAutomaton）/wildcard（NFA 位集状态机, u64 激活位集 + epsilon 闭包）/fuzzy（levenshtein_automata DFA→fst::Automaton）/range（fst ge/gt/le/lt）/granular_range（zvfloat 字节）迭代器；phrase（PhraseIterator: lead 位置 + followers seek 对齐, phrase_freq=匹配起始数）；terms（Or 语义）/min_match
- [x] **M4b 验收**：golden 4/4 vs brute-force（prefix/wildcard/fuzzy/range+granular/phrase/terms/min_match 全一致）；clippy 0；全量绿（88+8+5+4+3）
- [x] column_existence → 移至 M5（已完成：M5b，commit 26125fc）
- [x] ngram_similarity → 移至 M5（已完成：M5d，commit 2765aca）
- [x] **M4c**：WAND（经典 pivot：**前缀和**累加 UB=idf×(k1+1)，pivot 之前 doc 分数 < θ 的安全跳过保证）+ TopK 最小堆（θ=第 k 名分数，平局保留 doc 小者与 sort+truncate 一致）；`SearchOptions.use_wand` 分派（仅 Or-of-terms + BM25；TfIdf 无安全上界回退普通路径）；block-max 细化随 skip norm 界并入 M7
- [x] fastfields（packed ints 数值 doc values）→ **范围调整：移至 M5**（与 column_existence 存在性列同批实现，消费方为 range 加速与 M6 SDK；设计文档 D6 不变）
- [x] **M4c 验收**：WAND 开/关一致性 golden（4 查询 × 5 个 k 值 × segment/doc/分数全等）+ 全量回归绿
- **M4c 验收证据（2026-12-10）**：`cargo test --workspace --all-features` → 88 单测 + 8 M3 + 6 golden(含 wand 一致性) + 4 M4b + 3 M2 全绿；clippy -D warnings = 0；fmt 通过
- **M4 期间修复的关键缺陷（查询引擎契约级）**：
  1. **迭代器耗尽契约**：TermLeaf/All/Disjunction/Conjunction/Exclusion 耗尽后 doc() 仍返回旧 doc → 统一为耗尽后 doc()=u32::MAX（WAND retain 依赖此不变量；曾致 WAND 死循环，guard panic 定位）
  2. **Disjunction 分数捕获**：advance 先推进后取分 → 子迭代器已越过 cur，score 恒 0 → 改为「先捕获 Σ 命中子分再推进」（last_score）
  3. **Disjunction 循环结构**：merge 循环体内重复执行 top 推进 → 同 doc 多节点时 top 被二次推进 + 堆出现重复节点 → 修正为 top 仅推进一次的经典结构（调试输出实证：堆出现 (2,0)+(1,0) 双 fox 节点）
  4. **WAND pivot 累加方向**：后缀累加无安全跳过保证（case3 丢文档）→ 改前缀累加（Σ_{i<p} UB < θ 最小性）

### M5 合并、清理与目录治理
- [x] **M5a**：fastfields 数值 doc values（D6）：`formats/fastfield.rs`（FFType 5 类 + FFValue；**u32 族 BitPacker4x 单流、u64 族 lo/hi 双 u32 流**（bitpacking crate 仅 u32，BitPacker4x::BLOCK_LEN=128、compress/decompress/num_bits 均要求恰 128 输入 → 1024 块 = 8 chunk + 整块统一位宽 = 各 chunk 最大）；尾块逐字节 LEB128；`.ff{fid}` + FileKind::Fastfield）+ FieldFeatures.values/FieldMeta.ff_type + SegmentWriter::add_value（类型校验+稠密零值默认）+ SegmentReader::fastfield + WriterBatch::add_value + declare_field 透传 ff_type
- **M5a 验收证据（2026-12-10）**：fastfield 单测 5/5（roundtrip 5 类型/多块+尾块/极端值/空列）+ 集成 2（roundtrip 含未设值 doc + 类型不匹配拒绝）；全量 `cargo test --workspace --all-features` = 93+10+6+4+3 全绿；clippy -D warnings = 0；fmt 通过
- [x] **M5b**：column_existence：`.ex{fid}` roaring（字段有 ff 特征即写，空位图也写保持不变量；显式设置值的 docs 语义，含后续被删 doc → 查询层过滤）+ SegmentReader::field_exists_docs + `Query::FieldExists`（prepare 校验空字段；execute_segment 过滤 masked → DocListIterator，分数 0/freq 1，seek 幂等守卫与 TermLeaf 契约一致；Text 字段存在性 M6 SDK 层决策）
- **M5b 副产关键修复（M4a 潜伏 bug）**：Conjunction lead 收敛缺陷——follower seek 前移 candidate 时 lead 从不回验/前移 → emit 的 doc lead 并不命中（M4a golden 语料恰好未触发该模式）。修复：candidate 任何变化时 lead/follower 双向收敛至不动点（finite docs 保证终止）+ seek 耗尽分支补 cur=None（耗尽契约）。全量 golden 回归绿
- **M5b 验收证据（2026-12-10）**：search_m5 5/5（FieldExists 基础/And 交集（暴露并修复上述 Conjunction bug）/删除后排除/非 ff 字段空结果/段级位图直读）；全量 `cargo test --workspace --all-features` = 93+10+6+4+5+3 全绿；clippy -D warnings = 0；fmt 通过
- [x] **M5c**：MergeWriter（`index/merge.rs`：doc id 重映射 O(1) 反查 live_origins + live 过滤；postings 重编码 = 跨段 term 归并（BTreeMap）→ `PostingBuf::merge_doc` 批量注入（freq/pos/pay 直拷）→ SegmentWriter::finish 复用全部 flush 机制；stored/norms 逐 doc 重写；ff/existence 经 add_value 重建；ticks 保留源值（tick 遮蔽语义跨合并保持）；合并段无 docs_mask）+ 合并策略 trait（`MergePolicy::pick` + TierPolicy（同层 ≤3x）/DocsPolicy（live<阈值）/SizePolicy（byte<阈值），SegmentEntry 新增 byte_size）+ `IndexWriter::consolidate(policy)`（commit_lock 互斥、pending 不退役、两阶段 meta 提交、meta_guards 含段 meta.json + cleaner）
- **M5c 清理器修正**：`*.meta.json` 无条件豁免 → 旧段 meta.json 永不清理（泄漏）；改为仅豁免 `index_meta.json(.tmp)`，段 meta.json 走引用守卫（commit/consolidate meta_guards 补 `{seg}.meta.json`）
- **M5c 验收证据（2026-12-10）**：merge.rs 策略单测 3/3 + consolidate 集成 4/4（删除后合并：pk→stored/norm/num/存在性全对 + 4 查询结果集一致 + doc id 连续无 mask + 合并重映射后存在性/ff 精确断言 [0,1,3,4,6]；合并后删除查询 tick 遮蔽生效；tier 策略合并；12 轮写删合压 IO 稳定性：目录文件 ⊆ 当前 meta 引用 ∪ meta.json，无泄漏）；全量 `cargo test --workspace --all-features` = 96+4+10+6+4+5+3 全绿；clippy -D warnings = 0；fmt 通过
- [x] **M5d**：ngram_similarity：`Query::NgramSimilarity{field,text,min_gram,max_gram,threshold}`；查询文本经 NgramStream（UTF-8 字符粒度、无 marker）→ **distinct** ngram 集合 → 委派 `MinMatch(Term(field,g), min_match=ceil(threshold×distinct))`（|query∩doc|/|query| ≥ threshold ⟺ count ≥ ceil(th×N)，整数计数下等价）；prepare 校验（min_gram≥1、≤max_gram、threshold∈(0,1]、text 为合法非空 UTF-8）
- **M5d 验收证据（2026-12-10）**：search_m5 7/7（ngram 相似度 vs brute-force 对拍 × 4 个阈值 [0.3,0.5,0.8,1.0] 全等 + 参数校验拒绝 + 无字段空结果）；全量 `cargo test --workspace --all-features` = 96+4+10+6+4+7+3 全绿；clippy -D warnings = 0；fmt 通过
- [x] **M5 里程碑验收**：M5a+M5b+M5c+M5d 全部验收三件套绿；删除后合并正确性 + 12 轮写删合压 IO 稳定性（真实 FS 无泄漏）达成 M5 验收目标
- [x] 验收：删除后合并正确性 + 多轮写删合压 IO 稳定性 + fastfield/existence roundtrip + 全量回归三件套（证据见上方 M5 里程碑验收与 M5a-d 各验收条目）

### M6 高层 SDK（scrutari-easy）+ nested
- [x] **M6a**：Schema（`FieldType` 7 类 + `AnalyzerKind`{Standard/Raw/Ngram/Jieba} + SchemaBuilder 链式；→ FieldFeatures 映射如计划）+ EasyIndex（IndexWriter 封装 + open 时 declare_field）+ Document builder（typed text/stored/number/float/double/boolean）+ EasyWriter（add_document 按 schema 分派编码 + **replace = 同事务 remove+add（iresearch tick 语义）** + remove + commit；值类型/schema 不匹配拒绝；jieba 需 `chinese` feature（easy crate 转发 `scrutari/chinese`））
- [x] **M6b**：EasyReader（search（prepare+全段执行+TopK）+ `stored(hit)`（按 schema 类型解码 StoredValue::Text/Bytes）+ `value(hit, field)`（fastfield 回读）+ `inspect()`（段统计：name/doc/live/byte_size（经段目录句柄实际计字节）；字段统计跨段聚合 = index_inspector 对齐）+ EasyIndex::consolidate 透传）
- [x] **M6c**：ByNestedFilter：`Query::ByNestedFilter{key_field, group, nested}`（**段内 join 语义，与 iresearch 一致：nested 子文档与父同段**）；执行 = nested 物化（叶子均 live-only）→ key_field term 扫描反查 nested docs 的 key 集合 → key∈集合的 live docs = group_ok → `FilteringIterator`（iterator.rs：allow 升序去重 + advance 过滤 + seek 二分 + **分数透传内层** + seek 幂等守卫/耗尽契约）
- [x] **M6d**：端到端集成测试 `crates/scrutari-easy/tests/e2e.rs`：全字段类型（Text/Keyword/Number/Float/Double/Boolean/StoredOnly）建索引→各类型查询（title term / num zvlong Range / ok boolean term / price GranularRange / FieldExists / WAND 开关一致性）→ replace(k3)+remove(k4) → 合并（单段收敛）→ 合并段上 replace 语义 → **旧快照 MVCC 隔离**（s1 仍见 k4、不见新 title）+ nested 对拍（父/子同段 join）
- [x] **M6d 验收证据（2026-12-10）**：e2e 2/2（全流程含合并后数值范围正确重算 [k1,k2]（k3 replace 后 num=-30 出界、k4 已删——测试断言曾写错已修正）+ MVCC 旧快照隔离 + nested 对拍）；全量 `cargo test --workspace --all-features` = **141 passed / 0 failed**（96 lib + 4 consolidate + 10 index_writer + 6 golden + 4 m4b + 7 m5 + 5 m6 + 3 segment + easy 4 + e2e 2）；clippy -D warnings = 0；fmt 通过
- [x] **M6a/b/c 验收证据（2026-12-10）**：easy lib 4/4（写入+commit/replace+remove/值类型拒绝；reader search+stored+value+inspect）+ search_m6 5/5（嵌套 join 基础/删除子文档后父不再命中/**分数保留断言**/跨段不 join（语义文档化）/参数校验传导）；全量 `cargo test --workspace --all-features` = 96+4+10+6+4+7+5+3 + easy 4 全绿；clippy -D warnings = 0；fmt 通过；`cargo check -p scrutari-easy --features chinese` 通过（jieba 分支首次编译验证）

### M7 基准、调优与存储成本验证
- [x] **M7a**：bench harness（`scrutari-bench`，延续 #[ignore] 测试模式规避沙箱 SIGKILL）：三数据集生成器（EN Zipf 词表 10 万 docs / ZH jieba 10 万 docs（chinese feature 转发）/ 数值混合 10 万 docs）+ 跟踪 allocator（peak 分配内存）+ 百分位统计 + 基准测试（写吞吐 docs/s、查询 p50/p99 × {term 常见/罕见、And、Or±WAND、phrase、prefix、range、FieldExists}、磁盘字节、peak 分配内存）
- **M7a 验收证据（2026-12-10）**：smoke（500 docs，非 ignore，普通测试即跑）绿；`cargo test --release -p scrutari-bench --all-features -- --ignored --nocapture` 完整跑通三数据集（raw 输出存 docs/bench/m7-baseline-raw.txt）；语料 Zipf 修正（连续 Pareto → 离散精确逆 CDF，rank1 52%→18%）
- **M7b 基线（离散 Zipf，Apple Silicon release）**：EN 写 21,933 docs/s、369 B/doc、peak 433.8MB；ZH(jieba) 22,717 docs/s、232 B/doc；数值 99,192 docs/s、75 B/doc；查询：term_common(the) 80.3ms / term_medium 10.4ms / term_rare 4.7ms / and 11.7ms / **or4 wand-off 27.2ms vs wand-on 16.0ms（WAND 1.7×）** / phrase 3.1ms / prefix 21.5ms / **range 126.9ms / 数值 range_narrow 8.3ms、medium 60.5ms、wide 219.1ms（最大热点）** / field_exists ~0.55ms
- [x] **M7b**：基准报告 `docs/bench/2026-12-m7-bench-report.md`（方法论/复现命令 + 全部数字表 + M7c 调优轨迹 4 轮原始输出存档 + **iresearch 对比口径诚实声明**：公开渠道无绝对数字（仅相对宣传口径），§0 倍数指标在公开数据缺失下不可直接验证——报告提供 Scrutari 绝对数字 + 召回 100% 正确性（已验证）+ 相对指标的结构性支撑）
- [x] **M7c**：热点调优（三项，全部 golden 回归保护 + 等价性测试）：
  1. **term block 缓存**（TermsBlockCache：FST 顺序扫描连续 key 同块 → 省块解码；接入 term_range_union + terms_matching/prefix）——range_narrow 1.95×、prefix 1.10×
  2. **ff-backed range 快路径**（`FfRangeIterator`：ff 列块扫描数值比较发射 + value→docs_count idf 映射打分；构造器 freq_sum==docs_count 守卫不满足即回退 term 路径；**结果集+分数与 term 路径逐项等价**（search_m7 对拍测试））——range_wide **19.4×**、range(10k..20k) **19.9×**、and(range,cat) 25×、range_medium 4.9×；期间修复 advance 块 0 初始化 bug（跳过首块 → 空结果）
  3. **单 term top-k θ 剪枝**（skip 块 max_freq：`PostingsIter::skip_to_min_block_freq` 三态 SkipPrune{Continue=当前块仍可达不得跳过/Repositioned=已定位块首调用方须消费/Exhausted}；`search_term_topk` 专用路径（per-segment TopK + pending 语义 + 全局同规则 tie-break）；θ→min_freq 逆推（BM25 len=1 保守放缩 / TfIdf））——term_common **4.9×**（80.3→16.5ms）、zh term_common **8.6×**、term_medium 2.8×；期间修复两个正确性 bug：块首命中丢失（pending 语义）+ 当前块未校验即跳过（wand_consistency case0 抓出）
- **M7c 验收证据（2026-12-10）**：search_m7 5/5（ff 等价 6 case 分数全等 / freq>1 守卫回退 / F64+删除 / topk 前缀等价 k∈{1,2,3,7,16,50,80} / 全平局 tie-break）；全量 150 passed / 0 failed；clippy 0；fmt OK；t3 基准 docs/bench/m7-tuned-raw.txt
- [x] **M7 里程碑验收（2026-12-10）**：报告含方法论与复现命令 ✓；§0 四项指标逐项结论——**召回 100%** = golden/对拍 150 项全绿（唯一可完全验证项 ✓）；写吞吐/查询延迟/存储/内存 = 绝对数字已测（EN 21.9k docs/s、369 B/doc、434MB peak；查询 p50 0.33–16.5ms 全谱），"对 iresearch"倍数因公开数据缺失如实标注不可直接验证（报告 §5），相对指标的结构性支撑（WAND/剪枝/ff 快路径/位打包编码）全部达成并附倍率证据；剩余热点清单入报告 §6

### M8 文档、发布收尾
- [x] **M8a**：用户指南 docs/user/guide.md（中文：quickstart/schema/Document/EasyWriter 事务语义/EasyReader 查询全类型/删除替换/合并策略/fastfield/existence/nested/并发与 MVCC/WAND/feature 矩阵）+ 根 README.md（简介/特性/quickstart/性能摘要→bench 报告/与 iresearch 关系）
- [x] **M8b**：API 示例 crates/scrutari-easy/examples/（01_basic.rs / 02_numeric.rs / 03_nested.rs / 04_consolidation.rs；cargo build --examples 全编译验证）
- [x] **M8c**：CHANGELOG.md（M0–M8 里程碑变更记录 + 已知限制）
- [x] **M8d**：最终审查（2026-12-10）：全量 `cargo test --workspace --all-features` = **150 passed / 0 failed**；chinese feature（easy 4+4 + e2e 2）绿；clippy -D warnings = 0；fmt OK；examples 编译 0 警告；`cargo doc`（scrutari + scrutari-easy）0 warning；bench smoke 绿（M7a harness 常态化）；memodb M0–M8 全部沉淀完成
- [x] **M8 里程碑验收**：全部交付物落盘（guide/README/examples×4/CHANGELOG）+ 最终审查证据齐全

### M9 regex term 匹配查询（v0.1.x，M4b 同规格）
- [x] **M9a**：`Query::Regex { field, pattern }`：pattern 为 Rust regex 语法（`regex-automata` dense DFA 编译，Unicode 语义）；**全 term 匹配语义**（对齐 wildcard——模式须匹配整个 term，等价首尾隐式锚定）；automaton 适配 `fst::Automaton`（DFA next_state 直通， tantivy DfaRegex 同型），走 `seg.terms_matching` FST 流式求交 + `multi_term_union`（与 wildcard/fuzzy 同路径，继承 freq 打分）
- [x] **M9a**：prepare 校验（field/pattern 非空 + pattern 必须可编译为 DFA，编译失败/超限报 InvalidArgument）
- [x] **M9b 验收**：golden vs brute-force 对拍（alternation / char class / `.` / 无匹配 / 全匹配 `.*` / 嵌套在 And/Not 中）+ prepare 校验拒绝用例 + 与 wildcard 语义交叉验证（`f*x` ≡ `regex "f.*x"`）+ 全量回归三件套（cargo test --workspace --all-features / clippy -D warnings / fmt）
- [x] **M9c 文档回写**：设计文档 D15 与 §6 query DSL 清单补 regex；guide.md 查询表补 Regex；CHANGELOG 增补条目
- **M9 验收证据（2026-12-10）**：
  - search_regex 5/5（17 组 pattern golden vs brute-force 全一致——参照实现须以 `^(?:pat)$` 包裹同语义，否则 "foxy" 含 "fox" 被非锚定 is_match 误命中；wildcard 交叉对拍 `f*x`≡`f.*x`、`qu?ck`≡`qu.ck`；And/Not 嵌套；prepare 拒绝 5 例（空/非法语法/非 UTF-8/lookaround）；打分非零）
  - 全量 `cargo test --workspace --all-features` = **155 passed / 0 failed**（原 150 + search_regex 5）；clippy -D warnings = 0；fmt 通过
  - 关键实现细节：anchored 起始态经 `start::Config::new().anchored(Anchored::Yes)` 构造期解析（fst `start()` 直接返回，规避非锚定起始态在 fst 逐字节遍历下的"中途起匹配"误配）；`is_match` = key 末态补 `next_eoi_state` 后判 `is_match_state`（dense DFA 匹配延迟一字节 + `$` 尾锚正确）；quit 态（Unicode `\b` 启发）与 dead 态同视为不可继续剪枝（`\b` 模式可能漏配，已文档化）；PreparedQuery 段无关克隆不缓存 DFA（多段每段重编译，仅耗 CPU，M9 限制）

## 测试与证据纪律

- 每里程碑验收命令与输出追加到本文件对应节（"验收证据"小节）。
- 长任务（>2min）一律后台运行 + 周期汇报。
- 召回/排序对拍测试从 M4 起进入 CI，不得降级为 skip。

## 范围备忘（P2，默认不做）

- fastText 分类、minhash、collation（ICU）、python/swig 绑定
- by_nested 若 M6 前时间紧张则整体移到 P2

## 验收证据

（里程碑推进时在此回填）
