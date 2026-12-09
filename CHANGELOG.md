# Changelog

Scrutari：Rust 全文索引库（对标 iresearch）。格式遵循 Keep a Changelog 风格；
里程碑（M0–M8）为变更单元，每项附验收证据（详见 docs/plans/ 与 docs/bench/）。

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
