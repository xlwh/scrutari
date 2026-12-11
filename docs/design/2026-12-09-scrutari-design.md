# Scrutari 详细设计文档

- 版本：v0.1（2026-12-09）
- 定位：用 Rust 实现一个与 iresearch（v1.3，ArangoDB 内嵌全文索引引擎）**功能与能力对等**、但在**读写性能、召回质量、存储成本、资源开销**四个维度全面超越的全文索引库。
- 事实源：本文档是 Scrutari 设计的唯一事实源；实现偏差必须回写本文。
- 对标源码：`/Users/zhb/workspace/iresearch`（core/ 为核心引擎，extension/easy 为高层 SDK）。

---

## 0. 目标与量化验收指标

| 维度 | 指标（相对 iresearch，同数据集同口径） | 验收方式 |
|---|---|---|
| 写入吞吐 | ≥ 2× iresearch（docs/s，含索引构建落盘） | benches：英文 wiki 片段 + 中文语料 + 数值混合，iresearch 用 microbench/公开口径对齐 |
| 查询延迟 | p50 ≥ 2×，p99 ≥ 1.5× | 同上，term/phrase/range/boolean 多查询型 |
| 存储成本 | ≤ 70% iresearch 段落盘体积 | 同数据集 segment 文件字节数对比 |
| 常驻内存 | ≤ 50% iresearch（同并发写入场景） | peak RSS 对比 |
| 召回率/排序 | 与 brute-force 全扫描结果 100% 一致；BM25 语义与 iresearch 对齐 | golden 测试：每类查询对 brute force |
| 并发正确性 | 多线程写 + 读快照 MVCC 无脏读/丢失更新；commit 崩溃后可恢复 | 并发压测 + 崩溃注入测试 |

## 1. iresearch 实现原理摘要（重写依据）

以下为对 iresearch 源码的深入研究结论，是本设计"逐项对照改进"的基础。

### 1.1 总体架构
- 索引 = 多个不可变 segment + index_meta（版本/revision 语义，旧版本从不修改，更新=新版本）。
- segment 组成：segment_meta、field meta、term dictionary、postings、docs_mask（删除）、columnstore（stored fields + doc values + norms）。
- 读/写通过 plugin-based format 解耦，读写并存靠 MVCC（reader 引用计数 + directory_cleaner）。

### 1.2 写路径（core/index/index_writer.cpp）
- `IndexWriter` 单实例 + write.lock；`GetBatch()` 返回 per-thread `Transaction`，事务持有 `SegmentContext`（一个 segment_writer + 引用计数字典 + flush 版本链 + per-doc tick）。
- tick 全局单调（原子 fetch_add），commit 按 tick 边界对同一段做**部分提交**（支持事务穿插）。
- FlushContext 池固定 2 个 round-robin + intrusive freelist 复用段；commit 两阶段（PrepareFlush 0-4 → ApplyFlush：meta 先写 .tmp 再原子 rename）。
- flush 触发：内存阈值（segment_memory_max）或文档数阈值（segment_docs_max），每段默认 2GB / 30 万 docs。
- invert：token_stream 顺序扫，term 进 byte_block_pool（32KB 块，term 不跨块）+ flat_hash_set 去重；posting 结构含裸指针回填（int_pool seek 改写）——这是 C++ 下的复杂度来源。
- 删除：内存段内 bitvector；提交时对已提交段执行 query 得 DocumentMask(hash set)，写独立 docs_mask 文件（version+=2），reader COW reopen 仅换 mask。

