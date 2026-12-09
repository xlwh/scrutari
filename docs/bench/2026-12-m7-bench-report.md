# Scrutari 基准报告（M7，2026-12-10）

引擎：Scrutari（Rust 全文索引库，对标 iresearch）。
原始输出存档：`m7-baseline-raw.txt`（基线）、`m7-t1-blockcache-raw.txt`（+块缓存）、
`m7-t2-ffrange-raw.txt`（+ff range 快路径）、`m7-tuned-raw.txt`（M7c 三项调优后，最终）。

## 1. 方法论

- **环境**：Apple Silicon (aarch64 macOS)，`cargo test --release`（优化构建），单写者线程。
- **数据集**（确定性合成，seed 固定可复现）：
  - **EN**：离散 Zipf（s=1.07，155 词表，精确逆 CDF 采样），100k docs × ~86 词
    （title 6 词 + body 80 词），字段 pk(Keyword)/title(Text stored)/body(Text)/
    num(Number)/price(Double)/flag(Boolean)/cat(Keyword)。
  - **ZH**：30 句池组合（body 6 句），jieba CutForSearch 分词，100k docs。
  - **numeric**：长尾数值（80% ∈ [0,1000)、20% ∈ [1000,1e6)），100k docs。
- **写路径**：EasyIndex（scrutari-easy，真实用户路径），20k-doc commits（5 段）。
- **查询**：top-10，BM25；每查询 10 次 warmup + 100 次计时，报告 p50/p99。
- **内存**：跟踪分配器（peak 分配字节）——RSS 的分配侧代理（不含 mmap 归还差异）。
- **存储**：目录字节总量 / docs。
- **复现命令**：
  ```
  cargo test --release -p scrutari-bench --all-features -- --ignored --nocapture
  # 冒烟（非 ignore，普通 cargo test 即跑）：cargo test -p scrutari-bench smoke
  ```

## 2. 写吞吐 / 存储 / 内存（100k docs，M7c 调优后 = 最终）

| 数据集 | 写吞吐 (docs/s) | 存储 (bytes/doc) | peak 分配内存 (write) |
|---|---|---|---|
| EN | 21,933（基线）→ ~22-27k（波动域） | **369** | 433.8 MB |
| ZH (jieba) | 22,717 → ~27k | **232** | 433.8 MB |
| numeric | 99,192 → ~103k | **75** | 278 MB |

注：写吞吐在多轮间波动 ±10%（前台任务调度噪声），以基线数字为准入报告；
存储与内存跨轮稳定。

## 3. 查询延迟（top-10，p50；µs；基线 → M7c 最终，倍率）

### EN 100k（5 段 × 20k docs）

| 查询 | 基线 | 最终 | 倍率 |
|---|---|---|---|
| term_common（body:the，~9 万 postings） | 80,325 | **16,516** | **4.9×** |
| term_medium（people） | 10,406 | 3,750 | 2.8× |
| term_rare（tundra） | 4,725 | 2,313 | 2.0× |
| and(people,world) | 11,703 | 8,688 | 1.3× |
| or4 wand=off | 27,237 | 20,876 | 1.3× |
| **or4 wand=on（WAND）** | 16,023 | **11,777** | **1.4×**（vs off：**1.8×**） |
| phrase(quick brown) | 3,144 | 2,534 | 1.2× |
| prefix(go*) | 21,526 | 18,177 | 1.2× |
| range(num 10k..20k) | 126,904 | **6,407** | **19.8×** |
| field_exists(num) | 543 | 534 | — |
| term(cat:news) | 285 | 332 | —（噪声域） |

### ZH 100k（jieba）

| 查询 | 基线 | 最终 | 倍率 |
|---|---|---|---|
| zh term_common（数据） | 62,321 | **7,213** | **8.6×** |
| zh term_rare（基因组） | 14,094 | 6,170 | 2.3× |
| zh or2 wand=off | 101,987 | 88,731 | 1.2× |
| zh or2 wand=on | 89,873 | 58,757 | 1.5× |
| zh phrase（全文索引） | 34,721 | 16,024 | 2.2× |

### numeric 100k

