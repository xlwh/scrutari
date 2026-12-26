# x86 主机整体性能验证：性能基线 + 热点归因 + 优化原型 A/B

- 日期：2026-12-26
- 主机：`192.168.1.93`（AMD Ryzen AI 9 HX 370，12C/24T，27GB RAM，Ubuntu 26.04，NVMe + /tmp tmpfs 14GB，rustc/cargo 1.101，governor=performance，boost=on，perf_event_paranoid=1）
- 代码：`add7239`（M9/M10：regex term queries + block-max skip pruning）+ 仅 bench crate 的 harness 扩展（见 §11）
- 原始数据：`docs/bench/2026-12-26-x86-baseline-raw/`（全部日志；原型补丁 `proto-all.patch` = 库源码 P1–P14（16 文件，+2867/-553；含 `scrutari-easy` 的 `open_mmap`/`wait_background_merge`），`bench-tests.patch` = 远端 bench/测试扩展（8 文件，+803/-27，含新增 `system_bench.rs`））
- 说明：同主机跨会话存在 ±15% 的时钟/频率波动（单会话内 1–3% 稳定）；**每批优化收益以同会话相邻 tag A/B 为准**（base-final→proto-final；p5-base→p5→p6→p7→p8→p9b→p10→p12b→p13→p14，P11 为微基准）。本地仓库源码保持基线；原型树在 `/tmp/scrutari-proto`（未提交），远端 `/root/work/scrutari-perf` 为 add7239 + 原型 + bench 扩展（未提交），完整补丁见 raw 目录。

## 1. 结论摘要

| 维度 | 基线（100k EN，默认 fs/tmpfs） | 备注 |
|---|---|---|
| 写入吞吐 | **~41k docs/s**（2.41–2.48s / 100k） | 20k commit；1M 线性 41.4k docs/s |
| 存储开销 | 371 B/doc（EN）/ 234（ZH）/ 75（num） | 单 100k commit 355 B/doc |
| 单查询 | 7µs（term rare-cat）～12.3ms（regex `th.*`） | 高频 term/or4/prefix/range 0.4–2.6ms |
| 1M / 50 段 | 查询放大 3–10x（段数效应） | 合并到 1 段后大幅回落，但 consolidate 66.6s/1M |
| 并发读 | mmap 23 线程 6.5x（8.7k qps）；fs 5.5x（5.2k qps） | 关闭 TrackingAlloc 后测得 |
| 冷启动首查 | 冷读 3.9–5.9ms（drop_caches），warm 0.2ms | 约 20x 惩罚，mmap 优于 fs |

**原型 A/B 结论（同会话 base-final → proto-final，159 tests 全绿、count 24/24 对拍一致）：**

| 原型 | 改动 | 实测收益 |
|---|---|---|
| **P1** FieldExists 早停 | `FieldExists` 直读 roaring docs 位图、跳过打分、凑满 top_k 即停 | `field_exists(num)` **738.5µs → 0.2µs**（~3700x；compare mmap 654.7µs→0.2µs）；1M 7.3ms→0.2µs |
| **P2** terms_matching FST 流式求交 | 用 `fst.searcher.search(prefix 包装的 automaton)` 取代 `fst.range().ge(prefix)` 全量线性扫描 | `wildcard(qu_ck)` **148.7→100.7µs（-32%）**；`prefix(go*)` 753→692µs（-8%）；e2e regex_qu/th 各 -7~8% |
| **P3** Standard 分析器 ASCII 快路径 | ASCII 段跳过 NFC/去音标，用 `to_ascii_lower/upper`（与 Unicode 路径逐字节等价） | EN 写入 **2.41s → 1.89s（41.5k→53k docs/s，+28%）**；ZH 不变 |
| **P3a** range fastpath 去 SipHash/去 alloc | `idf_map` 换 u64 乘法 hasher；`TermsBlockCache::find_meta` 副本返回 + 块内顺序游标 | EN `range(10k..20k)` **1775→1138µs（-36%）**；num `range_medium` **-41%**、`range_wide` **-40%**、`range_narrow` -18%；`and(range,cat=a)` -39%；e2e range 2.61ms→1.94ms（-26%） |
| **P4c** WAND 重写 | 槽位 `Ent{idx,doc,ub}` 12B 热数组 + 有序索引 + 避免每轮排序搬运 `TermLeaf` | 原 WAND 在 EN or4 上比 off **慢 19–24%**；P4c 变为比 off **快 5–8%**（compare 987→749µs，-24%；e2e 1491→1121µs，-25%）；ZH or2 与原版持平（2890 vs 2871µs），e2e wand=on 约 3004 vs off 3284µs |

**第二轮原型 A/B 结论（同会话 p5-base → p5 → p6 → p7 → p8；161 tests 全绿、count 21/21 对拍一致）：**

| 原型 | 改动 | 实测收益（相邻 tag 同会话） |
|---|---|---|
| **P5** 并集执行引擎 + postings 惰性解码 + phrase leapfrog | `Disjunction` 小 k 扁平数组/大 k 紧凑 UNode 堆原地替换；新增具体类型 `TermUnion`（去 `dyn`/子项 Box）；`search_union_topk` 并集 top-k 专用路径（Or/Terms/Prefix/Wildcard/Fuzzy/Regex）；postings pos/pay 首次访问才解码整块；`terms_matching_metas` 块缓存零 term 克隆；Phrase followers 去虚化 + leapfrog seek | compare mmap：EN or4 **803→548µs（-32%）**、prefix **683→438（-36%）**、phrase 190→146（-23%）、and 249→184（-26%）；ZH or2 **3141→1596（-49%）**、probe_term -9%、probe_phrase_t -9%；e2e EN: term_common 916→530（-42%）、regex(th.*) **11569→7129（-38%）**、prefix -30%、or4 off -23%；e2e ZH or2 **3275→1750（-47%）** |
| **P6** range 剩余块解码与 FST 流开销 | `TermsReader::read_block_bytes`/`visit_block` 零分配遍历；`ff_range_fastpath` 改为 FST 一次定位起点块 + 顺序块扫描（不再 FST 逐 key 回调）；`idf_map` 换 `HashMap<u64,f32,U64Build>` 预计算权重并预估容量 | compare mmap：EN range **1151→574（-50%）**；num range_medium **1477→900（-39%）**、range_wide **2189→804（-63%）**、and(range,cat) **725→419（-42%）**；e2e EN range 1959→1388（-29%） |
| **P7** 写路径 hasher/分配 | `FieldBuf.terms` SipHash→FxHash；`add_token` 命中零分配；`add_occurrence`/bounds 惰性 push；StandardStream 缓冲复用 + **ASCII UAX#29 惰性分词**（免 `split_word_bounds`/segments Vec，3000 随机串等价 fuzz 测试） | write-only EN **1.879→1.489s（53.2k→67.2k docs/s，+26%）**；相对最初基线 2.41s 累计 **+62%**；ZH write 2.268→2.248s、peak alloc 140→133MB；查询无回退 |
| **P8** 段数自动合并 + 合并吞吐 | `AutoMergePolicy`（commit 尾部触发，段数>阈值时合并最小批段，循环至阈值内）+ `IndexOptions.auto_merge`；`merge_segments` k 路归并 term 流；**修 merge §4 三处放大**：stored 仅克隆命中 doc（原每次克隆整块 32 doc）、stored 解码每 doc 1 次（原 fields² 次）、fastfield 整列顺序解包（原 per-doc `col.get` 每次重解 1024 值块+读盘）、tail varint 一次读入 | 50 段(2k/段) 100k consolidate **38.4→2.82s（13.6x）**；1M/50 段 **66.6→30.1s（2.2x，现瓶颈为 postings 重编码 27.4s）**；auto-merge 下 100k×50 commit：写 1.60→5.46s（+3.8s）、段 50→8；查询（mmap）：term(the) 1774→877µs（-51%）、phrase 468→172（-63%）、prefix 783→444（-43%）、regex 8799→6350（-28%）、or4 -19%；fs 下 or4 -56%、phrase -64%；全量 1 段：term(the) 218µs（8x）；P8 附带收益 e2e EN range 1390→597µs（-57%，tail 批量读） |

**第三轮原型 A/B 结论（同会话 tag 链 p8 → p9b → p10 → p12b → p13 → p14 + P11 微基准；163 tests 全绿、count 21/21 对拍一致）：**