### 1.3 磁盘格式（core/formats/，以 1_5 为准）
- 每文件 header：magic 0x3fd76c17 + vint 长度 + format 名 + int32 version；尾部负 magic + checksum。
- term dictionary：**burst trie**——term 排序进 25~48 词的块，块间公共前缀递归分块，块内建 OpenFST FST 索引（.ti）+ suffix 压缩（.tm）。写路径复杂、内存高。
- postings 4 流：`.doc/.pos/.pay/.terms`。doc 块 128 条 delta + simdcomp/SIMD bitpacking（非 SIMD 回退标量 bitpack），freq==1 用 doc_code 低位隐式；尾块 varint。skip list 多级（skip_0=128, skip_n=8, ≤9 级 vlong child 指针链）。WAND 段（block-max freq/norm）挂在 skip 点。
- columnstore（doc values）：key 索引块 1024（delta bitpack）、数据块 ≤8192B LZ4（压缩率 <12.5% 回退原文），columnstore2 改 sparse bitmap + 固定长度寻址。
- norms：三种（Norm=zvfloat 1/sqrt(len)、Norm2=量化 1/2/4B、Norm3=固定 1B），作为 feature 列存。
- meta 文件全 vint/vlong；index_meta 两阶段提交。

### 1.4 查询引擎（core/search/）
- 拉取式执行：`filter::prepare()`（per-segment 缓存 term cookie + 收集统计）→ `execute()` → `doc_iterator`（next/seek/shallow_seek）；score 为 lazy 闭包（ScoreFunction fn 指针 + ctx）。
- 迭代器组合：conjunction（least-cost lead + converge）、block_disjunction（512-doc 位图窗口）、small_disjunction（≤5 路线性）、disjunction（堆）；`shallow_seek` 块推进语义支撑 WAND 剪枝。
- 打分：BM25（idf 预计算 + norm_cache[256] 查表）/TFIDF/boost；norms 优先从 postings 读出（freq/norm 同流）。
- WAND：自研变体，仅在 term 层 wanderator + BlockConjunction 阈值传播；源码 TODO 明示 root 级 Block-Max WAND / MaxScore 未实现，仅首个 scorer 参与。
- filter 家族：by_term / by_terms / by_prefix / by_wildcard / by_edit_distance / by_range / by_granular_range / by_ngram_similarity / by_phrase / by_same_position / And / Or / MinMatch / Not / all / column_existence / ByNestedFilter。
- 查询优化：cost attribute + 按 cost 排序子迭代器。

### 1.5 分析器（core/analysis/ + extension/analysis/）
- token_stream 单方法 `next()`，属性按 type_id 虚查表取（term/offset/increment/payload/frequency/position），pipeline 逐级 reset 传递——全链路虚调用。
- 内置：text（ICU BreakIterator + NFC + 大小写 + snowball 词干 + stopwords）、ngram（Binary/UTF8 + granularity_prefix）、delimiter、collation、fastText 分类、minhash、pipeline、segmentation。
- extension：jieba 中文分词（CutForSearch）、字符串数组流。

### 1.6 存储（core/store/ + core/index/columnstore*）
- directory 抽象：FS（fd 池）、MMap、Memory、Async；stored fields 每 segment 每字段一列，逐 doc 序列化。
- compression 注册：none / lz4 / delta；postings 不做整块压缩（仅位打包）。
- utils：ThreadPool、object_pool（无锁 freelist）、IResourceManager 配额、bit_packing、openfst（Levenshtein/wildcard 自动机）。

## 2. Scrutari 总体架构

```
scrutari/                      # workspace
├── crates/
│   ├── scrutari/              # 核心库（对标 core/）
│   │   ├── src/
│   │   │   ├── directory/     # Directory trait + FS/MMap/Memory 实现 + cleaner
│   │   │   ├── common/        # varint/zvlong/zfloat、bitpacking、roaring 封装、byte_utils、checksum
│   │   │   ├── analysis/      # TokenStream/Token + 内置分析器 + 注册表
│   │   │   ├── index/         # IndexWriter/Reader/SegmentWriter/MergeWriter/MVCC/consolidation
│   │   │   ├── formats/       # segment 磁盘格式 v1（词典/postings/fastfields/stored/docs_mask/meta）
│   │   │   ├── docvalues/     # fastfields（稠密数值）+ 可变长列
│   │   │   ├── search/        # doc iterator、boolean 组合、WAND、scorer、collector、query DSL
│   │   │   └── storage/       # stored fields 编解码
│   ├── scrutari-easy/         # 高层 SDK（对标 extension/easy）
│   └── scrutari-bench/        # 基准（数据集生成 + 对比口径）
├── benches/                   # criterion 微基准
├── tests/                     # 集成测试（golden/并发/崩溃恢复）
└── docs/
```

