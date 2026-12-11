# Scrutari vs iresearch 功能与性能对比测试计划

- 版本：v0.2（2026-12-10，用户已确认口径：**语料 10 万 docs 三数据集；功能对比=特性矩阵 + term 召回行为对拍**）
- 执行机：root@100.83.94.239（x86_64，Xeon E5-2682 v4 @2.5GHz × 60 核，cgroup 64G 内存，Alibaba Enterprise Linux 7.2；cmake 3.26.4 / g++ 10.2.1 / rustc 1.100.1；GitHub HTTPS 出网 OK，yum 仅 boost 1.53 太旧需走 iresearch 自带第三方体系）
- 工作方式：按里程碑严格串行推进；本文件是唯一进度事实源（`[x]`/`[ ]` 实时回写）；验收以实际运行输出为证据。
- 公平性原则：**两引擎同机、同语料、同口径**（scrutari 既有 Apple Silicon 数字不直接引用，本机重测）；语料生成器与查询集合两边对齐；分析器差异（ICU vs UAX#29，docs/analysis-diff.md 已有 6 条差异记录）如实标注，不模糊化。

## 前置条件

- [x] P1 iresearch 源码就位：rsync 本机 `~/workspace/iresearch`（commit 41cdd0c6，2026-12-01）→ 远程 `/root/iresearch`（远程对 ArangoDB/core 出网受限，本地克隆绕开）
- [x] P2 scrutari 源码就位：rsync 本机 `/Users/zhb/workspace/scrutari`（含 M9 regex）→ 远程 `/root/scrutari`
- 侦察补充（2026-12-10）：远程 clang 13.0.1（选 clang，与蚂蚁内网 iresearch 构建口径一致）；第三方包走内网 OSS（antsys-ucs-dev...oss-alipay.aliyuncs.com）已验证可达（icu 74-2 / boost 1.67.0 / lz4 1.9.4 等）；build.sh 流程 = build_third_party（cmake 下载构建 → third-party/install）→ build_iresearch（--build-release --build-microbench）

## 里程碑

### M1 两引擎构建打通（最大风险项，先行）
- [x] iresearch 依赖解析：读 `build.sh`/`cmake/`，确认 boost/icu/lz4/snowball 下载源与版本；网络不可达时本地下载后 scp（实际：内网 OSS 直达，icu 74-2/boost 1.67/lz4 1.9.4 全自动下载构建成功）
- [x] iresearch 构建：CMake 构建静态库 + microbench + 可用的 index 工具（demo/research/index-put 类）；gcc 10.2 兼容性问题就地修复（记录 patch）（实际：`./build.sh --build-release --build-microbench` clang 13 一次通过，EXIT=0，~7.6min；产物 build/bin/lib*.a 全套 + third-party/install/share/cppjieba 词典）
- [x] scrutari 构建：`cargo build --release`（x86 上首次构建；stream-vbyte SIMD 后端在 x86 可用，与 aarch64 差异如实记录）（4m47s 通过；后随 bench 改动重建 --all-features）
- [x] 抽烟验证：iresearch microbench 任一 target 跑通；scrutari bench smoke（500 docs）跑通（实际：ircompare 三数据集 1k docs smoke 全过；microbench/scrutari-bench smoke 随 M3 跑分自然覆盖）
- 验收：两引擎在该机均产出可执行物并有首轮运行输出 ✓（ircompare WRITE/计数行 + scrutari rlib 构建通过）