| 原型 | 改动 | 实测收益（相邻 tag 同会话） |
|---|---|---|
| **P9** 并集 block-max WAND + 单叶 top-k + regex 自动机复用 | `TermLeaf` 块上界 `(blk_last, ub)`（skip 条目 `(max_freq, min_len)` × scorer 单调上界）；`wand::leaf_topk` 单叶整块跳过；`wand::union_wand_topk` 多叶 BM25 BMW（窗口 `w=min blk_last`，前缀 Σub<θ 整段 seek，emit 时 Σub≤θ 跳过打分）；`PreparedQuery` 缓存 `Arc<RegexAutomaton>` 跨段/多次搜索复用 | p8→p9b：e2e EN `regex(qu.*ck)` **646→215.5µs（-66.6%）**、`regex(th.*)` **7017→5441（-22.5%）**；compare `wildcard(qu_ck)` **94.5→68.9（-27.1%）**；ZH `term_common` **365→234（-36%）**（单叶 leaf_topk 整块跳过）；2 叶并集回退 `TermUnion` 见 §9.1 |
| **P10** merge §3 重编码 + fs `ByteWindow` 读放大 | merge 用 k 路最小堆 `Head` 归并、堆顶 term move 免 clone、`PostingBuf::with_capacity(Σdocs, Σfreq)` 预分配、`TermIter` 块缓存；`ByteWindow::with_cap` 按 term meta 估计读取上限（原固定 256KB：小 term pread+清零放大 1e4 倍） | 1M/50 段 consolidate **30.2→6.53s**（相对基线 66.6s 累计 10.2x）；fs e2e：term_medium -36.5%、term_rare -44.8%、and -41.1%、or4 -36.6%、phrase **-54.0%**、prefix -33.2%、regex(qu.*ck) -32.1%；mmap compare 不变（raw 零拷贝不受窗口影响） |
| **P11** FastField `get()` 块缓存 | `FfGetCache`：2 槽原始块缓存 + 只解目标 128 值 chunk + 尾块 varint 解析值缓存（原每次 3 次 Vec 分配 + 整块 1024 值解码 + read_at） | 微基准（`bench_system_ffget`，ns/op）：fs 顺序 371.6→**53.0**（7.0x）、随机 391.6→189.6（2.1x）；mmap 顺序 259.7→**52.6**（4.9x）、随机 261.8→**75.3**（3.5x） |
| **P12** phrase 位置解码 + varint/skip 缓存 + lead 选择 | varint 单字节快路径（`#[inline(always)]`）；skip 数组整块缓存；位置块融合解码（varint 直写复用缓冲 + 原地前缀和）；PhraseIterator `(leaf, delta)` 偏移匹配 + lead 取 `docs_count` 最小词 | p10→p12b：compare mmap EN `term_common` **-28.4%**、`term_medium` -26.9%、`term_rare` -24.1%、`wildcard` -21.8%、`phrase` -8.8%、`and` -3.5%；ZH `term_common` **-30.7%**、`term_rare` -26.9%、`probe_term` -26%、`phrase` -6.3%；e2e EN/ZH term_* -12~-16%、zh phrase -4.8% |
| **P13** term 块 LRU + `EasyIndex::open_mmap` | `SegmentReader` 每 reader LRU 缓存解码后的 term 块（cap 48，`Arc<TermBlockView>`，miss 锁外解码）；term_info/term_seek_ge/terms_matching* 全走缓存；`EasyIndex::open_mmap` + 往返测试 | p12b→p13：compare mmap EN `term_medium` **-14.3%**、`term_rare` **-24.5%**、`wildcard` **-24.3%**、`phrase` **-19.0%**、`or4` -7.5%、`and` -7.4%、`prefix` -4.9%；ZH `term_rare` -13.4%、`probe_term` -15%/-12%；e2e EN `term_rare` -23.9%、`phrase` -19.9%、`or4(on)` -16.2%；fs A/B：term_medium -18.0%、prefix -16.2%、wildcard -25.2% |
| **P14** 读路径 RwLock + 后台异步 auto-merge | term 块 LRU 与 ff `get()` 缓存改 `parking_lot::RwLock`（命中只持读锁，LRU 命中不动顺序，锁不跨 IO）；`AutoMergePolicy.background`：commit 只触发后台单线程 `bg_merge_once`（commit_lock 内 guard 旧段 → 锁外 merge → 回锁校验 version/doc_count 未变再原子替换 meta）、`wait_background_merge`/Drop join | 并行读 p13→p14 持平（fs 16T 17.4k→17.1k qps，mmap 17.7k 持平）；auto-merge 100k×5 commit（2 万/段，max_segs=2）：同步写 **2.795s→后台 1.591s（-43%，62.9k docs/s）**，wait 后同为 1 段；p13→p14 查询全套 ±1~3% 噪声 |

**累计（base-final → p14，同 harness；跨会话但幅度远超 ±15% 波动）：** compare mmap EN term_common 1056→333（-68%）、or4 831→502（-40%）、phrase 201→112（-44%）、prefix 753→430（-43%）、wildcard 149→42（-72%）、range 1775→581（-67%）、field_exists 655→0.2µs（-100%）；ZH or2 3318→1604（-52%）、term_common 287→151（-47%）、phrase 732→616（-16%）；num range_medium 2474→897（-64%）、range_wide 3652→796（-78%）；e2e fs EN term_common 1090→406（-63%）、phrase 391→117（-70%）、prefix 989→414（-58%）、regex(th.*) 12454→4713（-62%）、regex(qu.*ck) 713→124（-83%）、range 2607→618（-76%）；write-only 2.408→1.487s（+62% 吞吐）。

**仍值得继续的方向（P9–P14 后）：** ① `regex(th.*)` e2e 仍 ~4.7ms、1M 量级最重（FST regex 词表流+大并集仍是主体；已做自动机复用与 BM25 BMW，可继续做 regex 自动机与 FST 交集/稀疏前缀剪枝）；② 1M 全量 consolidate 已降至 ~6.5s（原 66.6s），剩余为 postings 重编码与落盘，可做无删除段直搬/COW；③ fs 目录仍无跨查询块缓存（term 块 LRU 已缓存解码结果，但 postings/stored 仍每次 pread，mmap 默认切换或 FsDirectory 块缓存可再拿 fs→mmap 差距）；④ merge 后台线程当前每 writer 单线程、无 tiered 策略，可按层/按配额调 `max_segments`/`max_merge_docs`；⑤ 1M 大规模下的压力回归与长稳（当前 A/B 以 100k 为主）。

## 2. 口径与方法

- 数据集：`scrutari-bench` 内置确定性生成器（EN 英文多字段、ZH 中文、num 数值；字段/分布见 `crates/scrutari-bench/src/corpus.rs`）；100k 默认，1M 用 `BENCH_N=1000000`。
- 写路径：`e2e_bench::bench_en/zh/numeric_100k`（每次 20k 文档 commit，默认 tmpfs；落盘对照放 `/root/work/scrutari-perf-results/idx-en-100k`）。
- 查询 e2e：同一测试中 write 后跑 100 iters，fs（FsDirectory）口径；`compare_bench` 为与 iresearch 对齐的 300 iters 口径（mmap/fs 两种目录，`Q` 行 p50/p99/min/mean，`T` 行为命中数）。
- 1M/段数/consolidate/open/冷读/并发：新增 `crates/scrutari-bench/src/system_bench.rs`（`SYS_MODE/SYS_KIND/SYS_THREADS/SYS_ITERS/SYS_ONLY` 等 env）。
- perf：`perf record -F 999~1999`，按 case 隔离（`BENCH_ONLY` / `COMPARE_ONLY` / `SYS_ONLY`）。
- 正确性：`cargo test --workspace --all-features`（163 tests 全绿，含新增 MVCC snapshot 测试、system_bench 非 ignored 项、auto-merge 同步/后台集成测试、MMAP 打开测试）；`COMPARE_MODE=count` 三个数据集命中数与基线完全一致（base-final 24/24；p5 起口径 21/21，各轮均对拍一致）。

## 3. 基线：写路径与存储（100k，默认参数）

| 数据集 | 写入耗时（3 轮） | 吞吐 | 存储 | peak alloc（写阶段） |
|---|---|---|---|---|
| EN 100k | 2.448 / 2.425 / 2.475s | 40.4–41.2k docs/s | 35MB / 371 B/doc | 115.1MB |
| ZH 100k | 2.299–2.345s | 42.7–43.5k docs/s | 22MB / 234 B/doc | 140.2MB |
| num 100k | 0.337–0.341s | 293–297k docs/s | 7MB / 75 B/doc | 31.5MB |
| EN 1M（50 段） | 24.134s | 41.4k docs/s（线性） | 353MB / 371 B/doc | 526.0MB |
| ZH 1M | 21.791s | 45.9k docs/s | 223MB / 234 B/doc | 535.9MB |
| num 1M | 3.518s | 284k docs/s | 71MB / 75 B/doc | 93.4MB |

- **commit 粒度**：EN 100k 单次 commit（100k）耗时 2.534s ≈ 20k×5（2.448s），但 peak alloc 354MB（3x）、存储 355 B/doc；20k commit 更均衡。
- **磁盘 vs tmpfs**：NVMe 写 EN 2.526s vs tmpfs 2.448s（+3%），num 0.388s vs 0.341s（+14% 但绝对值小）→ 写路径 **CPU 受限**，非 IO 受限。

## 4. 基线：查询（100k）

### 4.1 e2e（fs，p50，round1–3 稳定区间 + base-final）

| 查询 | EN | 查询 | EN |
|---|---|---|---|
| term_common(body:the) | 1.09–1.10ms | prefix(go*) | 0.98–0.99ms |
| term_medium(body:people) | 0.197–0.200ms | range(num 10k..20k) | 2.56–2.61ms |
| term_rare(body:tundra) | 0.127ms | field_exists(num) | 0.738ms |
| and(people,world) | 0.414–0.419ms | term(cat:news) | 7µs |
| or4(wand=off) | 1.16–1.20ms | regex(qu.*ck) | 0.707–0.713ms |
| or4(wand=on) | 1.29–1.49ms（比 off 慢 12–24%） | regex(th.*) | 12.3–12.5ms |
| phrase(quick brown) | 0.383–0.391ms | | |

| ZH 查询 | p50 | num 查询 | p50 |
|---|---|---|---|
| zh term_common(数据) | 0.318–0.324ms | range_narrow(100..200) | 1.10ms |
| zh term_rare(基因组) | 0.225ms | range_medium(0..10000) | 3.03–3.09ms |
| zh or2(数据,系统) wand=off | 3.40–3.42ms | range_wide(1000..1e6) | 4.30ms |
| zh or2 wand=on | 3.01–3.07ms（-8~11%） | field_exists(val) | 0.72ms |
| zh phrase(全文索引) | 0.89–0.91ms | and(range,cat=a) | 1.79–1.84ms |

### 4.2 compare 300 iters：mmap vs fs（r1 p50）

