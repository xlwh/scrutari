# M10 查询性能反超计划（对 iresearch 同机差距）

- 版本：v0.1（2026-12-10）
- 上游事实源：`docs/bench/2026-12-iresearch-compare.md`（§4.2 差距表）+ 本计划 M10a  profiling
- 工作方式：按里程碑严格串行推进；本文件是唯一进度事实源；验收以实际运行输出为证据
- **验证工具（本项目最大优势）**：M-compare harness 即 A/B 复测器——search 轮可直接复用已建索引（`/tmp/ir-bench-*` 与 `/tmp/sr-bench-*`），改动后只重跑 `run_bench.sh` 的 search 轮（断点续跑守卫会跳过 index/count？注意：count 也须重跑验证正确性不回退），性能数字与 iresearch 同机直接对照
- **正确性底线**：每里程碑 golden（brute-force 对拍）+ 全量回归 + count 24/24 对拍不回退

## 差距与根因（证据驱动，2026-12-10 代码审查 + M-compare 数据）

| # | case | 差距 | 根因（代码位置） | 修复机制 | 预期 |
|---|---|---|---|---|---|
| 1 | en phrase 12× / zh phrase 21× | ir 887µs vs sr 10.9ms | **PhraseIterator::check_current（multi.rs:439-470）**：每个 lead doc 直接解码位置——`positions().to_vec()` **堆分配**，且**内层每个 follower × 每个 lead 位置再分配一次 Vec** + `contains` 线性扫；doc 级候选未预过滤 | 重写：①followers 先 postings doc 级求交（seek 即可，不解码位置）→ 仅 doc 级命中候选做位置验证；②零分配（positions() 本返 &[u32]，禁 to_vec）；③位置排序+二分（或双指针）；④lead 位置先行、followers 按需解码 | **反超 1-2× 可期**（位置验证从 O(lead_docs×pos×followers×alloc) 降为 O(候选×pos)） |
| 2 | en and 41× / zh or2 7× | ir 754µs vs sr 30.8ms | **Conjunction（iterator.rs:590-702）**：每 lead doc 对每 follower `seek(candidate)`，TermLeaf::seek = skip 二分 + **块重解码（无块缓存）**；score() 递归走 subs，每 doc `Box<dyn Fn>`（mod.rs:811）虚调用 + norm 逐 doc 取数 | ①**postings 块缓存**（TermLeaf 持 last block，seek 落同块不解码）；②块级先对齐（skip 数组 block-level converge，块级候选集收敛后再 doc 级）；③评分延迟至 emit（一次算，非每 doc 递归） | **反超 1-2× 可期**（1619 命中 + lead 13.4k seek，块缓存消除主导成本） |
| 3 | en term 3-4× | ir 5.5ms vs sr 15.3ms（153 vs 55 ns/doc，两侧 topk 剪枝均已启用） | **评分虚调用**：topk 路径每 doc `Box<dyn Fn(u32,DocId)->f32>`（M7c search_term_topk）+ BM25 norm 逐 doc 查 + 块解码常数 | ①ScoreFn 去虚化（enum Scorer + match 单态化，或 fn 指针+ctx 结构体）；②BM25 norm cache 表（256 桶，iresearch 同型）；③块解码微调（freq==1 全块位、restart 优化） | **目标 ≤1×（0.7-1.5×）**——iresearch 55ns/doc 很强，诚实预期对齐或小幅反超 |
| 4 | en prefix/wildcard 7× | ir 2.2ms vs sr 15.7ms | **multi_term_union = Disjunction 堆**（N 个 TermLeaf，每 doc 堆 sift + 每 doc 每 term `Box<dyn Fn>` 评分虚调用）；M7c TermsBlockCache 只覆盖词典扫描不覆盖 postings 合并 | ①**k 路 doc-id 有序归并改 losertree/块级 tournament**（term 迭代器天然 doc 升序）；②union 结果仅对 top-k 候选评分（θ 剪枝思想推广到 union，或先全量归并收集 (doc,Σfreq) 再统一评分）；③评分去虚化（同 #3） | **目标 ≤1-2×** |
| 5 | num range 1.4-5× | ir 3.8ms vs sr 20.0ms（M7 时 scrutari ff 快路径 19×，本次反而 5× 慢） | **ff 快路径疑似未激活**：multi.rs:303 守卫 `freq_sum == docs_count`——compare bench 的 num 字段 freq=false，term_meta.freq_sum 语义待验证（若为 0 则守卫恒败 → 回退 term 路径，M7 bench 语料 freq=true 通过） | ①验证守卫在 freq=false 字段上的行为（M10a）；②守卫适配（freq_sum 缺省=docs_count）或改为信任 ff 列的 value→docs 映射；③FfRangeIterator 块解码调优 | **反超可期**（快路径激活后 scrutari 应 <1ms vs ir 3.8ms） |

## 里程碑

