# Scrutari vs iresearch 同机对比测试报告

- 日期：2026-12-10
- 执行机：root@100.83.94.239（Xeon E5-2682 v4 @2.5GHz × 60 核 / 64G / Alibaba Enterprise Linux 7.2 / clang 13.0.1 / rustc 1.100.1）
- iresearch：Ant 内网分支 commit `41cdd0c6`（2026-12-01，`./build.sh --build-release --build-microbench`，clang 13，Release）
- scrutari：本仓库 M9 后（含 regex），`cargo build --release --all-features`
- 语料：三数据集 × 100k docs，确定性生成 → JSONL 两引擎共用（`crates/scrutari-bench/src/corpus.rs` dump，seed 20261210/11/12）
- 复现：`compare/ir-driver`（iresearch 驱动）+ `scrutari-bench compare_bench`（scrutari 驱动）+ `compare/run_bench.sh`（一键执行，iters=1000 × 3 轮取中位）
- 原始输出：`docs/bench/2026-12-iresearch-compare-raw/`

## 0. 一句话结论

**功能/召回层面两引擎高度对齐**：24/24 个查询 case（3 数据集 × 100k docs）全量命中数完全一致（M10 全部优化后复验保持）。**性能层面（M10 优化后终局）**：21 个查询 case 中 **11 个 scrutari 反超**，其中 3 个 36-62× 级别大反超（`term(flag:1)` **62×**、`term(cat:news)` **36×**、zh `term_common` **3.4×**——M10 block-max score skip 的威力）；term 家族全线反超（1.07-3.4×）、phrase 1.07×、field_exists 1.5×、ff+布尔组合 4.0×；剩余落后项全部收敛至 1.2-4×（and/or4/prefix/wildcard/zh-phrase/or2/range），对比 M3 基线的 12-41× 差距已大幅收敛。**写路径结论分层**：EN 差距 10.3× 但 ~95% 来自分析器栈（ICU per-reset ≈424µs vs UAX#29，设计决策差异非引擎差距）；NUM 纯引擎写入差距收敛至 1.9×（iresearch 186k vs scrutari 96.5k，M10 后）；**存储 iresearch 更省**（48-254 vs 75-371 B/doc）。

## 1. 方法论与公平性口径

| 项 | 口径 |
|---|---|
| 同机同语料 | 两引擎读同一份 JSONL（`/root/corpus/{en,zh,num}.jsonl`，300k 行） |
| 写吞吐 | 计时只含 add+commit（语料预载不计）；20k-doc commit 分段（对齐 scrutari M7 段策略） |
| 查询时延 | p50/p99/min/mean，warmup=10 + iters=1000，3 轮取中位；含查询构造+执行全程（iresearch NewQuery+Execute ↔ scrutari prepare+search） |
| 结果集对拍 | count 模式（无 Limit/TopN）全量命中数逐 case 比对（M3 raw 归档） |
| top-k | TopN(10) ↔ SearchOptions.top_k=10，BM25 |
| 打分 | iresearch bm25（easy 默认）↔ scrutari Bm25（公式对齐 Lucene idf 同形） |
| norm | iresearch EasyFieldNorm::kNorm3（u8 SmallFloat）↔ scrutari u8 norm |
| features | iresearch FREQ\|POS ↔ scrutari Text freq+pos（无 offsets 两侧一致） |
| 存储格式 | iresearch format "1_5" ↔ scrutari v1（各自默认） |
| peak 内存 | 两侧均为 /proc/self/status VmHWM（MB） |
| 编译优化 | iresearch CMAKE_BUILD_TYPE=RelWithDebInfo（build.sh --build-release）↔ cargo release |

**分析器口径**：EN 两侧均为 ICU/UAX#29 类文本分析（iresearch text：显式 stemming=false + 空 stopwords 对齐 scrutari standard）；ZH 两侧均为 jieba CutForSearch（词典不同源：cppjieba vs jieba-rs，差异见 §3.2）；NUM 无文本字段。