| 查询 | mmap | fs | fs/mmap |
|---|---|---|---|
| EN term_common | 865µs | 901µs | 1.04x |
| EN term_medium | 143µs | 194µs | 1.36x |
| EN term_rare | 79µs | 126µs | 1.59x |
| EN and(people,world) | 252µs | 399µs | 1.58x |
| EN or4 | 805µs | 1526µs | 1.90x |
| EN phrase | 193µs | 373µs | 1.93x |
| EN prefix | 737µs | 973µs | 1.32x |
| EN wildcard | 146µs | 214µs | 1.47x |
| EN range | 1764µs | 2578µs | 1.46x |
| EN field_exists | 727µs | 727µs | 1.00x（纯 bitmap 扫描） |
| ZH or2 | 3132µs | 3548µs | 1.13x |
| ZH phrase(倒排结构) | 687µs | 1253µs | 1.82x |
| num range_narrow | 553µs | 1120µs | 2.02x |
| num range_medium | 2452µs | 3044µs | 1.24x |
| num range_wide | 3661µs | 4252µs | 1.16x |

fs 慢的根因：`FsDirectory` 每 block 做 `pread` 拷贝进 256KB ByteWindow，每次查询重复读；mmap 直接映射零拷贝（解码/union 部分不受影响，故 term_common 仅 1.04x，而 IO 占比高的 or4/phrase 达 ~1.9x）。

## 5. 基线：1M 规模、段数、consolidate、冷启动、并发

### 5.1 1M（50 段，fs）

| 查询 | 50 段 | 合并为 1 段 | 加速 |
|---|---|---|---|
| EN term(the) | 10.15ms | 3.04ms | 3.3x |
| EN term(tundra) | 1.97ms | 65µs | 30x |
| EN or4 | 14.8ms | 7.7ms | 1.9x |
| EN phrase | 6.15ms | 2.04ms | 3.0x |
| EN prefix(go*) | 11.3ms | 6.69ms | 1.7x |
| EN regex(th.*) | 116ms | 110ms | 1.05x（词表扫描主导） |
| EN range(num) | 27.4ms | 6.74ms | 4.1x |
| EN field_exists | 7.37ms | 7.0ms（P1 后 0.2µs） | — |
| ZH term_common | 4.70ms | — | — |
| ZH or2 | 34.6ms | — | — |

- **consolidate 1M**：50 段 → 1 段，耗时 **66.6s（~15k docs/s，比写慢 ~2.4x）**。无自动合并：段数随 commit 线性增长，每查询固定开销 ~ 段数 ×（每段 term 查找 + 迭代器推进 + 合并堆），建议引入写侧自动 tier/后台 merge 策略（见 §6）。
- 1M EN 进程 RSS ~616MB（含 1M 内存语料）；写 peak alloc 526MB。

### 5.2 打开与冷读（100k 盘上索引）

| 项 | fs | mmap |
|---|---|---|
| EasyIndex open（warm） | 0.13–0.14ms | 0.13ms |
| searcher open（中位） | 0.37ms | 0.72ms |
| 冷读（drop_caches）首查 term(people) | 11.29ms | 5.02ms |
| 冷读首查 or4 | 14.18ms | 8.51ms |
| 冷读首查 phrase | 4.18ms | 5.13ms |
| warm p50（同一查询） | 0.30 / 2.15 / 0.85ms | 0.14 / 0.80 / 0.20ms |

冷启动首查有 20x 量级惩罚（缺页 + 块加载）；mmap 首查整体优于 fs（除 phrase 首次 touch 多页略高）。

### 5.3 并发读扩展（100k EN，6 查询 mix，每线程 100 轮，校验和一致）

| 线程 | fs qps（扩展比） | mmap qps（扩展比） |
|---|---|---|
| 1 | 958（1.0x） | 1331（1.0x） |
| 2 | 1763（1.84x） | 2420（1.82x） |
| 4 | 2627（2.74x） | 4158（3.12x） |
| 8 | 3733（3.90x） | 5916（4.44x） |
| 12 | 4500（4.70x） | 7370（5.54x） |
| 16 | 4702（4.91x） | 7502（5.64x） |
| 23 | 5232（5.46x） | 8665（6.51x） |

- 注意：`metrics.rs` 的 TrackingAlloc 全局原子计数会人为压制多线程扩展（初测 23 线程仅 4.2x）；并发测量已用 `ALLOC.set_enabled(false)` 关闭（生产不受此影响，仅 bench 口径需注意）。
- `IndexReader` 快照读 Send+Sync、无锁并发正确（MVCC 测试：旧 reader 写后仍读旧值，新 reader 见新值）。

### 5.4 Codec 微基准（128-doc blocks，delta）

| 编码 | dense 编码/解码 | sparse 编码/解码 |
|---|---|---|
| varint | 0.91 / 0.86 ns/val（8.00 bits） | 0.59 / 0.61 ns/val（8.00 bits） |
| stream-vbyte | 1.06 / 3.97 ns/val（10.10 bits） | 1.06 / 4.10 ns/val（10.12 bits） |
| bitpacking | 0.13 / 0.22 ns/val（3.06 bits） | 0.14 / 0.22 ns/val（6.06 bits） |

## 6. perf 热点归因（基线）

写路径（EN write-only）：NFC decompose/recompose **~22%**、`unicode_segmentation` ~5.7%、malloc/free/realloc ~22%、`FieldBuf::add_token` 5.2%、`RandomState` SipHash(Vec<u8>) ~7%、`PostingBuf::add_occurrence` 3.4%、`flush_block` 2.9%。

| 查询 | 主要热点 |
|---|---|
| term_common | `decode_next_block` 30.8% + varint 19.9% + Vec push 13.2% + skip 12% + zero_copy 3.5% |
| or4 / prefix / zh or2 | `Disjunction::advance` 25–31%、`search` 自耗 ~20%（TopK 内联）、`BinaryHeap` pop 9–13%、decode/advance |
| WAND（原实现） | sort / insertion_sort_shift_left / memmove **~54%** |
| range | `TermsBlockCache::find` 17%、memcmp 10%、`TermsReader::block` 7.6%、SipHash 11%、malloc/free 12%、`FfRangeIterator::advance` 16% |
| field_exists | `search` 自耗 44% + roaring `Iter::next` 34% |
| phrase | `check_current` 19%、seek 16%、`PostingsIter::seek` 14%、advance 14%、decode 17% |
| 1M prefix(go*) | Disjunction 29.5% + search 20.6% + heap pop 13.1% + decode 10% + advance 17.5% |
| 1M regex(th.*) | Disjunction 25% + decode 23% + heap pop 14.6% + varint 10.6% |
| 1M regex(qu.*ck) | search 26% + postings advance/decode/TermLeaf advance ~45% + regex_automata 3% |
| 1M phrase | `check_current` 19.5% + decode 17.4% + seek 30% |

## 7. 优化原型：实现方式与同会话 A/B 结果

所有原型在 `/tmp/scrutari-proto` 编辑，rsync 到远端 `/root/work/scrutari-perf` 编译；验证后已还原远端源码，补丁保存在 `docs/bench/2026-12-26-x86-baseline-raw/proto-all.patch`。每组原型都跑：`cargo test --workspace --all-features`（159 tests 通过）+ `COMPARE_MODE=count` 对拍。

### P1 FieldExists 早停（`search/mod.rs`）
在 `search()` 顶层匹配 `Query::FieldExists { field }`，直接遍历各 segment 的 `field_exists_docs` roaring 位图，跳 `is_masked`，`Hit.score = 0.0`（与基线恒定 0 分一致），凑满 `top_k` 即停。
- e2e EN fs：738.5µs → **0.2µs**；compare mmap：654.7µs → 0.2µs；1M 段：7.3ms → 0.2µs。
- 注意：仅顶层 `FieldExists`；嵌套在 And/Or 内仍走原路径（可后续递归改写）。

### P2 terms_matching FST 流式求交（`index/segment_reader.rs`）
新增 `FieldPrefixedAutomaton`（先消费 4B field_id 前缀再代理用户 automaton），`terms_matching` 改用 `fst.search(wrapped).into_stream()`，替换原 `fst.range().ge(prefix)` 线性扫描 + 手动 accept。
- compare mmap EN：`wildcard(qu_ck)` **148.7→100.7µs（-32%）**、`prefix(go*)` 753→692µs（-8%）；e2e regex(qu.*ck) 713→659µs、regex(th.*) 12.45ms→11.47ms。
- 说明：prefix/regex 的大头仍在 union/postings 执行（见 §8），P2 主要收益在 automaton 过滤类（wildcard）并清除了 FST 线性扫描隐患；1M prefix 6.69→6.56ms（-2%）。

### P3 Standard 分析器 ASCII 快路径（`analysis/standard.rs`）
`process_term` 对 `seg.is_ascii()` 直接 `to_ascii_lowercase/uppercase/原样`，跳过 `seg.nfc()` 与 `accent=false` 的 NFD 去音标。等价性：ASCII 无组合字符，NFC/去 NonspacingMark 均为恒等；Unicode `to_lowercase/to_uppercase` 在 ASCII 上与 `to_ascii_*` 逐字节相同。
- 同会话 A/B：EN 100k 写入 **2.41–2.43s → 1.88–1.89s（41.2k→53.0k docs/s，+28%）**；ZH 不变（非 ASCII 路径）；存储字节数不变（371 B/doc）。

### P3a range fastpath 去 SipHash / 去 alloc（`search/multi.rs` + `index/segment_reader.rs`）
1. `idf_map` 从 `HashMap<u64,u32>`（SipHash）换为自定义 u64 乘法 hasher `U64Build`（perf 中 hash ~11%+rehash ~3%）。
2. `TermsBlockCache::find`（线性 find + `TermEntry` clone 含 `Vec<u8>` 分配）改为 `find_meta`：返回 `TermMeta` 拷贝（零分配），块内顺序游标（FST 流按 key 升序、块内 term 升序，游标只前进）。
- 同会话 A/B（compare mmap）：EN `range(num 10k..20k)` **1775→1138µs（-36%）**；num `range_narrow` 557→454µs（-18%）、`range_medium` 2474→1466µs（**-41%**）、`range_wide` 3652→2206µs（**-40%**）、`and(range,cat=a)` 1207→733µs（**-39%**）；e2e EN fs range 2.61ms→1.94ms（-26%）。
- 剩余热点（`proto-final/perf-range-wide.txt`）：fst `Stream::next` 15.6%、`FfRangeIterator::advance` 14.0%、`TermsReader::block` 10.2%、malloc/free/cfree ~32%、`find_meta` 7.2%、hashbrown rehash 6.9%。下一轮：块解码池化（复用缓冲、跳过每 term 小 Vec）/预 reserve、range 内单值唯一时省 idf_map。

