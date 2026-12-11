# Scrutari 用户指南

Scrutari 是一个 Rust 全文索引库（对标 iresearch 语义）：不可变段 + MVCC 快照读、
 BM25/WAND、数值 doc values、删除-合并治理、schema 化高层 SDK。

本文覆盖 `scrutari-easy`（推荐入口）与核心 crate `scrutari` 的主要能力。
完整查询/格式语义见 `docs/design/2026-12-09-scrutari-design.md`；
基准数字见 `docs/bench/2026-12-m7-bench-report.md`。

## 1. Quickstart

```rust
use scrutari::search::{Query, SearchOptions};
use scrutari_easy::{Document, EasyIndex, FieldType, SchemaBuilder};

let schema = SchemaBuilder::new()
    .keyword("pk")                       // 主键（raw 单 token）
    .unwrap()
    .text("title")                       // 全文（standard 分词 + norms + stored）
    .unwrap()
    .field("num", FieldType::Number)     // i64：zv term + I64 fastfield
    .unwrap()
    .build();

let index = EasyIndex::open(Box::new(dir), schema, Default::default())?;

{
    let mut w = index.writer();          // RAII 写事务：commit 前 drop = 回滚
    w.add_document(
        &Document::new()
            .text("pk", "k1")
            .text("title", "quick brown fox")
            .number("num", 42),
    )?;
    w.commit()?;                         // 两阶段提交，返回 generation
}

let s = index.searcher()?;               // 快照读
let hits = s.search(
    &Query::Term { field: "title".into(), term: b"fox".to_vec(), boost: 1.0 },
    &SearchOptions::default(),
)?;
for (name, value) in s.stored(&hits[0])? { /* StoredValue::Text/Bytes */ }
let num = s.value(&hits[0], "num")?;     // fastfield 直读（FFValue::I64）
```

## 2. Schema 与字段类型

| FieldType | 索引 | fastfield | stored | 典型查询 |
|---|---|---|---|---|
| `Text{analyzer, stored}` | 分词 term（pos+norms） | — | 可选 | Term/Phrase/Prefix/Fuzzy/Wildcard/Regex/NgramSimilarity |
| `Keyword` | raw 单 token | — | 是 | 等值/前缀/通配/正则/范围（字节序） |
| `Number` | zvlong 保序 term | I64 | — | Range（zvlong 字节界）/等值 |
| `Float` | zvfloat32 term | F64（承载） | — | GranularRange |
| `Double` | zvfloat term | F64 | — | GranularRange |
| `Boolean` | "0"/"1" term | Bool | — | Term("0"/"1") |
| `StoredOnly` | 无 | — | 是 | 仅取值 |

AnalyzerKind：`Standard`（UAX#29+lowercase+NFC，无停用词）、`Raw`、
`Ngram{min,max}`、`Jieba`（需 feature `chinese`）。

Schema 在 `EasyIndex::open` 时声明并写入字段注册表（跨重启一致）；
字段声明顺序 = 字段 id。

## 3. 写入：事务与删除/替换

- `index.writer()` 取线程独占 `EasyWriter`（RAII batch）。`commit()` 消耗事务；
  **commit 前 drop = 回滚本批**。
- `remove(pk_field, pk_value)`：发出删除谓词，遮蔽所有 tick 更早的匹配文档
  （多线程并发写同样成立）。
- `replace(pk_field, pk_value, doc)` = 同事务内先 remove 后 add（新 doc tick
  更晚，不会被本谓词遮蔽）——iresearch replace 语义。
- 并发：多线程各取 `writer()` 并发写；`commit()` 串行合并各 batch（边界原子
  换段，写入者不阻塞）。

## 4. 查询（Query DSL）

```rust
use scrutari::search::Query;
```

- `Term{field, term, boost}`：等值（词须与分析器输出一致——Standard 小写）。
- `And / Or / Not{incl, excl} / Boost`：布尔组合。
- `Terms{field, terms}`：多词并集；`MinMatch{subs, min_match}`。
- `Phrase{field, terms}`：连续位置短语。
- `Prefix / Wildcard{pattern} / Fuzzy{max_edits} / Regex{pattern}`：自动机查询
  （FST 直查）。Wildcard/Fuzzy/Regex 均为**全 term 匹配**（模式须匹配整个
  term）；Regex 为 Rust regex 语法（regex-automata dense DFA，Unicode 语义），
  pattern 须为合法 UTF-8，编译失败在 `prepare` 即拒绝；`*` ≡ `.*`、
  `?` ≡ `.`（wildcard/regex 语义交叉对拍验证）。