- 依赖策略（引擎核心自研 + 成熟 crate）：
  - `roaring`（docs_mask）、`fst`（词典索引 + fuzzy/wildcard 自动机）、`levenshtein_automata`、`regex-automata`（M9 regex dense DFA，fst::Automaton 适配）、`zstd`、`lz4_flex`、`bitpacking`（位打包，SIMD backend）、`unicode-segmentation`/`unicode-normalization`、`rust-stemmers`、`jieba-rs`（feature `chinese`）、`stream-vbyte`（SIMD varint）、`crossbeam-epoch` 可选、`parking_lot`、`serde_json`（meta 兼容冗余）、`crc32c`。
  - 不引入 tantivy/mimirsbrunn 等搜索引擎本身；可参考其论文/实现思路（注明于代码注释）。

## 3. 与 iresearch 逐项对照设计决策

| # | 领域 | iresearch 做法 | Scrutari 做法 | 预期收益 |
|---|---|---|---|---|
| D1 | 属性体系 | type_id 虚查表 attribute_provider，全链路虚调用 | 强类型 `Token{term,pos,start,end,payload,freq}` 一次传递；迭代器 trait 静态分发 + `Box<dyn>` 仅在装配层 | 分析/迭代热路径去虚化 |
| D2 | 内存 invert | byte_block_pool + flat_hash_set + 裸指针回填 | per-thread `DocBuffer`：`HashMap<BytesRef, Vec<PostingBuf>>` 顺序追加，flush 时一次性 sort + 单遍编码，无回填 | 写路径 CPU 降、内存降 |
| D3 | postings 编码 | 128 块 delta + simdcomp（块内统一 bits）| **定案（M2 微基准，docs/bench/m2-codec.md）**：全块（128 docs）bitpacking `compress_sorted`（doc delta）+ `compress`（freqs），bits 前缀 1 字节；尾块与 .pos/.pay 用 varint；stream-vbyte 仅留作参考 codec（aarch64 Scalar 全面劣于 varint） | decode ~4× varint、encode ~8×、体积最优 |
| D4 | skip list | 多级 vlong child 链 ≤9 级 | **固定 stride 单级起步**：每 128 doc 块首写 (doc_id, offset, block_max_score) 数组，直接二分 seek；块数大时再加二级 | seek O(1) 定位块；实现/调试简单 |
| D5 | term dictionary | burst trie + OpenFST，写路径复杂 | 排序 term 分块（≤64 terms/块，公共前缀压缩）+ 块间 **FST 索引**（fst crate，单遍构建，支持 seek_ge/fuzzy/wildcard 自动机） | 写内存大降；自动机查询直接跑在 FST 上 |
| D6 | doc values | columnstore 8KB LZ4 块 + 键索引块 | **稠密数值 fastfield**（packed ints 直接寻址，range/O(1) 取值）+ 变长列（zstd level1 分块）；无"压缩率差回退原文"双路 | range 查询与字段读取快数倍；块体积小 |
| D7 | stored fields | 逐 doc 写列，列体 LZ4 | **定长帧 + 块级 zstd（共享字典）**：每 N docs 一块，块内帧头（doc_len/fields）| 存储成本降、解压块级并行 |
| D8 | docs_mask | 自研 sparse_bitmap + hash set 双表示 | roaring bitmap 单一表示，序列化直接读写 | 代码减半；合并/交集 SIMD |
| D9 | WAND | 自研变体：仅 term 层 wanderator + BlockConjunction；root 级 MaxScore TODO | **完整 Block-Max WAND**：term block-max f32 + 根级 pivot 排队 + conj/disj 双侧阈值传播；min-match 剪枝 | 大 disj/多 scorer 查询 p99 大幅提升 |
| D10 | scorer | ScoreFunction 闭包 + score buffer | 类型化 `Scorer` trait + `ScoreExpr` 枚举组合；norms 为 1B fastfield（Norm3 语义默认，kNorm 可选） | 去虚化 + 内存局部性 |
| D11 | meta 提交 | vint/vlong 自定义 + .tmp/rename | JSON（serde，人可读/易扩展）+ crc32c，同样两阶段 rename；文件清单原子落盘 | 简单可靠，体积可忽略 |
| D12 | 并发/MVCC | 手写 ref counting + flush context 池 | `Arc` + `ArcSwap` 快照发布；per-thread writer batch（crossbeam::SegQueue 收集），commit 串行合并段 | 资源开销降，代码量降 |
| D13 | 合并 | MergeWriter + 外部注入策略 | MergeWriter（doc id 重映射 + live doc 过滤，直拷列）+ 内置策略（tier/size-per-docs/byte size），可插拔 trait | 开箱即用 |
| D14 | 分析器 | ICU/snowball C 依赖 + 属性虚表 | Rust 生态：UAX#29（unicode-segmentation）+ NFC + lowercase + rust-stemmers + stopwords + jieba-rs；pipeline 为泛型组合器 | 零 C 依赖；同语义保证召回对齐 |
| D15 | 自动机查询 | openfst/kaldi 封装 | fst crate + levenshtein_automata + 自写 wildcard 自动机 + regex-automata dense DFA（M9 regex），直接流式求交词典 | 内存/延迟双降 |
| D16 | 数值索引 | zvlong/zfloat 顺序保持字节 + granular range | 顺序保持字节（对齐语义，保证召回）+ fastfield 加速路径 | 语义对齐 + 更快 |