### P4c WAND 重写（`search/wand.rs`）
原实现每轮 `es.sort_by_key(doc)` 搬运 `(TermLeaf, f32)`（perf ~54% memmove）。P4c：
- 槽位 `slots: Vec<TermLeaf>` 不动；热数据 `ents: Vec<Ent{idx, doc, ub}>`（12B，按 doc 有序，`ub` 随条目缓存）— pivot 扫描/候选选择只碰热数组，仅在 advance/seek/score 时按 idx 间接访问 TermLeaf；
- 复用 `scratch: Vec<Ent>` 避免每轮分配；prefix 推进用 drain+partition_point+insert；候选选择用 `>=` 保持与原实现 tie-break（最后一个最大 UB）一致。
- 迭代过程：v1 因 `order.drain(..m).collect()` 每轮分配，使 zh or2 反而慢 20%；v2 复用 scratch 修复分配；v3 把入参槽位索引化省掉大结构排序；v4 把 `ub/doc` 放入 Ent 热数组，修掉 zh 的 CPI 回退（indirection 导致）。最终版：
  - compare mmap EN or4：WAND=on **987→749µs（-24%）**；off 831→810µs。同会话 e2e EN：wand off 1188µs / on **1121µs（-5.7%）**（基线为 off 1202 / on 1491，on 反而 +24%）。
  - ZH or2：compare wand on 2871→2890µs（持平）；e2e wand on **3004µs vs off 3284µs（-8.5%）**，与基线 on（3067）基本持平。
- 结论：WAND 剪枝对多高频词有效，但必须避免每轮排序/分配；后续应做 per-segment block-max WAND / BMW（详见 §8.6；P9 已实现单叶 block-max 与多叶 BMW，见 §9.1）。

### 7.1 同会话完整对拍表（base-final → proto-final，p50 µs）

write-only EN：`2.408s (41.5k docs/s) → 1.881s (53.2k docs/s)`，+27.9%。

| compare（mmap，300 iters） | 基线 | 全部原型 | 变化 |
|---|---|---|---|
| EN term_common(body:the) | 1056.0 | 891.1 | -15.6% |
| EN term_medium | 146.7 | 141.3 | -3.7% |
| EN term_rare | 81.1 | 78.7 | -3.0% |
| EN and(people,world) | 269.3 | 251.4 | -6.6% |
| EN or4（WAND off） | 830.7 | 809.6 | -2.5% |
| EN or4（WAND on） | 987.4 | 748.7 | **-24.2%** |
| EN phrase(quick brown) | 200.7 | 191.0 | -4.8% |
| EN prefix(go*) | 753.4 | 691.8 | -8.2% |
| EN wildcard(qu_ck) | 148.7 | 100.7 | **-32.3%** |
| EN range(num 10k..20k) | 1775.2 | 1137.8 | **-35.9%** |
| EN field_exists(num) | 654.7 | 0.2 | **-99.97%** |
| EN term(cat:news) | 4.8 | 4.5 | -6.3% |
| ZH term_common(数据) | 286.7 | 272.4 | -5.0% |
| ZH or2（off） | 3318.2 | 3214.0 | -3.1% |
| ZH or2（WAND on） | 2870.7 | 2889.8 | +0.7%（持平） |
| ZH phrase(倒排结构) | 731.7 | 690.0 | -5.7% |
| ZH probe_phrase_t | 1091.0 | 1017.5 | -6.7% |
| num range_narrow | 556.7 | 453.7 | -18.5% |
| num range_medium | 2473.8 | 1465.6 | **-40.8%** |
| num range_wide | 3652.0 | 2206.4 | **-39.6%** |
| num field_exists(val) | 726.9 | 0.2 | **-99.97%** |
| num and(range,cat=a) | 1206.8 | 732.7 | **-39.3%** |

e2e（fs，100 iters，p50 µs）：

| 查询 | 基线 | 全部原型 | 变化 |
|---|---|---|---|
| EN term_common | 1090.2 | 938.3 | -13.9% |
| EN or4（off） | 1202.5 | 1187.7 | -1.2% |
| EN or4（WAND on） | 1491.1 | 1121.2 | **-24.8%** |
| EN range | 2606.7 | 1940.1 | **-25.6%** |
| EN field_exists | 738.5 | 0.2 | **~-99.97%** |
| EN regex(qu.*ck) | 713.1 | 658.8 | -7.6% |
| EN regex(th.*) | 12453.7 | 11469.2 | -7.9% |
| EN prefix | 988.7 | 1455.0* | *该轮出现瞬时干扰（min 934µs / p99 1736µs）；P2 同会话实测 985→924µs，compare mmap -8.2% 更稳定 |
| ZH term_common | 319.1 | 315.7 | -1.1% |
| ZH or2（off） | 3421.9 | 3283.8 | -4.0% |
| ZH or2（WAND on） | 3066.7 | 3004.0 | -2.0%（+wand on 比 off -8.5%） |
| ZH phrase(全文索引) | 911.5 | 867.6 | -4.8% |

## 8. 第二轮优化原型：P5–P8（实现方式与同会话 A/B）

沿用同一工作流：本地 `/tmp/scrutari-proto` 编辑 → rsync 到远端 → `cargo test --workspace --all-features`（161 tests，含新增 ASCII 等价 fuzz、auto-merge 集成测试）→ release bench → 同会话 `run_suite.sh`（compare 300 iters en/zh/num + wand1、count、e2e en/zh、write-only）→ 相邻 tag A/B。每轮计数对拍 21/21 一致。

### 8.1 P5 并集执行引擎 + postings 惰性解码 + phrase leapfrog

- `search/iterator.rs`：`Disjunction` 重写（k≤8 用扁平数组线性扫；大 k 用紧凑 `UNode{doc,idx}` 小顶堆原地替换根 `sift_down`，无每轮排序/分配）；新增具体类型 `TermUnion<'a>`（`Vec<TermLeaf>` 直接实现 `DocIterator`，去掉 `Box<dyn>` 与每子项 Box）。
- `search/mod.rs`：并集 top-k 专用路径 `search_union_topk`（Or/Terms/Prefix/Wildcard/Fuzzy/Regex 且 top_k 有限、有 scorer），`build_union_leaves` 直接构造叶子；Prefix/Wildcard/Fuzzy/Regex 用 `terms_matching_metas`（块缓存游标、零 term 克隆）替代逐 term 克隆 Vec。
- `formats/postings.rs` + `common/varint.rs`：positions/offsets 惰性解码——`skip_var_u32_slice` 只登记块偏移，首次 `positions()/offsets()` 才解整块；新增 `positions_and_offsets()` 供 merge 同时借用。
- `search/multi.rs`：`PhraseIterator` followers 改 `Vec<TermLeaf>`（去虚化），新增 `scan()` leapfrog（follower 超前则 lead.seek）。

同会话 p5-base → p5（p50 µs）：

| compare mmap（300 iters） | p5-base | p5 | 变化 |
|---|---|---|---|
| EN term_medium | 139 | 126 | -9.4% |
| EN and(people,world) | 249 | 184 | -26.1% |
| EN or4(fox,dog,river,night) | 803 | 548 | **-31.8%** |
| EN phrase(quick brown) | 190 | 146 | -23.2% |
| EN prefix(go*) | 683 | 438 | **-35.9%** |
| EN wildcard(qu_ck) | 101 | 95 | -5.9% |
| ZH or2(数据,系统) | 3141 | 1596 | **-49.2%** |
| ZH probe_term(全文) | 170 | 154 | -9.4% |
| ZH probe_phrase_t | 1006 | 911 | -9.4% |
| ZH phrase(倒排结构) | 686 | 656 | -4.4% |

e2e（fs，100 iters）：EN term_common 916→530（**-42%**）、or4 off 1170→905（-22.6%）、phrase 376→335（-10.9%）、prefix 941→661（-29.8%）、regex(qu.*ck) 649→659（+1.5% 噪声）、**regex(th.*) 11569→7129（-38.4%）**、and 396→333（-15.9%）；ZH or2 off 3275→1750（**-46.6%**）、or2 on 3000→2052（-31.6%）、term_common 313→280（-10.5%）、phrase 876→861（-1.7%）。

### 8.2 P6 range 剩余块解码与 FST 流开销

- `formats/terms.rs`：`TermsReader::read_block_bytes`/`num_blocks`/`visit_block`（零分配遍历块内 term，复用调用方缓冲）；`SegmentReader::terms_read_block`/`terms_num_blocks`。
- `search/multi.rs`：`ff_range_fastpath` 改为 FST 一次定位起点块 → 顺序块扫描（不再逐 key FST 回调 + 重复块解码）；`idf_map` 改 `HashMap<u64,f32,U64Build>` 预计算 per-value 权重（BM25: idf*(k1+1)；TfIdf: idf）并预估容量；`FfRangeIterator` 直读 norm 切片。
- 同会话 p5 → p6：compare mmap EN range **1151→574（-50.1%）**；num range_medium **1477→900（-39.1%）**、range_wide **2189→804（-63.3%）**、and(range,cat=a) **725→419（-42.2%）**；e2e EN range 1959→1388（-29.1%）。其余查询 ±1%。

### 8.3 P7 写路径 hasher 与分配