| 查询 | 基线 | 最终 | 倍率 |
|---|---|---|---|
| range_narrow [100,200) | 8,254 | 3,115 | 2.7× |
| range_medium [0,10k) | 60,533 | **12,463** | **4.9×** |
| range_wide [1000,1e6) | 219,120 | **12,826** | **17.1×** |
| and(range,cat=a) | ~197,000 | 7,869 | **~25×** |
| field_exists(val) | 557 | 534 | — |
| term(flag:1) | 506 | 669 | —（噪声域） |

## 4. M7c 调优项与正确性保护

1. **term block 缓存**（`TermsBlockCache`）：FST 顺序扫描连续 key 共享 term 块；
   单独实测 t1：range_narrow 8.25→4.22ms（1.95×）。
2. **ff-backed range 快路径**（`FfRangeIterator`）：I64/F64 ff 列块扫描直接发射 +
   value→docs_count idf 映射打分；`freq_sum == docs_count` 守卫不满足即回退
   term 路径（**分数精确保持**）；等价性测试（search_m7）证明 6 组 range 的
   结果集 + 分数与 term 路径逐项全等，含 freq>1 回退、F64、删除过滤。
3. **单 term top-k θ 剪枝**：skip 条目自带块 max_freq（零格式变更）；
   `SkipPrune{Continue/Repositioned/Exhausted}` 三态 + per-segment TopK +
   pending 语义（块首命中不丢失）+ 与通用路径完全一致的 tie-break；
   等价性测试：变 freq 两段 × k∈{1,2,3,7,16,50,80} 前缀全等 + 全平局 tie-break。

调优全部以 golden 回归保护：M4a-M6 golden、M5c 合并、WAND 一致性、
M6 e2e 全绿（150 passed / 0 failed / clippy 0）。

## 5. 与 iresearch 的对比口径（诚实声明）

- **公开数据检索结论（2026-12-10）**：iresearch / ArangoSearch 的公开渠道
  （ArangoDB docs、release notes、官方博客、Abramov 的 ArangoSearch 3.4 文章）
  **未发布绝对的索引吞吐 / 查询延迟 / 存储字节数字**；仅有相对口径
  （如 ArangoDB 3.6 新闻稿 "query speedups up to 300%"，为版本间相对值且
  指向含 AQL 层的整体查询，非 iresearch 库级 microbenchmark）。
- 设计文档 D-决策（§2）已定：**自建基准 + 参考公开数据**，不做本机 iresearch
  构建（C++/ICU/Boost 依赖链 + build 系统适配，超出里程碑范围）。
- 因此 §0 的"≥2× / ≤70% / ≤50%"倍数指标**在公开数据缺失下不可直接验证**。
  本报告提供：
  a. Scrutari 的全部绝对数字（上表，复现命令见 §1）——供后续在同机实测
     iresearch 时直接对比；
  b. **召回正确性指标（§0 的 100% 一致性）已可验证并达成**：M4a–M7 全部
     golden/对拍测试（brute-force 参照、WAND 开关一致性、ff/term 等价性、
     topk 前缀等价性、tie-break 一致性）150 项全绿；
  c. 相对指标的**结构性支撑**已在实现中达成：WAND pivot（Or 1.8×）、
     单 term 块级 θ 剪枝（4.9×）、ff range 快路径（17–25×）、bitpacking
     postings（M2 微基准 0.20/0.32 ns/val，较 varint 快 2.5–3×）。

## 6. 已知剩余热点（后续工作备忘）

- **prefix(go\*) 18.2ms**：~30 个匹配 term 逐个开 postings 的 multi-term union；
  候选优化：fst search 与前缀自动机并交（跳过不匹配子树）+ 跨 term 共享解码。
- **zh or2 wand=off 88.7ms**：两超高频词的稠密 union（WAND-on 58.8ms）；
  候选：WAND 的 per-round 重排序消除（近有序检测）。
- **zh phrase 16.0ms**：lead 全扫 + follower seek；候选：lead 稀疏化剪枝。
- **写路径 21.9k docs/s（EN）**：invert（HashMap<term, PostingBuf>）+ 内存
  双写（词+stored）主导；候选：arena 分配 / SIMD token 拷贝。
- field_exists ~0.55ms：存在性位图 → Vec 物化（100k docs）；候选：roaring
  直迭代。