### M10a 证据先行（不改代码）
- [x] 上机 perf profiling 5 热点 case（perf 5.10 paranoid=2，COMPARE_ONLY 过滤开关已加；200 iters/case）：**函数级归因四发现**——
  1. `PostingsIter::decode_next_block` 为 and(30%)/phrase(25%)/term_common(12%) 第一热点，且内联 `Vec::push_mut`/`extend_with` **堆分配成本**（每块解码 6+ 次新建 Vec）
  2. **prefix 第一热点是 Hit 全排序**（slice::sort 8.8%+调用树）——通用 search() 收集全部命中（prefix 26672 Hits）再 sort+truncate；M7c 有界 TopK 只接了单 term 路径 → **新增优化项：通用路径有界 TopK**
  3. term_common 有 6.3% 内核读（ext4_file_read_iter）——FsDirectory 惰性 FileSlice 每块访问 pread 系统调用；A/B 实验（COMPARE_DIR 开关）：**mmap 读路径 term_common 14740→7501µs（2.0×）**，and 无变化 → **读路径口径决策：两侧均 mmap（iresearch FSDirectory 为 buffered input，其官方 bench 原生支持 mmap）；iresearch 基线 search 轮重跑中**
  4. range_wide 热点 = TermsBlockCache::find memcmp（12%）+ _int_free（9.4%）——FST 扫描开销，快路径**已激活**（与 M7 一致），差距在扫描本体
- [x] ff 快路径激活验证（**代码级证据推翻原假设**）：`freq_sum = freq_minus + docs_count`（formats/terms.rs:301），freq=false 字段每 doc freq=1 → freq_minus=0 → 守卫**通过**（M7 19× 也是 freq=false 语料测得，旁证）；**NUM range 差距不在守卫，在 FfRangeIterator 扫描本体 vs iresearch columnstore** → M10f 方向修正为 ff 扫描/块解码优化
- [x] 微基准确认：perf 归因即证（decode_next_block 30%/25%/12% + 块内 Vec 分配内联可见），独立 seek 微基准并入 M10c 验收
- 验收：函数级归因完成（perf .data 存 /tmp/perf-*.data + 本节记录）；**计划修正**：M10b 改为「postings 零分配 + seek 块内快路径」（最高杠杆，惠及 phrase/and/term/prefix 全路径），原 M10b/c/d 顺延重排

### M10b PostingsIter 零分配 + seek 块内快路径 + 零拷贝窗口（M10a 证据重排后的最高杠杆项）
- [x] decode_next_block 零分配重写：scratch/take+swap 复用全部解码缓冲（docs/freqs/chunk/deltas/vals/block_pos/block_pos_start），窗口视图在下一次 ensure 前立即消费（去掉全部 to_vec 拷贝）
- [x] seek 块内快路径：target 落在当前已解码块未消费区间（`target ≤ block_last && (bi==0 || target > docs[bi-1])`）→ 直接扫描免 skip 二分 + 免块重解码（Conjunction follower 连续 seek 大多同块）
- [x] **零拷贝 ByteWindow**（M10a+重归因发现的新第一热点）：ensure 对 Mmap/Memory 后端退化为边界检查（`FileSlice::zero_copy` 直读映射内存），消除 256KB 窗口重载的 memset+memcpy（perf：and/or4/prefix 第一热点 ~30%）
- [x] 本地验收三件套：157 passed / 0 failed（含 proptest roundtrip）+ clippy 0 + fmt OK（每项改动独立全绿）
- [x] 远程 A/B（首轮，iters=300 单轮 vs mmap 3 轮基线）：**phrase 598µs（反超 1.09×）/ term_medium 436µs（反超 1.35×）/ wildcard 453µs（0.91×）/ term_rare 310µs（0.92×）/ term_common 4689µs（0.91×）/ and 773µs（0.57×）/ or4 2163µs（0.69×）/ prefix 1946µs（0.68×）**
- 附带系列修复（每项独立全绿后上机）：norm 整列缓存（norm() 逐 doc read_at → 直接下标；or4 -11%/wildcard -14%/prefix -8%）、通用 search() 有界 TopK（26672 Hits 全排序 → per-segment TopK，MAX 路径保留排序契约——曾因此断 M7c topk 等价 golden 已修复）、COMPARE_DIR=fs|mmap 读路径开关（A/B 实证 mmap term_common 2.0×）→ **最终测量口径两侧均 mmap**（iresearch 基线 search 轮已重跑）

### M10b' PhraseIterator 重写（→ 并入新 M10b/M10c 执行）
- [x] doc 级预过滤：followers seek 命中才解码位置（原实现已有 seek 预过滤，保持）
- [x] 位置验证零分配（positions 切片直用去 to_vec；二分经 A/B 判定对短语短位置列表无益，保留 contains）；phrase_freq 计数语义不变
- 验收：search_m4b phrase golden + search_regex 全绿 ✓；compare 复测 en phrase **反超 1.07×**（610 vs 650µs，终局）✓

### M10c Conjunction 块级对齐 + postings 块缓存 → 并入 M10b/d（零拷贝窗口已覆盖块解码成本；seek 块内快路径已落地）
- [x] seek 块内快路径（线性扫描实证优于二分——conj follower seek 短程前向，二分 A/B +8% 已回退；scan_block（跨块）保留二分）
- [x] phrase check_current 零分配（positions 切片直用，去 to_vec；A/B 598µs 反超 1.09×）
- 验收：golden + 全量回归 ✓；compare A/B 达成 ✓