- `index/mod.rs`：`FieldBuf.terms` 默认 SipHash → 自实现 `FxHashBuild/FxHasher`；`add_token` 先 `get_mut(&[u8])` 命中零分配；`add_occurrence`/`merge_doc` 的 pos/off bounds 按特征惰性 push。
- `analysis/standard.rs`：`reset` 复用 text 缓冲；新增 `ascii_next_word`（精确复刻 UAX#29 ASCII 规则：alnum/underscore 连写、`.`/`'` 字母-字母或数字-数字、`:` 字母-字母、`,`/`;` 数字-数字、丢弃无 alnum 段），纯 ASCII 文本免 `split_word_bounds`/segments Vec；`next()` 写入复用 `token.term` 缓冲；新增 `test_ascii_fast_path_matches_unicode_segmentation`（含 3000 随机串 fuzz）。
- 同会话 p6 → p7：write-only EN **1.879→1.489s（53.2k→67.2k docs/s，+26.1%）**，相对最初基线 2.41s 累计 **+62%**；e2e EN write 同值；ZH write 2.268→2.248s、peak alloc 140.2→133.1MB；查询无回退。

### 8.4 P8 段数自动合并与合并吞吐

背景：50 段时查询放大严重（100k 50 段 mmap term(the) 1.77ms，1 段 0.22ms；fs 下 or4 5.57ms vs 0.75ms）。直接把 commit 尾部接上合并时发现 merge 本身极慢（100k/50 段 38.4s），先定位并修复 merge §4 三处放大：

| merge 瓶颈（100k/50 段 2k/段） | 修复前 | 修复后 |
|---|---|---|
| fastfield：per-doc `col.get` 每次重解 1024 值块 + read_at（另 tail varint 逐字节 read_at） | **33.3s** | 进入 doc 循环前整列 `iter_values` 缓存 + tail 一次读入 → **0.07s**（step4 含 stored/norm/tick） |
| stored：`StoredReader::get` 每次深拷贝整块 32 doc（`load_block` 返回 `docs.clone()`） | 0.058s（已修）→ 原实现 ~1s 级 | 只克隆命中 doc |
| stored 在 per-field 循环内重复解码（fields² 次） | 33.7s 中占比被 ff 掩盖 | 每 doc 解码一次 |
| `merge_segments` §3 全词表 `BTreeMap<Vec<u8>, Vec<_>>` 建树 | k 路归并 `terms_iter` 直接插入 `writer.fields` | 单独收益小（38.4→36.2s） |

合并吞吐同会话 A/B（修复后 vs 修复前 bench-p7 等价 merge）：

| 场景 | 修复前 | P8 | 加速 |
|---|---|---|---|
| 100k / 50 段 → 1 段（consolidate） | 38.41s | **2.82s**（postings 2.10s / docs 0.07s / finish 0.61s） | **13.6x** |
| 1M / 50 段 → 1 段（consolidate） | 66.64s（基线 `base/seg-consolidate.txt`） | **30.10s**（postings **27.39s** / docs 0.64s / finish 1.99s） | **2.2x** |

- 剩余 merge 热点：1M 的 §3 postings 重编码 27.4s（term×segment 组合数随词表×段数增长，逐 term `PostingBuf` 分配 + 迭代器构造约 50µs/对）。100k 场景已可接受（2.8s）。
- `AutoMergePolicy`（`index/merge.rs` + `IndexOptions.auto_merge: Option<AutoMergePolicy>`，默认 None 保持原语义）：commit 尾部（持 commit_lock）调用 `consolidate_locked`；触发条件 `segments.len() > max_segments`；每次 pick 按 live doc 升序取 ≤`max_merge_segments` 段且总 live ≤`max_merge_docs`（至少 2 段），循环合并直至段数回到阈值内；返回最新 generation。新增 `test_auto_merge_policy_on_commit`。
- 100k EN、50 段（`SYS_SEG_DOCS=2000`）实测（`SYS_AUTO_MERGE=1`，默认策略 max_segments=12 / merge_k=8 / max_docs=200000）：

| 配置 | 写入耗时 | 吞吐 | 段数 |
|---|---|---|---|
| 无自动合并（50 commit） | 1.603s | 62.4k docs/s | 50 |
| 自动合并（默认策略） | 5.460s | 18.3k docs/s | **8** |

查询延迟 A/B（`SYS_MODE=measure`，SYS_ITERS=40，p50 µs）：

| 查询 | 50 段 mmap | auto→8 段 mmap | 1 段 mmap | 50 段 fs | 8 段 fs | 1 段 fs |
|---|---|---|---|---|---|---|
| term(the) | 1774 | **877**（-51%） | 218 | 1737 | **907**（-48%） | 347 |
| term(tundra) | 237 | 140（-41%） | 33 | 336 | 225（-33%） | 65 |
| or4(fox,dog,river,night) | 1100 | 895（-19%） | 493 | 5570 | **2453**（-56%） | 751 |
| phrase(quick brown) | 468 | **172**（-63%） | 126 | 2818 | **1005**（-64%） | 157 |
| prefix(go*) | 783 | **444**（-43%） | 397 | 2008 | 1759（-12%） | 505 |
| regex(th.*) | 8799 | 6350（-28%） | 5969 | 10152 | 10639（+5%） | 6564 |
| range(num 10k..20k) | 669 | 564（-16%） | 516 | 718 | 594（-17%） | 548 |

- 权衡：同步 auto-merge 在 50 次小 commit 场景写放大 ~3.4x（1.6→5.5s），但查询大幅回落（mmap 主要查询 -16~-63%），且远低于全量 consolidate 的落盘成本；生产建议放到后台线程（commit 后异步 merge + 原子 meta 替换），并按 workload 调 `max_segments`（如 12–24）/ `max_merge_docs`。注：1M 下若每次 merge 仍走 27s postings 重编码，需保证单批文档上限别过大（或先解决 §3 热点）。

### 8.5 P8 回归对拍（p7 → p8）

- compare mmap/300 iters：全部 case ±2% 内（e.g. or4 547→543、range 572→557、num range_medium 919→888）。
- e2e EN：term_common 530→522、range(num 10k..20k) **1390→597µs（-57%）**（fastfield tail 批量读 + 解码路径收益），其余持平或小幅改善；e2e ZH 持平（or2 1739→1723）。
- count en/zh/num：21/21 与 p7 完全一致；`cargo test --workspace --all-features` 161 tests 全绿。

### 8.6 关于 block-max skip 的说明

P4c 已有 WAND 全局 UB 剪枝（or4 wand on 比 off 快 ~5–8%）与单 term top-k 的块级 min_len skip 裁剪；**并集侧 per-leaf block-max skip（BMW）尚未实现**：单独按叶块 UB 剪枝不安全（多叶并集需要 Σ 块 UB 上界或完整 BMW pivot 机制）；regex(th.*) 的大头仍在 FST regex 词表匹配 + 全量并集遍历，列为后续最高 ROI 项。

## 9. 第三轮优化原型：P9–P14（实现方式与同会话 A/B）

沿用同一工作流：本地 `/tmp/scrutari-proto` → rsync 远端 `/root/work/scrutari-perf` → `cargo test --workspace --all-features`（**163 tests** 全绿）→ release bench → `run_suite.sh <tag>`（compare 300 iters en/zh/num + wand1、count、e2e en/zh、write-only）→ `python3 /tmp/ab.py <old> <new>` 相邻 tag A/B + count 对拍（21/21 一致）。最终 tag：p9b、p10、p11（微基准）、p12b、p13、p14；p9/p12 为中间版本，不进入最终对拍（p12 问题见 §9.4）。套件运行期间远端不并发跑其他负载（否则污染 compare；p12b 曾因并发 perf 污染后干净重跑）。

### 9.1 P9 并集 block-max WAND + 单叶 top-k + regex 自动机复用

- `search/iterator.rs`：`TermLeaf` 新增块上界缓存——当前块 `(blk_last, ub)` 与全局上界（BM25 `idf*(k1+1)*boost`），`block_bounds()` 在块切换时从 postings 当前块元数据重算；`prune_to_min_score(theta)` 用 skip 块上界直接跳到下一个可能进堆的块。
- `search/scorer.rs` + `formats/postings.rs`：块上界 `ub = boost·idf·core(max_freq, min_len)`（`core` 对 freq 单调增、对 len 单调减，安全上界）；`PostingsIter` 暴露当前块 `(max_freq, min_len)`（skip 条目自带，单块 term 退化全局）。
- `search/wand.rs`：`leaf_topk`（单叶 top-k，block-max 整块跳过，`Repositioned` 返回的块首命中作为 pending 不丢）；`union_wand_topk`（多叶 BM25 简化安全版 BMW：各叶按 cur doc 升序 + `ub`，窗口 `w = min(blk_last)`；前缀 Σub < θ 时整个 `≤ w` 区间不可达，整体 seek 到 w+1；pivot 命中时 Σub ≤ θ 跳过打分/入堆）。
- `search/mod.rs`：`search_union_topk` 按叶数分流——1 叶走 `leaf_topk`；BM25 且 ≥5 叶走 `union_wand_topk`；其余（含 2 叶并集、非 BM25）保留扁平 `TermUnion`；`PreparedQuery.regex: Option<Arc<RegexAutomaton>>` 在 prepare 期编译一次 dense DFA，`execute_segment_impl` 各段复用（原每次段执行重复编译）。

同会话 p8 → p9b（p50 µs；p9 初版为中间验证，最终采用 p9b）：