## 4. 磁盘格式 v1 详细设计

一个 segment 目录内文件（全部以自定义 header 开头：`[u32 magic=0x53524353 "SRCS"][u8 format_ver][u8 file_kind][u32 header_len][小头]` + 尾部 crc32c）：

1. `segment_meta.json`：name、doc_count、live_doc_count、version(+2 语义保留)、byte_size、files 清单、sort 信息。由 index_meta 级联提交。
2. `index_meta.json`：generation、segment_counter、segments[{name, live_docs, files, version}]。两阶段：写 `index_meta.json.tmp` → fsync → rename（同 iresearch 语义）。
3. `terms_<field_id>.trm`：field_id → term dictionary 流。
   - **term 块**：`[u32 block_size][FST-format 块索引大小][terms...]`。块内每 term：`[varint prefix_len][suffix][term_meta]`。
   - **term_meta**（全 delta，前块锚定）：docs_count(vlong)、total_freq−docs_count(vlong, 仅 FREQ)、Δdoc_stream_start(vlong)、Δpos_stream_start(vlong)、Δpay_stream_start、pos_end；单 doc term 用 `e_single_doc` 短路；大 term 写 skip_offset。
   - **块索引**：`fst crate` map（term_suffix → 块内 offset），整 field 一个 FST，seek_ge 与 automaton 交集都走它。
4. `postings_<field_id>.doc/.pos/.pay`（D3 定案后实际布局，2026-12-10）：
   - `.doc`：每 term 块序列（≤128 docs/块）：`[u16 count][u8 flags(bit0=有 freq 数组, bit1=全块)][payload]`。
     全块：`[u8 doc_bits][bp sorted-delta docs][若 freq: u8 freq_bits][bp freqs]`；尾块：varint delta + varint freqs（freq==1 隐式位保留：无 freq 数组时全块 freq=1）。
     每 term 块序列之后：skip 数组（单块 term 不写）：`[u32 num_blocks][entries: u32 last_doc, u64 doc_off, u64 pos_off, u64 pay_off, u32 max_freq]`（32B/条）。
   - `.pos`：与 .doc 块 1:1：`[u16 count][varint 位置 delta（per-doc restart）]`。
   - `.pay`：与 .doc 块 1:1：`[u16 count][varint: 每 occurrence (d_start,len)（per-doc restart）]`。