- `Range{low, high, include_*}`：字节序 term 范围；数值字段传 zv 编码字节
  （`encode_zvlong_be`）；**有 fastfield 的数值字段自动走 ff 快路径**
  （结果与 term 路径逐项等价，~5-25× 提速）。
- `GranularRange{low, high(f64)}`：浮点范围。
- `FieldExists{field}`：数值字段存在性（显式设置值的 docs）。
- `NgramSimilarity{field, text, min_gram, max_gram, threshold}`：ngram 相似度。
- `ByNestedFilter{key_field, group, nested}`：父子嵌套 join（**父/子须同段**，
  iresearch 语义；分数 = group）。

`SearchOptions{top_k, scorer, use_wand}`：
- `use_wand: true` → Or-of-terms（BM25）走 WAND pivot 剪枝（结果与关闭完全
  一致；密集 union 时收益 1.5-2×，稀疏时自动退化）。
- 单 term top-k 自动启用 skip 块级 θ 剪枝（block-max 语义，无需开关）。

## 5. 读取与统计

- `index.searcher()` → `EasyReader`（快照；commit 后须重新 `searcher()` 或
  核心层 `reader().reload()`）。
- `EasyReader::search / stored(hit) / value(hit, field) / inspect() / live_doc_count()`。
- **MVCC 隔离**：旧 searcher/快照不被后续 commit/合并影响（读侧零拷贝，
  引用计数保护文件不被 cleaner 删除）。

## 6. 合并（consolidation）

```rust
use scrutari::index::merge::{DocsPolicy, SizePolicy, TierPolicy, MergePolicy};
index.consolidate(&DocsPolicy { below_docs: 1_000 })?;   // 小段合并
index.consolidate(&TierPolicy { segments_per_merge: 3 })?; // 同层合并（≤3×）
index.consolidate(&SizePolicy { below_bytes: 8 << 20 })?;  // 小字节段合并
```

自定义策略：实现 `MergePolicy::pick(&[SegmentEntry]) -> Vec<String>`。
合并保持：stored/norms/fastfield/existence/ticks 全部重建、删除过滤后
doc id 连续、pending 删除查询 tick 语义不变。与 commit 互斥。

## 7. 数值列与存在性（fastfield / column_existence）

- 数值字段每 doc 一个值（稠密，未设置 = 零值）；`.ff{fid}` packed ints
  （块 1024，u64 族 lo/hi 双 u32 流）。
- `.ex{fid}` roaring 存在性列（显式 `add_value` 的 docs）→ `FieldExists`。
- 核心层直用：`FieldFeatures::value(FFType::...)` + `batch.add_value(...)` +
  `seg.fastfield(fid) / seg.field_exists_docs(fid)`。

## 8. 嵌套查询

父/子文档通过 join key（`key_field`，双方写入同一 term）关联，**同段内 join**：

```rust
Query::ByNestedFilter {
    key_field: "gid".into(),
    group: Box::new(term("kind", "parent")),
    nested: Box::new(term("body", "fox")),
}
```

## 9. feature 矩阵

| feature | 说明 |
|---|---|
| `chinese`（scrutari / scrutari-easy / scrutari-bench） | jieba CutForSearch 分词（AnalyzerKind::Jieba） |

## 10. 错误与恢复

- 两阶段 meta 提交（`.tmp → fsync → rename`）；commit 中途崩溃后 reopen
  忽略 `.tmp` 从上一致性状态恢复（M3 崩溃恢复测试覆盖）。
- 段文件 crc32c（`IndexOptions::verify_checksums: true` 开启读校验）。
- `ScutariError::Corrupted`：文件损坏（magic/crc）；`InvalidArgument`：参数错误。

## 11. 嵌入核心层（不用 SDK）

核心 crate `scrutari` 提供全量能力：`IndexWriter/WriterBatch`（add_tokens/
set_norm/add_stored/add_value）、`IndexReader::snapshot()`、`search::search()`、
`index::merge::merge_segments` 等。SDK 是其类型化封装。