| case | p8 | p9b | 变化 |
|---|---|---|---|
| e2e EN regex(qu.*ck) | 646.0 | **215.5** | **-66.6%** |
| e2e EN regex(th.*) | 7017.0 | **5440.8** | **-22.5%** |
| compare EN wildcard(qu_ck) | 94.5 | **68.9** | **-27.1%** |
| compare ZH term_common(数据) | 365.2 | **233.6** | **-36.0%** |
| compare ZH probe_phrase_t | 954.7 | 913.0 | -4.4% |
| compare ZH phrase(倒排结构) | 686.7 | 661.9 | -3.6% |
| e2e ZH or2(wand=off) | 1722.7 | 1815.4 | +5.4%（2 叶并集改走 `TermUnion`，见下） |
| compare EN or4 | 542.9 | 556.7 | +2.5%（噪声内） |

说明：ZH `or2`（2 叶）在 P9 中从通用并集切到 `TermUnion`+TopK 后 e2e off 口径 +5.4%（compare +3.5%），但 wand=on 持平；其余查询 ±2~4% 属噪声。`regex(th.*)` 仍 4.7ms 级：自动机复用与多叶 BMW 已生效，剩余大头是 FST regex 词表流 + 大并集扫描本身。

### 9.2 P10 merge §3 postings 重编码 + fs `ByteWindow` 读放大

- `index/merge.rs`：§3 改 k 路最小堆 `Head{term, meta, si}` 归并（同 term 多源一次 pop 组批，堆顶 term 直接 move 作输出键 → 免每 term `clone()`）；`PostingBuf::with_capacity(Σdocs_count, Σfreq_sum)` 预分配（`index/mod.rs` 新增构造），大 term 免倍增拷贝。
- `index/segment_reader.rs`：`TermIter` 加当前块缓存（`(cache_block, cache Vec<TermEntry>, cache_pos)`）——原来每个 FST key 都整块解码 `terms.block`（pk/num/price 百万级 term 重复解码+分配）。
- `formats/postings.rs`：`ByteWindow::with_cap(slice, cap)`——按 term meta 估计三流字节数（doc `3·docs+64·nblocks+256`、pos `2·freq+…`、pay `5·freq+…`，clamp [256, 256KB]）作为单次读取上限；原实现固定读 256KB，merge 中大量 1–10 doc 的 term 每 term pread+清零 256KB（perf：`_copy_to_iter` 20.6% + memset 7.4%）。`raw`（mmap/memory）后端仍零拷贝直读，不受影响。

结果：

| 场景 | 修复前 | 修复后 | 变化 |
|---|---|---|---|
| 1M / 50 段 consolidate（P8 后 → P10） | 30.2s | **6.53s** | **4.6x**（相对基线 66.6s 累计 10.2x） |
| fs e2e EN term_medium | 174.1µs | 110.6µs | -36.5% |
| fs e2e EN term_rare | 116.5µs | 64.3µs | -44.8% |
| fs e2e EN and | 327.8µs | 193.2µs | -41.1% |
| fs e2e EN or4(off/on) | 901.1 / 1013.3 | 570.9 / 686.0 | -36.6% / -32.3% |
| fs e2e EN phrase | 338.7µs | 155.9µs | **-54.0%** |
| fs e2e EN prefix | 663.3µs | 443.3µs | -33.2% |
| fs e2e EN regex(qu.*ck) | 215.5µs | 146.4µs | -32.1% |
| fs e2e ZH term_common | 268.1µs | 215.7µs | -19.5% |
| fs e2e ZH term_rare | 199.6µs | 133.9µs | -32.9% |
| fs e2e ZH phrase | 840.0µs | 678.9µs | -19.2% |
| compare mmap 全部 | — | — | ±2% 内（mmap 零拷贝不经窗口，符合预期） |
| write-only EN | 1.485s | 1.482s | 持平（P10 未改写路径） |

### 9.3 P11 FastField `get()` 块缓存（微基准）

- `formats/fastfield.rs`：新增 `FfGetCache`（2 槽原始块字节缓存 `[(usize, Vec<u8>); 2]` + 尾块解析值 `Option<Vec<u64>>`）；`get()` 命中当前/上一块免 IO，miss 读块原始字节缓存；新增 `raw_at_from_block` 只解目标值所在的 128 值 chunk（u64 族再解 hi 流），不再整块解 1024 值；尾块 varint 一次解析缓存。
- `system_bench.rs`：新增 `bench_system_ffget`（`FieldExists{field:"num"}` top_k=100k 遍历命中，顺序与确定性 Fisher-Yates 打乱顺序各调用 `s.value(h,"num")`，ns/op 含 `EasyReader::value` 的 snapshot+field 查找开销）。

raw `p11/ffget-ab.txt`（idx-en-100k，n=100000，old=P10 实现，new=P11 实现，ns/op）：

| 后端 | old 顺序 | new 顺序 | 顺序加速 | old 随机 | new 随机 | 随机加速 |
|---|---|---|---|---|---|---|
| fs | 371.6 | **53.0** | **7.0x** | 391.6 | 189.6 | 2.1x |
| mmap | 259.7 | **52.6** | **4.9x** | 261.8 | **75.3** | 3.5x |

（并行 bench 旧二进制无 `bench_system_ffget`，old 值由临时贴回 P10 `get()` 测得并还原；P14 将缓存锁改为 RwLock，compare/e2e 无回退。）

### 9.4 P12 phrase 位置解码 + varint/skip 缓存 + lead 选择

- `common/varint.rs`：`decode_var_u32_slice` / `skip_var_u32_slice` 单字节 fast path（`b0 < 0x80` 直接取值），多字节走原 `decode_var_u32`；**两个函数必须 `#[inline(always)]`**：初版 p12 体积增大后 LLVM 不再内联 `skip_var_u32_slice`（perf 独立帧 6.54%），导致 ZH `or2` +4~5%、`prefix` +4%，改为强制内联后恢复（p12 作废，采用 p12b）。
- `formats/postings.rs`：`PostingsIter` 增 `skip_arr: Option<Vec<u8>>`，`ensure_skip_arr()` 首次 seek/skip 时一次读入整张 skip 数组，`read_skip_entry` 改为从内存切片解析（省每次二分 read_skip_entry 借 doc 窗口 ensure 在 doc 块区/skip 区间来回 pread 抖动）；`decode_pos_block` 融合：varint 直接解进复用的 `block_pos` 缓冲，再按 `freqs` 分段原地做前缀和（出错回滚 `block_pos` 保持原 panic/错误语义）。
- `search/multi.rs`：`PhraseIterator` followers 改 `Vec<(TermLeaf, i32)>`（位置偏移 delta）；匹配改为 offset-aware（lead 位置 `p + delta`，负值直接判不匹配）。
- `search/mod.rs`：Phrase 分支 lead 取 `docs_count` 最小的词（argmin，平局取先出现），followers 记录相对 lead 的 `i - lead_idx` 偏移，不再固定首词当 lead。

同会话 p10 → p12b（p50 µs）：

| case | p10 | p12b | 变化 |
|---|---|---|---|
| compare EN term_common | 473.4 | 338.9 | **-28.4%** |
| compare EN term_medium | 122.5 | 89.6 | -26.9% |
| compare EN term_rare | 68.9 | 52.3 | -24.1% |
| compare EN wildcard(qu_ck) | 70.1 | 54.8 | -21.8% |
| compare EN term(cat:news) | 4.5 | 3.9 | -13.3% |
| compare EN phrase(quick brown) | 147.4 | 134.5 | -8.8% |
| compare EN and | 181.1 | 174.7 | -3.5% |
| compare EN or4 | 552.2 | 544.4 | -1.4% |
| compare EN prefix / range | 433.8 / 554.3 | 441.8 / 572.3 | +1.8% / +3.2%（与 P12 逻辑无关，视为 codegen/噪声） |
| compare ZH term_common | 233.1 | 161.6 | **-30.7%** |
| compare ZH term_rare | 151.7 | 110.9 | -26.9% |
| compare ZH probe_term(全文/索引) | 150.8 / 162.5 | 111.8 / 118.3 | -25.9% / -27.2% |
| compare ZH phrase(倒排结构) | 676.9 | 634.0 | -6.3% |
| compare ZH or2 | 1608.5 | 1644.3 | +2.2%（噪声） |
| compare num range_narrow | 334.3 | 350.2 | +4.8%（与 P12 无关，噪声） |
| compare num term(flag:1) | 5.5 | 4.2 | -23.6% |
| e2e EN term_common/medium/rare | 483.1 / 110.6 / 64.3 | 415.5 / 94.6 / 56.4 | -14.0% / -14.5% / -12.3% |
| e2e EN phrase | 155.9 | 143.6 | -7.9% |
| e2e EN range | 597.4 | 616.3 | +3.2%（噪声） |
| e2e ZH term_common/rare | 215.7 / 133.9 | 180.8 / 113.4 | -16.2% / -15.3% |
| e2e ZH phrase | 678.9 | 646.0 | -4.8% |
| write-only EN | 1.482s | 1.516s | +2.3%（未触写路径，噪声） |

count en/zh/num：21/21 一致。注：compare 的 `term_*` 收益主要来自 skip 数组整块缓存 + 位置/varint 快路径（高频 term 的 seek/next 热点）；phrase 收益来自 lead 选择 + offset 匹配 + 融合位置解码。

### 9.5 P13 term 块 LRU + `EasyIndex::open_mmap`

- `index/segment_reader.rs`：每 `SegmentReader` 一份 term 块级 LRU（`TERM_BLOCK_CACHE_CAP = 48`；`TermBlockLru{cap, entries: Vec<(usize, Arc<TermBlockView>)>}`；`peek` 只读查找不动顺序、`insert` 去重/超 cap pop/insert(0)）；`pub fn terms_block(&self, block_idx) -> Result<Arc<TermBlockView>>`：命中直接返回，miss 锁外 `self.terms.block(block_idx)` 解码（锁不跨 pread/解码），再插入 LRU。`term_info`、`term_seek_ge`、`terms_matching`、`terms_matching_metas`、`TermsBlockCache::find/find_meta` 全部改为走 `Arc<TermBlockView>`（跨查询复用解码结果、零分配；`TermIter` 仍走未缓存的 `reader.terms.block` 以免污染 LRU）。
- `scrutari-easy/src/writer.rs`：新增 `EasyIndex::open_mmap(root, schema, options)`（`MmapDirectory::new(root)?` + `Self::open`）+ 测试 `test_easy_open_mmap_roundtrip`（fs 写 → open_mmap 读 → term 查询命中 1 条）。