5. `fastfields_<field_id>.ff`：稠密数值列（u32/u64/i64/f64/bool），packed ints 分块 + 块首 offset 索引；norms 列（u8 Norm3 语义）与排序键列同走此文件。
6. `vars_<field_id>.ffv`：可变长 doc values：帧数组 `[u32 offset][u32 len]` 直接寻址 + zstd 块。
7. `stored_<segment>.sf`：N docs 一块 zstd 压缩，块内 `[u32 doc_count][per-doc frame: fields{field_id,len,payload}]`。
8. `docs_mask_<version>`：roaring serial 格式。
9. `norm` 作为 fastfield 列存在（D6），提供 kNorm/kNorm2/kNorm3 三档对齐 iresearch。

编码原语：`varint`(LEB128)、`zvlong/zvfloat`（顺序保持，用于 range 字节对齐）、`stream-vbyte`（SIMD delta 块）、`bitpacking` crate（fastfield packed ints，块 1024）。

## 5. 写路径设计（对标 §1.2，D2/D12）

- `IndexWriter`：单实例。`get_batch()` → `WriterBatch`（独占一个内存段 `SegmentCtx`）。
- `SegmentCtx`：`doc_buffer`（per-field `HashMap<Arc<[u8]>, PostingBuf>`），`stored_buffer`，`fastfield_buffers`，`queries_`（删除/替换谓词），per-doc `tick`。
- flush 触发：buffered_bytes ≥ `memory_budget/并发段数` 或 docs ≥ `segment_docs_max`；触发即 `serialize_to_disk()`（单遍编码，见 D2）。
- `commit()`：全局锁串行。收集所有已 flush 段 → 对 committed reader 执行删除谓词生成 docs_mask（roaring）→ 写新 index_meta（两阶段）→ `ArcSwap<IndexReaderMeta>` 原子发布。
- replace 语义：同 iresearch——同主键依赖链（depends_on tick 排序），旧版本被谓词 mask。
- rollback：丢弃本事务 tick 之后未提交的部分（tick 边界）。
- 快照/读：`writer.open_reader()` 或 `reader.reload()` → `Arc<IndexMeta>` + 每段 `Arc<SegmentReader>`；`directory_cleaner` 只删无 `Arc` 引用的文件。
- 崩溃恢复：启动时只信 index_meta；未完成 .tmp 忽略；docs_mask 版本文件带 version 语义（对齐 iresearch version+=2）。

## 6. 读路径与查询执行（对标 §1.4，D9/D10）

- `doc_iterator` trait：`advance() -> Option<DocId>`、`seek(target) -> Option<DocId>`、`shallow_seek()`（块推进）、`size_hint()`；`ScoreProvider`（freq/norm 块缓存）。
- 组合器：`Conjunction`（cost 升序 lead + 剩余 seek_ge）、`Disjunction`（1/2/小/堆/512-doc 位图窗口分级，同 iresearch 策略但位图窗口用 `u64` word popcount SIMD）、`MinMatch`、`Exclusion`（Not）。
- WAND：term postings 自带 block_max(freq,norm,score)；root 层实现标准 block-max WAND pivot；scorer 合并（Sum/Max/Min）类型化泛型。
- scorer：`Scorer` trait（`for_field(...)->Box<dyn ScorerExpr>`），内置 BM25（对齐 iresearch BM25 公式与 norm 缓存语义）、TFIDF、Boost；stats 收集（docs_with_field/total_term_freq）在 prepare 阶段完成。
- collector：`TopKCollector`（bounded min-heap + WAND 联动推进）、`CountCollector`、`DoNothingCollector`；支持自定义 `Collector` trait。
- query DSL（对齐 §1.4 全家族）：term/terms、prefix、wildcard、fuzzy(by_edit_distance)、range(term+numeric 双路径)、granular_range、ngram_similarity、phrase（含位置跳跃）、same_position、and/or/min_match/not、all、column_existence、nested（P2，见里程碑）；**regex（M9 扩展，iresearch filter 家族之外：全 term 匹配，anchored 起始态 + key 末态 EOI 判定）**。

## 7. 分析器设计（对标 §1.5，D14）

