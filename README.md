# Scrutari

**Rust 全文索引库**（对标 [iresearch](https://github.com/ArangoDB/core)——
ArangoDB ArangoSearch 的嵌入式检索引擎——语义与能力，自研重写）。

- 不可变段 + MVCC 快照读（引用计数 + 两阶段 meta 提交）
- BM25/TFIDF + WAND pivot + 单 term 块级 θ 剪枝
- FST term 词典 + bitpacking postings（128-doc 块 delta）+ 固定 stride skip
- 数值 doc values（packed ints fastfield）+ 存在性列（roaring）
- 删除（tick 遮蔽）/ 替换 / 合并治理（tier/docs/size 策略）
- schema 化高层 SDK（Text/Keyword/Number/Float/Double/Boolean/StoredOnly）
- 分析器：standard（UAX#29+NFC）、raw、ngram、jieba（feature `chinese`）

## Quickstart

```toml
[dependencies]
scrutari-easy = "0.1"
```

```rust
use scrutari::search::{Query, SearchOptions};
use scrutari_easy::{Document, EasyIndex, FieldType, SchemaBuilder};

let schema = SchemaBuilder::new()
    .keyword("pk").unwrap()
    .text("title").unwrap()
    .field("num", FieldType::Number).unwrap()
    .build();
let index = EasyIndex::open(Box::new(dir), schema, Default::default()).unwrap();

let mut w = index.writer();
w.add_document(&Document::new()
    .text("pk", "k1")
    .text("title", "quick brown fox")
    .number("num", 42)).unwrap();
w.commit().unwrap();

let s = index.searcher().unwrap();
let hits = s.search(&Query::Term {
    field: "title".into(), term: b"fox".to_vec(), boost: 1.0,
}, &SearchOptions::default()).unwrap();
```

更多见 [docs/user/guide.md](docs/user/guide.md) 与
[crates/scrutari-easy/examples](crates/scrutari-easy/examples)。

## Workspace

| crate | 说明 |
|---|---|
| `scrutari` | 引擎核心（格式/索引/查询/合并） |
| `scrutari-easy` | 高层 SDK（schema/Document/EasyIndex/EasyReader） |
| `scrutari-bench` | 基准与数据集生成（`#[ignore]` release 测试承载） |

## 性能（100k docs，Apple Silicon release；详见 bench 报告）

- 写：EN 21.9k docs/s（369 B/doc）、ZH(jieba) 22.7k docs/s、数值 99k docs/s
- 查询 p50（top-10）：常见词 16.5ms、布尔 Or+WAND 11.8ms、
  数值范围 3.1–12.8ms（ff 快路径最高 25× vs term 路径）
- 召回正确性：golden/对拍测试（brute-force、WAND 开关一致性、ff/term
  等价性、tie-break 一致性）150+ 项全绿

## 与 iresearch 的关系

语义对齐（BM25 公式、tick 部分提交、replace 依赖链、nested 同段 join、
docs_mask 版本化、segment 两阶段提交）；实现为 Rust 重写（设计决策
D1–D16 见 [docs/design](docs/design/2026-12-09-scrutari-design.md)）。
iresearch 公开渠道无绝对性能数字——对比口径见
[bench 报告 §5](docs/bench/2026-12-m7-bench-report.md)。

## 测试

```sh
cargo test --workspace --all-features            # 全量（150+）
cargo test -p scrutari-easy --features chinese   # jieba 路径
cargo clippy --workspace --all-features --all-targets -- -D warnings
cargo test --release -p scrutari-bench --all-features -- --ignored --nocapture  # 基准
```

License：workspace `Cargo.toml` 声明。