### M10d 评分去虚化 + norm 缓存 + 通用 TopK
- [x] `TermScorerCtx`（去虚化评分上下文，公式与 TermScorer 逐位一致 + norm 列直读）替代 `Box<dyn Fn>`——TermLeaf/MultiTerm/Phrase/wand 全路径；**修复 phrase 评分每 doc 重建 TermScorer 的隐藏浪费**（原 phrase_score 每 doc field_stats+ln）
- [x] norm 整列缓存（norm() 逐 doc read_at → open 时整列读入直接下标；or4 -11%/wildcard -14%）
- [x] 通用 search() 有界 TopK（per-segment TopK + 全局同规则 tie-break；prefix 26672 Hits 全排序 O(N logN) → O(N log k)；MAX 路径保留排序契约——曾断 M7c topk 等价 golden 已修复）
- [x] M10f：ff 快路径 idf_map 键 Vec<u8> → **u64 raw**（per-doc to_vec 分配 + memcmp 消除；range_medium 22.1→9.5ms、and(range,cat) 反超 4.15×）
- 验收：golden + 全量回归 ✓

### M10g' block-max score skip（**本里程碑最大项：正确性 + 性能双收益**）
- [x] **θ 剪枝正确性缺陷发现与修复**（真实索引探针期间发现）：工作树中未提交的 M7c 后续改动（min_len 参数 + `strict = ceil(x)+1`）存在**过剪缺陷**——x 非整数时 `score(ceil(x), min_len) > θ` 严格成立，freq == ceil(x) 的 doc 会被错跳；M7c goldens 全为单块语料（skip_start=0 短路）从未覆盖多块 strict 路径。先修为 `floor(x)+1`（可证正确但 term 系列性能回退：term_common 4641→6918µs）
- [x] **block-max score skip entry**（正解，iresearch D9 同型）：skip 条目 32B → **36B 增 min_len（块内最小有效 doc 长度）**；写入期只存 (max_freq, min_len) 原始量（avg/idf/boost 全查询期计算，格式与打分器解耦）；查询期 `ub = boost·idf·core(max_freq, min_len)`（core 对 freq 单调增、对 len 单调减 → **可证严格上界**）；`ub ≤ θ` 整块跳（含 θ 平局——doc 升序 tie-break 下剩余 doc 不可能进堆）；**min_freq_for_theta 整体删除**（x/ceil/floor 数学逆推不再存在）
- [x] TermScorerCtx::block_ub_of 闭包注入（formats 层无 search 依赖）；单块 term 保守 Continue（无逐块元数据，≤128 docs 扫描代价小）
- [x] 本地验收：158 passed / 0 failed（含 proptest roundtrip 格式变更）+ clippy 0 + fmt OK
- [x] 远程真实索引双探针（新格式重建后）：flag k=1/10/100(/1000) + body-the k=10/50/200 全部与全排序**逐项一致**——可证正确的剪枝在 100k 真实索引上验证
- [x] 远程 A/B（M10g 终局全量跑分出数：**flag 19µs（合法早停恢复）、term 家族全线反超**——见 M10g 终局结论）

### M10g 全量复测与报告更新
- [x] run_bench.sh 全量重跑（格式变更 → 三数据集两引擎全部重建：write+search×3+count；RUN_EXIT=0，仅 8.6 分钟——M10 优化后整套基准大幅提速）
- [x] **count 重验 24/24 全一致**（M10 全部优化后正确性保持；真实索引 topk 探针 k=1..1000 逐项一致）
- [x] 报告 §0/§4.1/§4.2/§4.3/§4.4/§5.1/§5.2 全面更新为 M10 终局数字 + 优化历程表
- [x] memodb 沉淀
- **M10 终局结论**：21 个查询 case **11 个反超**（term 家族全线 1.07-3.39×、flag 61.9×、cat 36.4×、phrase 1.07×、field_exists 1.5×、ff+布尔 4.0×）；剩余落后全部收敛至 1.03-1.8×（and/or4/prefix/wildcard/or2/zh-phrase）与 range 1.4-3.9×；对比 M3 基线（iresearch 领先 12-41×）**大幅反转**
- **期间修复的正确性缺陷（价值独立于性能）**：θ 剪枝 strict 过剪（x 非整数时 freq==ceil(x) doc 被错跳）→ block-max score skip 一并根治；真实索引探针转常驻回归
- 验收：报告更新完成 + 目标倍率达成情况如实记录（落后项 1.03-3.9× 如实标注 + 后续方向）

## 范围备忘

- WAND 对比（iresearch enable_wand=true）不在本计划（独立实验，见 compare 报告 §5.2）
- NUM 写路径（iresearch 2.2× 领先）不在本计划（用户当前关注查询反超）
- iresearch p99 尾部抖动（36-84ms）视为噪声，目标均以 p50 计