- `TokenStream` trait：`fn next(&mut self) -> Option<&Token>`；`Token{term: Cow<[u8]>, position: u32, start: usize, end: usize, freq: u32}`——单遍、零虚表。
- 内置：`standard`（UAX#29 词边界 + NFC + lowercase + ascii stopword 集可配）、`ngram`（min/max gram、UTF8/Binary、start/end marker、granularity_prefix）、`delimiter`、`stopwords`（组合器）、`stemmer`（rust-stemmers，en/es/ru/... 与 snowball 算法表对齐）、`pipeline`（泛型链组合器，语义对齐 iresearch：term 取最末级、offset 重锚定、increment gap 累加）、`raw`（iresearch 无独立 raw，easy Keyword 的等价物）。
- 中文：`jieba`（jieba-rs CutForSearch 语义对齐 extension/analysis）。
- 注册表：静态注册（build-time 收集）+ 运行时 `AnalyzerRegistry`；配置走 serde JSON（对齐 iresearch JSON args）。
- 召回对齐要求：M1 验收含"与 iresearch text_token_stream 在英文语料上 token 序列一致"的对拍测试（ICU 分词与 UAX#29 在绝大多数英文场景一致；差异点记录 docs/analysis-diff.md）。

## 8. 高层 SDK（scrutari-easy，对标 extension/easy）

- `EasyIndex`：options（field_norm 档位、position_increment_gap、wand 开关、内存预算）。
- `Document` builder：`Text(name, value, analyzer)` / `Keyword` / `Boolean` / `Float` / `Double` / `Number` / stored-only 字段；底层映射到 `FieldDef{indexed_features, stored, fastfield, norm}`。
- `Searcher::search(&Query, &Collector)`；`index_inspector`（对齐 index_inspector：段统计/字段统计）。
- `consolidate(policy)`。

## 9. 测试策略

1. **单元**：编码原语 roundtrip（varint/zv/bitpack/roaring/FST）；分析器 golden token 序列；格式 reader/writer 对写。
2. **golden 正确性**：每类查询（term/phrase/fuzzy/range/boolean/WAND）对 **brute-force 全扫描参照实现** 断言结果集与得分序一致；随机语料 fuzz（proptest）。
3. **iresearch 语义对拍**：BM25 公式、tick 部分提交、replace 依赖链、segment 两阶段提交语义逐条用例化（读 iresearch tests/ 对应用例改写为 Rust）。
4. **并发**：多线程 batch + 并发 reader 快照；崩溃注入（commit 中途杀进程后 reopen 恢复）。
5. **基准**：scrutari-bench 生成三种数据集（EN wiki 10 万 docs、ZH jieba 10 万 docs、数值混合），报告读/写延迟、吞吐、磁盘字节、peak RSS；与 iresearch 公开口径/microbench 对齐（D-决策：自建基准 + 公开数据，后续可补本机实测）。

## 10. 风险与对策

| 风险 | 对策 |
|---|---|
| 召回/排序与 iresearch 不一致 | M4 前 freeze BM25 公式与 norm 语义；对拍测试进 CI |
| stream-vbyte/bitpacking crate 性能不达预期 | bench 早期在 M2 验证，备选自写 AVX2/NEON path |
| fst crate 动态构建 FST 开销 | 仅在 flush 时构建；构建失败回退纯块索引（二分 + 前缀数组） |
| 范围蔓延（功能对等项过多） | 里程碑严格串行 + 计划文档为唯一进度事实源 |
| 中文分词与 iresearch jieba 输出差异 | 对拍测试（CutForSearch 语义） |

## 11. 开放决策（里程碑内解决，不阻塞开工）

- fastfield packed ints 的块大小（512/1024）与是否有 fastfield 模糊剪枝。
- `.pay` 流 offsets 与 payload 是否拆两文件（M2 bench 后定）。
- minhash / fastText 分类能力的取舍（非全文索引核心，默认 P2，延后）。
- collation（ICU 排序键）：Rust 无 ICU 时降级方案（P2）。
