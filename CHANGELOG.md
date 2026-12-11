# Changelog

Scrutari：Rust 全文索引库（对标 iresearch）。格式遵循 Keep a Changelog 风格；
里程碑（M0–M10）为变更单元，每项附验收证据（详见 docs/plans/ 与 docs/bench/）。

## [Unreleased] — M10 查询性能（iresearch 同机对比驱动）

**⚠ 索引格式变更（旧索引不兼容，需重建）**：postings skip 条目 32B → 36B，
新增块内最小有效 doc 长度（min_len）——block-max score 剪枝的数据基础。

- **block-max score skip**（对齐 iresearch D9 设计）：skip 条目携带
  (max_freq, min_len)；查询期块分数上界 `ub = boost·idf·core(max_freq,
  min_len)`（core 对 freq 单调增、对 len 单调减 → 可证严格上界），
  `ub ≤ θ` 整块跳过（θ 平局 doc 因 tie-break 不可能进堆）；
  `min_freq_for_theta` 数学逆推整体删除。**修复期间发现的 θ 剪枝 strict
  过剪缺陷**（x 非整数时 freq==ceil(x) 的 doc 分数严格 > θ 却被错跳——
  多块路径未被单块 golden 覆盖；真实索引探针发现，已转常驻回归测试）。
- **零拷贝 ByteWindow**：Mmap/Memory 后端 ensure 退化为边界检查、view
  直读映射内存（消除 256KB 窗口重载 memset+memcpy）。
- **postings 解码零分配**：块解码缓冲跨块复用（scratch/take+swap）；
  seek 块内快路径（落已解码块直接扫描）；scan_block 二分。
- **评分去虚化**：`TermScorerCtx`（norm 整列缓存直读）替代
  `Box<dyn Fn>` 闭包全路径；修复 phrase 评分每 doc 重建 TermScorer。
- **通用 search() 有界 TopK**（per-segment TopK + 全局同规则 tie-break，
  与全排序结果逐项一致）；norm 整列缓存（open 时读入）。
- **ff range 快路径 idf_map 键 u64 化**（per-doc Vec 分配 + memcmp 消除）。
- **declare_field reopen 修复**：freq 不持久化 → reopen 比对以请求侧为准
  （此前含 freq=false 字段的索引跨进程 reopen 必然 features mismatch）。
- 验收（docs/bench/2026-12-iresearch-compare.md M10 优化历程 + 原始归档）：
  同机 vs iresearch 100k 三数据集——**21 个查询 case 中 11 个反超**
  （term 家族 1.07-3.39×、恒定分数 term 36-62×、phrase 1.07×、
  field_exists 1.5×、ff+布尔 4.0×），剩余差距收敛至 1.03-3.9×；count
  24/24 对拍保持一致；`cargo test --workspace --all-features` 158 passed；
  golden/探针全绿。

## [Unreleased] — M9 regex term 匹配查询

- **`Query::Regex{field, pattern}`**：Rust regex 语法（regex-automata 0.4 dense
  DFA，Unicode 语义），**全 term 匹配**（模式须匹配整个 term，对齐 wildcard）；
  anchored 起始态（构造期解析一次）+ key 末态补 EOI 转移判定（dense DFA 匹配
  延迟一字节，同时使 `$` 尾锚语义正确）；适配 `fst::Automaton`，与 wildcard/
  fuzzy 同路径（`terms_matching` FST 流式求交 + `multi_term_union`，继承
  freq 打分）。
- `prepare` fail-fast：pattern 须为合法 UTF-8 且可编译为 DFA（非法语法/
  lookaround/DFA 超限即拒绝）。
- 已知限制：含 Unicode `\b` 的模式在 quit 态下按不可继续剪枝（可能漏配，
  建议避免）；PreparedQuery 段无关克隆不缓存 DFA（多段场景每段重复编译，
  仅耗 CPU）。
- 验收：golden 5/5（17 组 pattern 对 brute-force 全 term 匹配参照全一致 +
  wildcard 交叉对拍 `f*x`≡`f.*x`、`qu?ck`≡`qu.ck` + And/Not 嵌套 + 校验拒绝
  5 例 + 打分非零）；全量 `cargo test --workspace --all-features` =
  155 passed / 0 failed；clippy -D warnings = 0；fmt 通过。

## [0.8.0] — 2026-12-10 · M0–M8 全里程碑

### M0 基础设施
- workspace 三 crate（scrutari / scrutari-easy / scrutari-bench）；
  common 编码原语（varint/zigzag/zvlong/zvfloat 保序字节/stream-vbyte/
  bitpacking 封装/crc32c/svec）；Directory trait（FS/MMap/Memory）。