同会话 p12b → p13（p50 µs）：

| case | p12b | p13 | 变化 |
|---|---|---|---|
| compare EN term_medium | 89.6 | 76.8 | **-14.3%** |
| compare EN term_rare | 52.3 | 39.5 | **-24.5%** |
| compare EN wildcard(qu_ck) | 54.8 | 41.5 | **-24.3%** |
| compare EN phrase(quick brown) | 134.5 | 109.0 | **-19.0%** |
| compare EN term(cat:news) | 3.9 | 3.3 | -15.4% |
| compare EN or4 / and / prefix | 544.4 / 174.7 / 441.8 | 503.7 / 161.7 / 420.2 | -7.5% / -7.4% / -4.9% |
| compare EN term_common | 338.9 | 331.8 | -2.1% |
| compare ZH term_rare | 110.9 | 96.0 | -13.4% |
| compare ZH probe_term(全文/索引) | 111.8 / 118.3 | 95.2 / 103.6 | -14.8% / -12.4% |
| compare ZH term_common | 161.6 | 149.1 | -7.7% |
| compare ZH probe_phrase_t / phrase / or2 | 886.1 / 634.0 / 1644.3 | 833.1 / 617.4 / 1581.5 | -6.0% / -2.6% / -3.8% |
| compare EN range / num range_* | 572.3 / — | 572.9 / — | 持平（+0.1~1.4%） |
| e2e EN term_medium / term_rare | 94.6 / 56.4 | 79.8 / 42.9 | **-15.6% / -23.9%** |
| e2e EN phrase / or4(on) / and | 143.6 / 672.4 / 186.5 | 115.0 / 563.8 / 168.0 | -19.9% / -16.2% / -9.9% |
| e2e EN or4(off) / prefix / regex(qu.*ck) | 562.5 / 441.0 / 137.8 | 517.1 / 416.4 / 123.7 | -8.1% / -5.6% / -10.2% |
| e2e EN range / regex(th.*) | 616.3 / 4701.8 | 630.5 / 4773.0 | +2.3% / +1.5%（噪声） |
| e2e ZH term_common / term_rare | 180.8 / 113.4 | 167.4 / 99.9 | -7.4% / -11.9% |
| e2e ZH phrase | 646.0 | 628.9 | -2.6% |

fs A/B 补充（`p12b` vs `p13` 二进制，200 iters，raw `p13/fs-ab.tsv`，p50 µs）：EN term_medium 143.2→117.5（-18.0%）、term_rare 84.8→62.5（-26.3%）、wildcard 88.8→66.4（-25.2%）、prefix 479.5→401.7（-16.2%）、or4 556.0→510.3（-8.2%）、ZH term_rare 174.4→148.5（-14.8%）、ZH phrase 645.3→619.8（-3.9%）；EN phrase 该次 fs 测量 p50 143.9→174.1 但 p99 538→387，判定为瞬时抖动，不作结论。

### 9.6 P14 读路径 RwLock + 后台异步 auto-merge

- 读写锁化：`TermBlockLru` 与 `FfGetCache` 从 `Mutex` 改 `parking_lot::RwLock`——命中路径只持读锁（term LRU `peek` 只读扫描、不更新顺序；ff `get()` 读锁命中 2 槽），miss 才取写锁 double-check/加载；锁不跨 IO/解码。
- `index/merge.rs`：`AutoMergePolicy` 增 `pub background: bool`（true=commit 仅触发后台合并线程不阻塞、不改变本次 generation；false=原同步语义）。
- `index/index_writer.rs`：`IndexWriterInner` 增 `bg_merge: Mutex<Option<JoinHandle<()>>>` + `Drop`（join 非当前线程，避免自 join 死锁）；commit 尾部 `policy.background` 时 `spawn_bg_merge`（最多 1 个后台任务，已有未结束则跳过；先回收已完成旧 handle）；新增 `bg_merge_once`：① commit_lock 内取上次 meta/pick/fields，为选中段文件建 `DirectoryCleaner` guard；② 锁外打开 `SegmentReader`、`merge_segments`、算新段字节数；③ drop guards；④ 回 commit_lock 校验所有 picked 段 `version/doc_count` 未变——未变则去旧段+加新段、`generation+1`、`write_index_meta`、更新 `last_meta`/`meta_guards`、`cleaner.clean()` 返回 true；变了则丢弃新段（cleaner 清理）返回 false，避免丢并发写入。新增 `wait_background_merge()`、`EasyIndex::wait_background_merge` 透传；merge loop 用 `Ok(true)` 继续直至 policy 不再选中。
- `tests/consolidate.rs`：`test_auto_merge_policy_on_commit` 字面量补 `background: false`；新增 `test_auto_merge_background_on_commit`（background: true，commit 后 `w.wait_background_merge(); meta.segments.len() <= 3 && live_doc_count == 20`）。
- bench：`e2e_bench`/`system_bench` 支持 `BENCH_AM_BG`/`SYS_AM_BG`（build 计 write_s 后 `wait_background_merge` 再输出，段数口径一致）；e2e 新增 `BENCH_ITERS` 覆盖迭代数。

**并行读 A/B**（raw `p14/parallel-ab.tsv`：p13 vs p14 二进制，`SYS_THREADS=1,8,16`，各 120 queries/线程，checksum=ok）：

| 配置 | p13 qps / µs_per_q | p14 qps / µs_per_q | 变化 |
|---|---|---|---|
| fs 1 线程 | 2919 / 342.5 | 2955 / 338.4 | 持平 |
| fs 8 线程 | 13786 / 72.5 | 13358 / 74.9 | -3%（噪声） |
| fs 16 线程 | 17457 / 57.3 | 17051 / 58.6 | -2%（噪声） |
| mmap 1 线程 | 3143 / 318.1 | 2825 / 354.0 | 单线程噪声（±10%） |
| mmap 8 线程 | 14253 / 70.2 | 13999 / 71.4 | 持平 |
| mmap 16 线程 | 17716 / 56.4 | 17792 / 56.2 | 持平 |

结论：RwLock 未引入回退；此时查询单次已比基线快 3–10 倍，锁竞争不再是并发瓶颈（相对基线 fs 5.5x@23T=5.2k qps，现在 16T 已达 17.1k qps，mmap 17.8k qps；16 线程相对 1 线程 fs 5.8x、mmap 6.3x，瓶颈转为 CPU/内存带宽）。

**后台异步 auto-merge A/B**（raw `p14/automerge-ab.txt`：100k EN，`SYS_SEG_DOCS=20000` 共 5 次 commit，`SYS_AUTO_MERGE=1 SYS_AM_MAX_SEGS=2 SYS_AM_MERGE_K=5 SYS_AM_MAX_DOCS=200000`）：

| 模式 | write_s（commit 口径） | 吞吐 | wait 后段数 |
|---|---|---|---|
| 同步 auto-merge（p13 语义） | 2.795s | 35.8k docs/s | 1 |
| **后台异步（P14 `background: true`）** | **1.591s** | **62.9k docs/s** | 1 |

后台异步把 commit 阻塞延迟降回无合并水平（对比 write-only 1.487s），相对同步合并写延迟 **-43.1%**；合并工作与后续文档写入重叠，`wait_background_merge` 后段数一致（1 段），总合并成本仍在但不再阻塞写入；多 writer 场景下 `bg_merge_once` 的 version/doc_count 校验保证不覆盖并发提交。

**P14 套件回归（p13 → p14）：** compare en/zh/num 全部 case 在 ±1~3% 噪声内；e2e EN 最大 +2.0%（phrase）、e2e ZH phrase +3.8%、其余 ±2% 内；write-only 1.495→1.487s；count en/zh/num 21/21 一致。个别异常点核查：compare zh wand1 `phrase(倒排结构)` 套件值 p14 761.6（+22.9%），复测 5 轮 p13 613–628 / p14 621–635（且 p14 与 p13 各出现一次 762/792 的瞬时尖峰）→ 调度抖动而非回退；compare zh phrase +3% 亦在此波动范围内。

### 9.7 P9–P14 正确性与对拍小结

- 各轮 `cargo test --workspace --all-features` 全绿：P9 起 161 → P13 162 → P14 **163 tests**（新增 background auto-merge 集成测试、easy open_mmap 往返测试；P12/P13/P14 均含现有 97 单测 + 集成测试）。
- `COMPARE_MODE=count` 每轮 en/zh/num 21/21 命中数与基线完全一致（P9b、p10、p12b、p13、p14 均对拍通过）。
- 已知非回退/噪声项（如实标注）：P12 的 range_narrow +4.8%/EN range +3.2%、write-only +2.3%；P13 的 range +2.3%；P14 全套 ±3% 内（见 9.6 复测）。
- 方法学教训：① 内联敏感的热点函数在大改体积后需 `#[inline(always)]` 并看 perf 独立帧确认；② 套件测量期间远端禁止并发负载，否则相邻 tag 对比会被噪声污染需重跑；③ 微基准对比老二进制缺新 test 时，用临时贴回旧实现测 old 值并还原（保持树一致）。

## 10. 剩余优化路线（P9–P14 后）