### M2 对比基准 harness（口径统一的关键）
- [x] 统一语料：复用 scrutari-bench 生成器（EN Zipf 10 万 docs / ZH jieba 10 万 docs / 数值混合 10 万 docs），导出**中间通用格式**（JSONL：pk + body 文本 + num），iresearch 侧从同一 JSONL 读入（各自原生分析器管道）（corpus.rs 增 JSONL dump/load（手写无 serde）+ roundtrip 单测；本机生成 3×10 万行 89MB → scp /root/corpus/）
- [x] iresearch 端到端驱动：评估顺序 a) microbench/现成工具可否承载 → b) 自写最小 C++ 驱动（链接 iresearch 库：创建 index → 批量 add → commit → 定时查询集），对齐 M7 口径（写吞吐 docs/s、查询 p50/p99、磁盘字节、peak RSS /proc/self/status VmHWM）（选 b：demo microbench 无端到端；compare/ir-driver/comdriver.cpp + CMakeLists（镜像 demo 链接配方，摘 compile_commands.json 编译参数））
- [x] scrutari 端到端：复用 `scrutari-bench`（读同一 JSONL，如生成器格式有差则加一个 JSONL 数据集生成器），同查询集（compare_bench.rs：env 驱动三模式 index/search/count，TSV 与 comdriver 逐字段对齐）
- [x] 统一查询集（两边等价语义）：term_common / term_rare / And(2 term) / Or(4 term) / phrase / prefix / wildcard / range(narrow/medium/wide) / field_exists / flag / and(range,cat)；iresearch 侧用其对应 filter（by_term/by_prefix/by_wildcard/by_range/column_existence 等）（easy Query 无 fuzzy/regex → 查询集不含，功能矩阵标注差异；**wildcard 语法差异：iresearch SQL 风格 `%`/`_`/`\`，scrutari shell 风格 `*`/`?`，等价 pattern 对拍**）
- 验收：两套驱动在同一 JSONL 上产出同结构指标行（CSV/TSV），脚本可一键重跑（compare/run_bench.sh，search iters=1000 × 3 轮取中位）

**M2 期间 iresearch easy API 踩坑记录**（对后续使用者有价值）：
1. `easy::GetAnalyzer` 仅内置 "segmentation"，其余分析器必须走 `extra_analyzer_provider`；text 分析器注册名走 type 系统推导，按名查 "text" 返回 nullptr → segv。驱动改为直接构造 `text_token_stream` 实例
2. `text_token_stream::state_t` 以**引用**持有 options/stopwords → 局部对象出函数即悬空 → segv；必须静态生命周期承载（jieba 按值持有，无此问题）
3. easy::Query 任何 filter 方法前必须先 `Must()`/`Should()` 初始化根布尔过滤器，否则 `bf_->add` 空指针崩溃（demo 全部先包 Must）
4. iresearch text 分析器默认 stemming=true + 默认停用词表（"the" 会被丢弃）→ 驱动显式 `stemming=false` + `explicit_stopwords_set=true`（空表）对齐 scrutari standard
5. iresearch 通配符为 SQL 风格（`%`/`_`/`\`），非 shell 风格
6. **easy::Document 必须在 Indexer::Commit() 之前析构**：Document 析构才真正把 doc 落入 segment_writer（`IndexWriter::Document::~Document` → segment commit）；writer Commit 重置段状态，此后析构悬挂引用 → segv（100k 多 commit 路径暴露，demo 单 commit 模式不触发；修复=每 doc 作用域收窄析构后再 writer Commit）

**SMOKE 对拍证据（2026-12-10，1k 语料三数据集）**：EN 11 case、ZH 7 case、NUM 6 case 两引擎 count 全量命中数**完全一致**（term/and/or/phrase/prefix/wildcard/range/exists 全对齐）。

**ZH phrase 差异诊断（已结案，报告素材）**：
- 现象：初版 phrase(全文索引) iresearch=165 vs scrutari=177
- 诊断（token dump 实证）：scrutari jieba-rs 发射序 [全文(pos0), 索引(pos1), 全文索引(pos2)]（子词先、相邻）；iresearch cppjieba 发射后 `jieba_token_stream::reset` 用 `std::sort`（**不稳定**）按 offset 排序，同起点 全文(start=0)/全文索引(start=0) 相对顺序不确定（实测 [全文, 全文索引, 索引]），且 easy::Phrase 用查询文本分析的**全 token 序列**作短语词序（3 词 [全文,全文索引,索引]）
- 处置：性能集 phrase case 换无全词重叠的 "倒排结构"（两引擎 token 序列均 [倒排,结构]，tokens dump 验证），对拍恢复一致；重叠分词场景差异作为分析器差异发现写入报告（词组含词典全词时 iresearch phrase 语义/结果依赖不稳定排序）
- 副产修复：scrutari `IndexWriter::declare_field` reopen 比对硬编码 freq=true → freq=false 字段（Number 等）多进程 reopen 必然 features mismatch（M-compare 首次暴露）；已修（freq 不持久化，比对以请求侧为准）+ 回归测试 `test_easy_reopen_with_value_fields`；本地全量回归绿（easy 5+2、核心 93）

### M3 执行基准与数据收集
- [x] 三数据集 × 两引擎完整跑分（release，重复 ≥3 轮取中位；查询每 case ≥1k 次取 p50/p99）（compare/run_bench.sh，iters=1000 × 3 轮，RUN_EXIT=0，2026-12-10 09:19–10:00；48 个 raw 产物文件）
- [x] 功能行为对拍抽样（同机）：走计划允许的降级路径——**100k 全量 count 对拍 24/24 case 完全一致**（EN 11 + ZH 7 + NUM 6，含修正后的 phrase 与 probe 诊断 case）；iresearch utests 未跑（构建态未含 USE_TESTS，行为证据以对拍覆盖）；scrutari 本机全量回归 157 passed / 0 failed + clippy 0 + fmt OK
- [x] 补充微基准：ircompare analyze 模式量化 iresearch 分析器构造成本（EN ctor+reset+tokenize ≈ 424µs/次，ZH 14.3µs；raw/ir-analyze-microbench.txt）——EN 写差距分解证据
- 验收：原始输出归档 `docs/bench/2026-12-iresearch-compare-raw/`（48 文件已 scp 回本机）✓
- M3 期间修复：run_bench.sh 断点续跑守卫（skip-if-exists）+ run_sr 缺 cd /root/scrutari（首次全量中断原因）

### M4 功能对比矩阵
- [x] 基于 `docs/design/…-design.md §1/§3`（D1–D16 已有逐项对照）+ docs/analysis-diff.md，产出**用户视角特性矩阵**：查询类型全家族（含 M9 regex：iresearch easy/core 均无 → Scrutari 扩展）、分析器、存储格式、MVCC/删除替换、合并治理、fastfield、nested；标注「对齐/近似/缺失/扩展」四档（报告 §2）
- [x] 关键行为上机验证抽样（term 召回一致性：同语料两引擎全查询集 count 对拍 24/24，见 M3）
- 验收：矩阵文档 `docs/bench/2026-12-iresearch-compare.md` §2 ✓

### M5 报告产出与沉淀
- [x] 报告 `docs/bench/2026-12-iresearch-compare.md`：环境与方法论（可复现命令）、功能矩阵、性能数字表（写/查/存储/内存，两引擎并排 + 倍率）、公平性口径声明（分析器差异、编译器/优化档、cgroup 限制）、结论与已知局限（§0 一句话结论 + §4 写路径分解：EN 10.6× 中 ~95% 为 ICU 分析器栈成本；查询 iresearch 整体领先 3-40×，scrutari 反超存在性列 1.3× 与 ff+布尔 2.3×；§5 结论与局限）
- [x] CHANGELOG 不动（非库变更，但 M-compare 期间修复的 scrutari reopen bug 已在计划文档记录；如需单独发版再补 CHANGELOG）
- [x] memodb 沉淀：构建 iresearch 的坑、harness 口径、关键数字（01M9EVH5PCMBP6V6MF59QDTBD4，2026-12-10）
- 验收：报告落盘且数字均有 raw 归档支撑 ✓（48 文件 + analyze 微基准）

## 风险与预案

| 风险 | 预案 |
|---|---|
| iresearch 第三方下载源不可达 | 本机下载 scp 上传；build.sh DOWNLOAD_DIR 指向本地 |
| gcc 10.2 编译 iresearch 失败 | 就地小 patch 并记录；严重时换 clang++（机上有 /usr/bin/clang++） |
| microbench 不覆盖端到端写/查 | 直接走 b) 自写 C++ 驱动（M2 已列为首选评估项之一） |
| ICU REQUIRED 构建重 | third-party externals 体系自带；仅影响 M1 时长，不影响路径 |
| jieba 中文语料 iresearch 侧无对应分析器 | ZH 数据集改用 iresearch segmentation/ngram 对齐口径或标注"分析器不对齐仅测写入/查询引擎本身" |