### M1 分析器
- Token{term,position,start,end,inc}（position = Σ 先序 inc − 1）；
  standard（UAX#29+NFC+lowercase+可选 stemming/accent/stopwords）、raw、
  delimiter、ngram（UTF-8/二进制、marker、preserve_original）、
  combinator 管线、jieba（feature `chinese`）；与 iresearch 语义差异记录
  （docs/analysis-diff.md）。

### M2 段格式 v1
- 128-doc 块 postings（bitpacking sorted-delta + varint 尾块，D3 定案：
  encode 0.20 / decode 0.32 ns/val）；prefix 压缩 term 块 + FST 词典；
  固定 stride skip（32B：last_doc/doc_off/pos_off/pay_off/**max_freq**）；
  zstd stored（32 docs/块）；norms u8 列；全文件 header/footer crc32c。

### M3 IndexWriter/MVCC
- 并发 batch（sealed/active 双 SegmentCtx）+ tick 时钟（generation 分域）；
  commit：封存→flush→pending 删除查询全段应用→两阶段 index_meta→
  meta_guards→cleaner；删除/替换 tick 遮蔽语义；崩溃恢复（忽略 .tmp）。

### M4 查询引擎
- M4a：DocIterator 体系（耗尽契约 doc()=u32::MAX）+ Conjunction/
  Disjunction/MinMatch/Exclusion/Boost + BM25/TFIDF + golden brute-force
  对拍。
- M4b：Terms/Prefix/Wildcard（位集 NFA）/Fuzzy（levenshtein DFA）/
  Range/GranularRange/Phrase；by_terms 等价性。
- M4c：WAND pivot（前缀和 UB=idf×(k1+1)，安全跳过保证）+ TopK；开关
  一致性 golden（结果集+分数全等）；修复迭代器耗尽契约/Disjunction
  捕分/循环结构/前缀累加四个契约级缺陷。

### M5 fastfields / 存在性 / 合并 / ngram
- M5a：FFType{U32,U64,I64,F64,Bool} dense fastfield（块 1024 packed ints，
  u64 族 lo/hi 双流；u64 语义 I64=zigzag、F64=bits）+ add_value 稠密
  零值默认 + 类型校验。
- M5b：`.ex{fid}` 存在性列 + Query::FieldExists；修复 M4a 潜伏 Conjunction
  lead 收敛缺陷（follower 前移时 lead 不回验）。
- M5c：merge_segments（doc 重映射/live 过滤/postings 重编码/stored/norms/
  ff/existence/ticks 重建，tick 语义跨合并保持）+ MergePolicy trait
  （Tier/Docs/Size + byte_size）+ `IndexWriter::consolidate`（commit 互斥、
  两阶段提交）；cleaner 修 `*.meta.json` 泄漏（改引用守卫）。
- M5d：Query::NgramSimilarity（distinct ngram → MinMatch 阈值委派）。

### M6 scrutari-easy SDK + nested
- Schema（7 字段类型 + AnalyzerKind）、Document builder、EasyIndex/
  EasyWriter（replace = 同事务 remove+add）、EasyReader（search/stored/
  value/inspect）；`Query::ByNestedFilter`（段内 join，FilteringIterator
  分数透传）；e2e（全字段全流程 + MVCC 旧快照隔离）。

### M7 基准与调优
- 三数据集基准 harness（EN 离散 Zipf / ZH jieba / 数值长尾 ×100k）；
  跟踪 allocator + p50/p99。M7c 三项调优（全部 golden 保护）：
  - TermsBlockCache（range_narrow 1.95×）
  - FfRangeIterator（ff 数值 range 快路径，结果+分数与 term 路径逐项
    等价；range_wide 17×、and(range,cat) 25×）
  - 单 term top-k θ 剪枝（skip 块 max_freq，零格式变更；term_common
    4.9×、zh term_common 8.6×；等价性 golden：变 freq 两段 × 7 个 k +
    全平局 tie-break）
- 报告：docs/bench/2026-12-m7-bench-report.md（方法论 + 诚实对比口径）。

### M8 文档与发布
- 用户指南 docs/user/guide.md、根 README、examples ×4、本 CHANGELOG；
  全量回归（含 chinese feature）+ clippy clean + fmt + examples 编译。

### 已知限制
- iresearch 绝对性能数字未公开 → §0 倍数指标以绝对数字 + 结构性支撑
  呈现（见 bench 报告 §5）。
- Text 字段存在性（FieldExists 仅数值字段精确支持）。
- WAND 对 TfIdf 回退普通路径（sqrt(tf) 无安全上界）。
- ByNestedFilter join 在段内（父/子须同段写入，iresearch 同语义）。
- Block-max skip norm 界（块上界按 len=1 保守放缩，未存 min_norm）。