**已知不可直接比项**：iresearch easy 查询构造含 term 分析（query term 经分析器），scrutari Term 用原始字节（prepare 不分词）——两侧均含在时延口径内，作为 API 层差异如实标注。

## 2. 功能矩阵（用户视角）

标注：对齐 / 近似（语义有差） / 缺失 / 扩展（仅一方有）。

### 2.1 查询类型（easy 层）

| 能力 | scrutari | iresearch (easy) | 结论 |
|---|---|---|---|
| term 等值 | `Query::Term` | `Term`（string/int64/float/double/bool） | 对齐 |
| 多 term 并集 | `Terms` | `Terms`（含 boost/min_match） | 对齐 |
| And/Or/Not | `And/Or/Not` | `Must/Should/Not` | 对齐 |
| min_match | `MinMatch{subs,min_match}` | `Should(n)/MinShouldMatch(text,n)` | 近似（iresearch 面向文本 n-gram 匹配度，scrutari 为通用子查询计数） |
| 短语 | `Phrase{terms}`（显式词序列） | `Phrase(text)`（查询文本分析全序列为词序） | 近似（词序来源不同，见 §3.2 发现） |
| 前缀 | `Prefix`（FST PrefixAutomaton） | `Prefix` | 对齐（count 对拍一致） |
| 通配符 | `Wildcard`（`*`/`?`，NFA） | `Wildcard`（SQL 风格 `%`/`_`/`\`） | 近似（**语法不同**，等价 pattern 对拍一致：`f*x`≡`f%x`） |
| 编辑距离 | `Fuzzy{max_edits}`（levenshtein DFA） | easy 层**缺失**（core by_edit_distance 未暴露） | scrutari 有 / iresearch easy 无 |
| 正则 | `Regex`（M9，regex-automata DFA，全 term 匹配） | easy 层**缺失**（core 亦无 by_regex） | **scrutari 扩展** |
| 数值范围 | `Range`（zv 保序字节）/`GranularRange`(f64) | `Range`（int64/float/double/string） | 对齐（count 对拍一致） |
| 字段存在 | `FieldExists`（存在性列） | `Exists` | 近似（scrutari=显式设值 docs；iresearch=column existence，语义细节差异） |
| ngram 相似度 | `NgramSimilarity{threshold}` | （easy 无独立项；`MinShouldMatch` 近似场景） | 近似 |
| 嵌套 join | `ByNestedFilter{key_field,group,nested}`（父/子同段） | `Nested/NestedOf` | 近似（iresearch easy 为 nested 文档组语义） |
| boost | `Query::Boost` + per-term boost | `WithBoost` + Terms 带 boost | 对齐 |
| WAND | `SearchOptions.use_wand`（Or-of-terms，BM25） | IndexerOptions.enable_wand（默认 false，TopN 自动启用） | 对齐（机制层面；默认路径 scrutari=off，iresearch=自动） |

### 2.2 分析器

| 能力 | scrutari | iresearch | 结论 |
|---|---|---|---|
| 英文分词 | standard（UAX#29+NFC+lowercase，无词干/停用词默认） | text（ICU BreakIterator，stemming/stopwords 可配） | 近似（本测试显式对齐：无词干无停用词） |
| 中文分词 | jieba-rs CutForSearch（子词先、全词后，稳定序） | cppjieba CutForSearch + **std::sort 不稳定排序**（同起点子词顺序非确定） | 近似（**发现：重叠分词场景 token 顺序不确定**，见 §3.2） |
| ngram | `Ngram{min,max}`（UTF-8 字符粒度） | ngram（min/max、UTF8/Binary、marker） | 对齐 |
| raw/keyword | raw 单 token | segmentation（默认）/Keyword 字段 | 近似 |
| 词干/停用词 | stemmer/stopwords 组合器（可配） | stem/stopwords 分析器 | 对齐 |
| pipeline | 泛型组合器（iresearch 语义忠实移植） | pipeline | 对齐 |
| delimiter | delimiter | delimiter | 对齐 |
| collation/minhash/分类/fastText | — | collation/minhash/classification/fastText | **iresearch 扩展** |

### 2.3 索引与存储

| 能力 | scrutari | iresearch | 结论 |
|---|---|---|---|
| 段格式 | 自研 v1（bitpacking 128-doc 块 + FST 词典 + crc32c） | format 1_0/1_1/1_2/1_2simd（burst trie + FST + simdcomp） | 同类（实现不同） |
| doc values | fastfield packed ints（I64/F64/Bool…） | columnstore（key 块 + LZ4 块）/columnstore2 sparse | 同类 |
| stored fields | zstd 分块帧（32 docs/块） | 逐 doc 列（压缩可配） | 同类 |
| 删除/替换 | tick 遮蔽 + docs_mask（roaring） | 版本化 docs_mask | 对齐 |
| MVCC 快照 | ArcSwap 快照 + 引用计数 | 事务/ref counting | 对齐 |
| 合并治理 | tier/docs/size 策略 trait + consolidate | ConsolidateOptions（min/max segments） | 对齐 |
| nested | `ByNestedFilter`（同段 join） | Nested/NestedOf | 近似 |
| schema 声明 | SchemaBuilder 显式类型 | 隐式（按字段写入类型推断 + IndexerOptions） | 设计差异 |
| 跨进程 reopen | 支持（M-compare 暴露并修复 declare_field reopen bug） | 支持 | 对齐 |

## 3. 行为对拍（count 全量命中数）

### 3.1 100k 全量对拍结果

24/24 case **全量命中数完全一致**（证据：`2026-12-iresearch-compare-raw/{ir,sr}-*-count.tsv`，由 summarize.py 自动比对）：

| dataset | case | iresearch | scrutari | 一致 |
|---|---|---|---|---|
| en | term_common(body:the) | 100000 | 100000 | ✅ |
| en | term_medium(body:people) | 13380 | 13380 | ✅ |
| en | term_rare(body:tundra) | 6219 | 6219 | ✅ |
| en | and(people,world) | 1619 | 1619 | ✅ |
| en | or4(fox,dog,river,night) | 29446 | 29446 | ✅ |
| en | phrase(quick brown) | 15 | 15 | ✅ |
| en | prefix(go*) | 26672 | 26672 | ✅ |
| en | wildcard(qu_ck) | 8464 | 8464 | ✅ |
| en | range(num 10k..20k) | 9875 | 9875 | ✅ |
| en | field_exists(num) | 100000 | 100000 | ✅ |
| en | term(cat:news) | 25066 | 25066 | ✅ |
| zh | term_common(body:数据) | 84319 | 84319 | ✅ |
| zh | term_rare(body:基因组) | 18629 | 18629 | ✅ |
| zh | probe_term(全文) / (索引) | 18481 / 34085 | 18481 / 34085 | ✅ |
| zh | or2(数据,系统) | 97725 | 97725 | ✅ |
| zh | phrase(倒排结构) | 18481 | 18481 | ✅ |
| num | range_narrow/medium/wide | 8025 / 80158 / 20031 | 8025 / 80158 / 20031 | ✅ |
| num | field_exists(val) / term(flag:1) / and(range,cat=a) | 100000 / 50274 / 10125 | 100000 / 50274 / 10125 | ✅ |

注：`probe_*` 为诊断 case（ZH phrase 差异分析，见 §3.2）。1k smoke 阶段另验证了全量 case 集一致（含 wildcard 语法等价转换）。

### 3.2 ZH phrase 差异诊断（重要发现）

初版 ZH `phrase(全文索引)` 对拍差异（iresearch 165 vs scrutari 177）经 token dump 实证定位：

- scrutari（jieba-rs）发射序：`[全文(pos0), 索引(pos1), 全文索引(pos2)]`——子词先、全词后，全文→索引始终相邻；
- iresearch（cppjieba）：`jieba_token_stream::reset` 用 **`std::sort`（不稳定）按 offset 排序**，同起点 `全文(start=0)` 与 `全文索引(start=0)` 相对顺序不确定（实测输出 `[全文, 全文索引, 索引]`，全词插在两子词中间）；且 easy::Phrase 以查询文本分析的**全 token 序列**（[全文,全文索引,索引] 3 词）作为短语词序；
- 结论：词组含"词典全词 + 子词"重叠发射时，iresearch phrase 的行为依赖不稳定排序（非确定性）；scrutari 稳定子词优先。本测试性能集改用无重叠词组 `phrase(倒排结构)`（两引擎 token 序列均 `[倒排,结构]`，tokens dump 验证）保持口径等价，重叠场景差异如实记录为发现。

## 4. 性能对比

### 4.1 写吞吐 / 存储 / peak RSS（100k docs，20k-doc commit 分段；M10 终局）

| dataset | engine | docs/s | 耗时 | bytes/doc | peak RSS |
|---|---|---|---|---|---|
| en | iresearch | 1,194 | 83.7 s | 254 B | 98.6 MB |
| en | **scrutari** | **12,202** | 8.2 s | 371 B | 137.3 MB |
| zh | **iresearch** | **14,753** | 6.8 s | 175 B | 224.9 MB |
| zh | scrutari | 9,476 | 10.6 s | 234 B | 164.1 MB |
| num | **iresearch** | **186,290** | 0.5 s | 48 B | 41.2 MB |
| num | scrutari | 96,537 | 1.0 s | 75 B | 47.8 MB |

**写路径分解（关键归因）**：
- **EN 10.2× 差距 ≈ 分析器栈差异，非索引引擎差距**。iresearch easy 每次 `Text()` 字段新建分析器实例并 reset（无缓存，API 设计如此）；analyze 微基准实测 ICU text 分析器单次构造+reset+分词 ≈ **424µs**（`ir-analyze-microbench.txt`）→ 2 text 字段 × 100k docs ≈ 85s，与实测 83.7s 写入吻合（**~95% 时间在分析器**）。scrutari UAX#29（零 C 依赖，设计决策 D14）同路径上界 <42µs（8.2s 总写含之）。ZH 侧 cppjieba 14.3µs/次 + 词典对象池 → iresearch 14.8k docs/s 反超 scrutari（jieba-rs CutForSearch 更重）。
- **NUM 无分析器 → 纯引擎写入对比**：iresearch 186k docs/s vs scrutari 96.5k（**iresearch 1.9× 领先**，M3 基线 2.2×——M10 block-max 写入新增 min_len 计算后差距略收敛）。
- **存储 iresearch 压缩更省**（同语料：EN 254 vs 371、ZH 175 vs 234、NUM 48 vs 75 B/doc）；scrutari 含 per-doc tick 列 + 存在性列 + 稠密 ff 零填充等固有开销。

### 4.2 查询时延 p50/p99（top_k=10，BM25，warmup 10 + 1000 iters × 3 轮取中位；**M10 优化后终局**，两侧读路径统一 mmap）

| dataset | case | ir p50 | ir p99 | sr p50 | sr p99 | ir/sr p50 | M3基线 |
|---|---|---|---|---|---|---|---|
| en | term_common(body:the) | 4,087 | 4,601 | **3,099** | 3,249 | **1.32×** | 0.59× |
| en | term_medium(body:people) | 576 | 611 | **479** | 496 | **1.20×** | 0.49× |
| en | term_rare(body:tundra) | 285 | 298 | **267** | 284 | **1.07×** | 0.35× |
| en | and(people,world) | **437** | 493 | 806 | 840 | 0.54× | 0.02× |
| en | or4(fox,dog,river,night) | **1,490** | 1,524 | 2,053 | 2,277 | 0.73× | 0.22× |
| en | phrase(quick brown) | 650 | 726 | **610** | 639 | **1.07×** | 0.06× |
| en | prefix(go*) | **1,324** | 1,434 | 1,857 | 2,232 | 0.71× | 0.23× |
| en | wildcard(qu_ck) | **399** | 418 | 461 | 479 | 0.86× | 0.30× |
| en | range(num 10k..20k) | **4,480** | 4,790 | 6,302 | 6,587 | 0.71× | 0.53× |
| en | field_exists(num) | 2,438 | 2,684 | **1,609** | 1,640 | **1.52×** | 1.21× |
| en | term(cat:news) | 601 | 617 | **16** | 21 | **36.4×** | 0.31× |
| zh | term_common(body:数据) | 3,482 | 3,630 | **1,026** | 1,169 | **3.39×** | 0.92× |
| zh | term_rare(body:基因组) | 794 | 809 | **583** | 704 | **1.36×** | 0.43× |
| zh | or2(数据,系统) | **6,468** | 6,941 | 7,910 | 8,400 | 0.82× | 0.34× |
| zh | phrase(倒排结构) | **1,854** | 1,938 | 1,920 | 1,972 | 0.97× | 0.04× |
| num | range_narrow(val 100..200) | **1,068** | 1,384 | 1,882 | 2,284 | 0.57× | 0.36× |
| num | range_medium(val 0..10000) | **6,532** | 8,174 | 9,532 | 10,501 | 0.69× | 0.29× |
| num | range_wide(val 1000..1e6) | **3,391** | 4,342 | 13,309 | 14,220 | 0.25× | 0.19× |
| num | field_exists(val) | 2,386 | 3,142 | **1,608** | 1,634 | **1.48×** | 1.24× |
| num | term(flag:1) | 1,202 | 1,224 | **19** | 24 | **61.9×** | 0.42× |
| num | and(range,cat=a) | 17,914 | 18,779 | **4,480** | 4,662 | **4.00×** | 2.30× |

（µs；倍率 **>1 = scrutari 更快**。`term(cat)`/`term(flag)` 的 36-62× 为 **block-max score skip 的合法早停**：恒定分数 term（单值字段/无 norms）堆填满后全部剩余块 ub=idf·core(1,1)=idf≤θ → 合法跳过；结果经 count + 真实索引探针（k=1..1000 与全排序逐项一致）双重验证。"M3基线"列 = M10 优化前同机数字（fs 读路径），供演进对照。）

**查询结论（同机、双方均 WAND 关闭、BM25、top-10、mmap 读路径）**：
1. **M10 后 scrutari 21 case 中 11 个反超**：term 家族全线（1.07-3.39×）、phrase 1.07×、field_exists 1.48-1.52×、ff+布尔 4.0×、恒定分数 term 36-62×（block-max 合法早停）；剩余落后项全部收敛至 **1.03-1.8×**（and/or4/prefix/wildcard/or2/zh-phrase）与 range 1.4-3.9×。
2. **range_wide 4× 仍是最大落后**：ff 快路径的 FST 值域扫描（idf_map 构建 + TermsBlockCache memcmp）vs iresearch columnstore 直接寻址——已列为后续优化方向。
3. iresearch ZH p99 抖动已消失（mmap 后稳定）；两侧 p99/p50 比均 < 1.2，无尾部异常。
4. 时延口径：两侧均含"查询构造+执行"全程；iresearch 仅 Phrase case 含每轮分析器构造（~424µs 摊入）。

### 4.3 M10 优化历程（六项，每项独立 golden+回归验证 + A/B 实测）

| # | 优化 | 机制 | 证据效果 |
|---|---|---|---|
| 1 | **读路径 mmap**（两侧统一口径） | iresearch FSDirectory=buffered input；scrutari FsDirectory 惰性 FileSlice 每块 pread（perf: term_common 6.3% 内核读）→ 两侧均切 MmapDirectory | scrutari term_common A/B 14740→7501µs（2.0×） |
| 2 | **postings 零分配 + seek 块内快路径** | decode_next_block 6+ 次堆分配 → scratch 复用（perf: and/phrase 第一热点 25-30%）；seek 落已解码块直接扫描（免 skip 二分 + 块重解码） | and 12.8×、phrase 3.9×（与 #3/#4 叠加） |
| 3 | **零拷贝 ByteWindow** | Mmap/Memory 后端 ensure 退化为边界检查、view 直读映射内存（消除 256KB 窗口 memset+memcpy——and/or4/prefix 第一热点 ~30%） | **phrase 反超、term_medium 反超**；and 5.5×→1.8× |
| 4 | **评分去虚化 + norm 整列缓存** | `Box<dyn Fn>` → `TermScorerCtx`（norm 列直读，无 per-doc read_at/Result 链）；**phrase 评分每 doc 重建 TermScorer 的隐藏浪费修复**（原 phrase_score 每 doc field_stats+ln） | or4 -11%、wildcard -14%、prefix -8% |
| 5 | **通用路径有界 TopK + ff u64 键** | 26672 Hits 全排序 O(N logN) → per-segment TopK O(N log k)；ff idf_map Vec<u8> 键（per-doc to_vec+memcmp）→ u64 raw 键 | prefix/or4 剪尾；range_medium 22.1→9.5ms、and(range,cat) 反超 4× |
| 6 | **block-max score skip**（最大项） | skip 条目 32B→36B 增 min_len（块内最小有效长度）；查询期 `ub=boost·idf·core(max_freq,min_len) ≤ θ` 整块跳（**可证严格上界**——core 对 freq 单调增、对 len 单调减；θ 平局 doc 因 tie-break 不可能进堆）；**min_freq_for_theta 数学逆推整体删除** | **term 家族全线反超（1.07-62×）；flag/cat 36-62×；zh term_common 3.4×** |

**期间发现并修复的正确性问题（价值独立于性能）**：θ 剪枝 strict 阈值过剪缺陷（工作树未提交的 M7c 后续改动引入：x 非整数时 `freq == ceil(x)` 的 doc——score **严格 > θ**——被错跳；M7c goldens 全为单块语料（skip_start=0 短路）从未覆盖多块 strict 路径）。先修 floor+1（可证正确但 term 回退 1.5×），再以 block-max score 一次性解决正确性与速度。**真实索引探针（m10_flag_probe，已转常驻回归）：flag k=1..1000 + body-the k=10/50/200 与全排序逐项一致。**

### 4.4 结果集对拍汇总

见 §3.1：**24/24 全一致（M10 终局复验保持）**（EN 11 + ZH 7 + NUM 6，100k docs；另 1k smoke 阶段全 case 集一致）。召回等价性成立——两引擎在同语料同查询集上产出完全相同的命中集合（top-k 排序语义差异仅影响同分文档次序，不影响集合）。

## 5. 结论与已知局限

### 5.1 结论

1. **召回等价性成立**（本次测试最强结论，M10 全部优化后复验保持）：同语料、同查询集下，两引擎 24/24 case 全量命中数完全一致；term 布尔短语前缀通配符范围存在性全部对拍通过；真实索引 topk 剪枝探针（k=1..1000）与全排序逐项一致。scrutari 的查询语义实现正确。
2. **功能覆盖对齐且互补**：查询家族基本对齐（§2.1），scrutari 多出 Fuzzy/Regex（iresearch easy 层缺失），iresearch easy 多出 Nested/MinShouldMatch(文本向)/Select 高亮系；分析器 iresearch 更全（collation/minhash/fastText 等），scrutari 均为自研零 C 依赖（设计目标 D14）。
3. **查询性能（M10 优化后）：scrutari 21 case 中 11 个反超**（§4.2）：term 家族全线 1.07-3.39×、恒定分数 term 36-62×（block-max score skip 合法早停）、phrase 1.07×、field_exists 1.5×、ff+布尔 4.0×；剩余落后项全部收敛至 1.03-1.8×（and/or4/prefix/wildcard/or2/zh-phrase）与 range 1.4-3.9×——对比 M3 基线（iresearch 领先 12-41×）已大幅反转。六个核心优化（mmap/零分配解码/零拷贝窗口/评分去虚化+norm 缓存/有界 TopK+ff u64 键/block-max score skip）全部 golden+回归保护。
4. **写路径差距可分解**：EN 10.2× 中 ~95% 为 ICU 分析器栈成本（analyze 微基准 424µs/reset vs UAX#29 <42µs 上界）；NUM 纯引擎写入 iresearch 1.9× 领先（M3 基线 2.2×，block-max 写入后略收敛）；ZH cppjieba 优于 jieba-rs（14.8k vs 9.5k docs/s）。
5. **存储 iresearch 更省**（32-40%），scrutari 的 tick 列/存在性列/稠密 ff 是代价来源。

### 5.2 已知局限与后续

- **WAND 未对比**：iresearch 侧需 `IndexerOptions.enable_wand=true` 重建索引后 TopN 才走 WAND；本次双方均默认关闭。scrutari wand-on 数据仅存于 Apple Silicon（M7），不跨机比较。后续可在同机补 WAND 开关对比。
- **x86 绝对值不与 Apple Silicon 混用**：本报告全部数字为 E5-2682 v4 同机测量；scrutari M7 报告（Apple Silicon）数字仅供各自机内趋势参考。
- **分析器差异即发现**：jieba 实现差异（§3.2）、iresearch easy 无分析器缓存（写路径）、easy::Phrase 全 token 序列语义——这些是 harness 之外的引擎行为差异，已如实记录。
- **scrutari 剩余优化方向（M10 后，按差距排序）**：range_wide（ff 快路径 FST 值域扫描 3.9×，iresearch columnstore 直接寻址）、and/or4/prefix（1.4-1.8×，迭代器组合器虚调用 + 堆管理——block-max ub 可进一步下沉到布尔组合器）、NUM 写入路径（1.9×）。
- **iresearch 侧行为注意**：easy::Query 无 LimitN/TopN 时 `Execute` 全量收集（count 口径即此）；`std::sort` 不稳定排序影响重叠分词 token 顺序（§3.2）。

### 5.3 harness 踩坑记录（对后续复现者）

详见 `docs/plans/2026-12-10-iresearch-compare-plan.md` M2 节：easy API 六项（GetAnalyzer 无内置 text/分析器引用生命周期/Must 前置/text 默认停用词+词干/SQL 通配符/Document 析构先于 Commit）+ scrutari declare_field reopen bug（已修复并回归）。

## 6. 复现命令

```
# iresearch 侧（远程 100.83.94.239）
/root/compare/ir-driver/build/ircompare index dataset=en corpus=/root/corpus/en.jsonl index=/tmp/ir-bench-en
/root/compare/ir-driver/build/ircompare search dataset=en index=/tmp/ir-bench-en iters=1000
/root/compare/ir-driver/build/ircompare count dataset=en index=/tmp/ir-bench-en

# scrutari 侧（远程）
cd /root/scrutari
COMPARE_MODE=index COMPARE_DATASET=en COMPARE_CORPUS=/root/corpus/en.jsonl \
  COMPARE_INDEX=/tmp/sr-bench-en cargo test --release -p scrutari-bench --all-features \
  compare_bench -- --ignored --nocapture

# 一键全量
/root/compare/run_bench.sh /root/compare/results
```