1. **regex 词表匹配（当前最大头）**：`regex(th.*)` e2e 仍 ~4.7ms（1M 量级最高）。已做自动机预编译复用 + 多叶 BM25 BMW；下一步：regex 自动机与 FST 流式求交（跳过不匹配前缀整段）、按前缀/最小自动机状态剪枝并集叶子构建、TopK 阈值早剪与批量块解码。
2. **fs 目录读路径**：term 解码结果已 LRU 缓存，但 postings/stored 在 fs 下仍逐块 pread（mmap 零拷贝已可用 `EasyIndex::open_mmap`）；可考虑默认 mmap 或 FsDirectory 块级共享缓存，把 fs→mmap 的 1.3–2x 差距补上；冷读预热/warmup 仍待产品化。
3. **merge 1M 剩余成本**：consolidate 1M 从 66.6s 降至 ~6.5s，剩余为 postings 重编码与落盘；无删除整段合并可做块直搬/COW；后台合并可做 tiered 策略与线程池（当前每 writer 单后台线程、无配额）。
4. **大 k 并集与 phrase**：`TermUnion` 大 k 叶子 seek 重建、phrase 块级 block-max 跳过无 lead 块、位置 delta 批量解码。
5. **1M 规模与长稳回归**：当前 A/B 以 100k 为主；1M 全量套件（compare/e2e 1M、多轮稳定性、内存峰值）作为下一步验证。

## 11. 附：bench harness 扩展（本地工作区未提交）

- `crates/scrutari-bench/src/e2e_bench.rs`：新增 env `BENCH_N`（文档数）、`BENCH_COMMIT_EVERY`、`BENCH_WRITE_ONLY`、`BENCH_ONLY`（查询名过滤）；EN bench 新增 `regex(qu.*ck)`、`regex(th.*)` 用例；P8：`BENCH_AUTO_MERGE` + `BENCH_AM_MAX_SEGS`/`BENCH_AM_MERGE_K`/`BENCH_AM_MAX_DOCS`（输出 `[auto_merge] segments=`）；P12：`BENCH_ITERS`；P14：`BENCH_AM_BG`（build 后 wait 后台合并）。
- `crates/scrutari-bench/src/compare_bench.rs`：search 模式新增 `COMPARE_WAND`（0/1）控制 `use_wand`；支持 `COMPARE_ONLY`/`COMPARE_DIR`/`COMPARE_ITERS`/`COMPARE_CORPUS`/`COMPARE_INDEX`。
- `crates/scrutari-bench/src/metrics.rs`：`TrackingAlloc` 新增 `set_enabled(bool)`，避免并发测量被人为压制。
- `crates/scrutari-bench/src/system_bench.rs`（新）：`bench_system_open_cold`（SYS_MODE=build/measure，冷/热首查；SYS_SEG_DOCS、SYS_AUTO_MERGE/SYS_AM_*、P14 `SYS_AM_BG`）、`bench_system_parallel_read`（SYS_READ_KIND=fs|mmap、SYS_THREADS 列表、校验和）、`bench_system_consolidate`（SYS_MODE=build/consolidate/measure）、`bench_system_ffget`（P11，`SEG_FFGET kind= fs|mmap n= seq_ns= rnd_ns=`）、`test_snapshot_isolation_mvcc`。
- `crates/scrutari-bench/src/lib.rs`：注册 `mod system_bench`。
- `IndexOptions { auto_merge: None }` 字面量补齐与 bench env 依赖原型新字段，仅存在于远端验证树与 `bench-tests.patch`；本地工作区 bench 保持基线 crate 可编译（P1–P4 harness 部分）。

复现命令示例（远端 `/root/work/scrutari-perf`）：

```bash
BIN=$(ls -t target/release/build/scrutari-bench/*/out/scrutari_bench-* | grep -v '\.d$' | head -1)
cargo test --workspace --all-features
BENCH_N=1000000 "$BIN" bench_en_100k --ignored --nocapture --test-threads=1
BENCH_WRITE_ONLY=1 BENCH_COMMIT_EVERY=20000 "$BIN" bench_en_100k --ignored --nocapture --test-threads=1
COMPARE_MODE=search COMPARE_DATASET=en COMPARE_DIR=mmap COMPARE_ITERS=300 COMPARE_WARMUP=20 \
  COMPARE_INDEX=/tmp/sr-bench-en "$BIN" compare_bench --ignored --nocapture --test-threads=1
SYS_MODE=measure SYS_KIND=fs SYS_ONLY=term "$BIN" bench_system_open_cold --ignored --nocapture --test-threads=1
SYS_READ_KIND=mmap SYS_THREADS=1,8,23 SYS_ITERS=600 "$BIN" bench_system_parallel_read --ignored --nocapture --test-threads=1
SYS_MODE=consolidate "$BIN" bench_system_consolidate --ignored --nocapture --test-threads=1
# P8 段数/自动合并/合并吞吐
SYS_MODE=build SYS_DIR=/root/work/bench-data/idx-en-100k-50seg SYS_N=100000 SYS_SEG_DOCS=2000 \
  "$BIN" bench_system_open_cold --ignored --nocapture --test-threads=1
SYS_MODE=build SYS_DIR=/root/work/bench-data/idx-en-100k-50seg-am SYS_N=100000 SYS_SEG_DOCS=2000 SYS_AUTO_MERGE=1 \
  "$BIN" bench_system_open_cold --ignored --nocapture --test-threads=1
SCRUTARI_MERGE_TIMING=1 SYS_MODE=consolidate SYS_DIR=/root/work/bench-data/idx-en-100k-50seg-new SYS_N=100000 \
  "$BIN" bench_system_consolidate --ignored --nocapture --test-threads=1
SYS_MODE=measure SYS_KIND=mmap SYS_DIR=/root/work/bench-data/idx-en-100k-50seg-am SYS_N=100000 SYS_ITERS=40 \
  "$BIN" bench_system_consolidate --ignored --nocapture --test-threads=1
# P11 fastfield get 微基准
SYS_MODE=measure SYS_KIND=fs SYS_DIR=/root/work/bench-data/idx-en-100k SYS_N=100000 \
  "$BIN" bench_system_ffget --ignored --nocapture --test-threads=1
# P14 后台异步 auto-merge（sync 去掉 SYS_AM_BG）
SYS_MODE=build SYS_DIR=/tmp/am-bg SYS_N=100000 SYS_SEG_DOCS=20000 SYS_AUTO_MERGE=1 \
  SYS_AM_BG=1 SYS_AM_MAX_SEGS=2 SYS_AM_MERGE_K=5 SYS_AM_MAX_DOCS=200000 \
  "$BIN" bench_system_open_cold --ignored --nocapture --test-threads=1
SYS_READ_KIND=fs SYS_THREADS=1,8,16 SYS_ITERS=120 "$BIN" bench_system_parallel_read --ignored --nocapture --test-threads=1
```

> 注：`cargo test` 过滤器 `bench_` 会同时匹配 `bench_system_*` 三个 ignored 测试；从 cargo test 输出解析 TSV 需去掉 `test compare_bench::compare_bench ... ` 前缀（raw 里 `sr-*-count.tsv` 与部分 `fs` 文件含该前缀）。

## 12. 附：原始数据索引（`docs/bench/2026-12-26-x86-baseline-raw/`）

- `base/round{1,2,3}.txt`：100k e2e 3 轮（EN/ZH/num + SYS_BUILD/SYS_PARALLEL）；`base/compare/sr-*-search-{fs,mmap}-r{1,2,3}.tsv`：compare 3 轮；`base/codec.txt`、`base/open-*.txt`、`base/seg-{build,before,after,consolidate}.txt`。
- `scale/bench_*_100k-1m.txt`：1M 规模；`en-100k-disk-write.txt`、`en-100k-commit100k-write.txt`、`num-100k-disk-write.txt`：磁盘/commit 粒度。
- `open-warm-*`/`open-cold-*`、`parallel-read-*.txt`：打开/冷读、并发读。
- `perf/*.txt`：基线 perf 归因（写路径、各查询、1M 隔离 case）；`proto-final/perf-range-wide.txt`：P3a 后 range 剩余热点。
- `base-final/*`、`proto-final/*`：P1–P4 同会话 A/B 完整对拍（compare en/zh/num、wand1、e2e、count、write-only）。
- `p5-base/`：P5 前（含 P1–P4c）同会话基线；`p5/`、`p6/`、`p7/`、`p8/`：P5–P8 各轮 A/B（每轮 compare en/zh/num/wand1、count、e2e en/zh、write-only）。
- `p8/` 额外文件：`consolidate-old.txt`/`consolidate-new.txt`（100k/50 段合并 A/B）、`consolidate-1m-50seg-new.txt`、`build-50seg-{noam,am}.txt`、`build-1m-50seg.txt`、`q-idx-en-100k-50seg{,-am,-new}-{mmap,fs}.txt`（段数/自动合并查询延迟）。
- `p9b/`、`p10/`、`p12b/`、`p13/`、`p14/`：P9–P14 各轮同会话套件 A/B（compare en/zh/num/wand1、count、e2e en/zh、write-only；P13 起 e2e/compare 嵌套在原位）。P11 微基准在 `p11/ffget-ab.txt`（无套件，因仅影响 fastfield get 路径并已由 e2e/ffget 覆盖）。注：`p9`、`p12` 为中间调试 tag（p12 曾因 varint 未内联回退），已从 raw 移除，以 `p9b`/`p12b` 为准。
- `p13/fs-ab.tsv`：P12b vs P13 二进制 fs 目录 A/B（200 iters）；`p14/parallel-ab.tsv`：P13 vs P14 并行读（fs/mmap，1/8/16 线程）；`p14/automerge-ab.txt`：100k/5 commit auto-merge 同步 vs 后台异步 build 结果。
- `proto-p1/*`、`proto-p2/*`、`proto-p4/*`：各原型中间 A/B 日志；`proto-all.patch`：全部库源码原型（P1–P14，16 文件，+2867/-553，含 `crates/scrutari/src` 与 `crates/scrutari-easy/src`）；`bench-tests.patch`：远端 bench harness 与测试改动（8 文件，+803/-27）。
