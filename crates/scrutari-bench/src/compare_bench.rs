//! M-compare：scrutari 侧端到端基准（读 JSONL，TSV 输出与 iresearch 侧
//! compare/ir-driver/comdriver.cpp 完全对齐）。
//!
//! 运行（远程 Linux，规避本机沙箱 SIGKILL 用 #[ignore] 测试承载）：
//! `COMPARE_MODE=index COMPARE_DATASET=en COMPARE_CORPUS=/root/corpus/en.jsonl \
//!  COMPARE_INDEX=/tmp/sr-bench/en cargo test --release -p scrutari-bench \
//!  --all-features compare_bench -- --ignored --nocapture`
//!
//! env：
//! - COMPARE_MODE: index（建索引并计写吞吐/存储/内存）| search（时延 p50/p99）|
//!   count（全量命中数，供与 iresearch 结果集对拍）
//! - COMPARE_DATASET: en | zh | num（zh 需 `--features chinese`）
//! - COMPARE_CORPUS / COMPARE_INDEX：语料 JSONL 与索引目录
//! - COMPARE_COMMIT_EVERY=20000 / COMPARE_ITERS=100 / COMPARE_WARMUP=10 /
//!   COMPARE_TOPK=10
//!
//! 输出 TSV（与 comdriver 相同格式）：
//! - `WRITE\t<ds>\t<docs>\t<secs>\t<docs_per_s>\t<bytes>\t<peak_rss_mb>`
//! - `Q\t<ds>\t<case>\t<p50_us>\t<p99_us>\t<min_us>\t<mean_us>\t<iters>`
//! - `T\t<ds>\t<case>\t<total>`
//!
//! 口径说明：写吞吐计时只含 add+commit（语料预载不计）；查询时延含
//! prepare+execute（与 iresearch NewQuery+Execute 全程对应）；查询集与
//! ircompare 逐条等价（wildcard 语法差异：scrutari `qu?ck` ≡ iresearch
//! `qu_ck`，SQL 风格 vs shell 风格，见报告 §功能）。

use crate::corpus::{load_en_jsonl, load_num_jsonl, load_zh_jsonl};
use crate::metrics::{dir_bytes, measure_iters};
use scrutari::common::zv::encode_zvlong_be;
use scrutari::index::IndexOptions;
use scrutari::search::scorer::ScorerKind;
use scrutari::search::{Query, SearchOptions};
use scrutari_easy::{AnalyzerKind, Document, EasyIndex, FieldType, SchemaBuilder};
use std::path::{Path, PathBuf};

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

/// COMPARE_ONLY：case 名子串过滤（perf profiling 用；空 = 全部）。
fn case_selected(name: &str, only: &str) -> bool {
    only.is_empty() || name.contains(only)
}

/// peak RSS（VmHWM，MB）——与 iresearch 驱动同指标；非 Linux 返回 0。
fn vm_hwm_mb() -> f64 {
    match std::fs::read_to_string("/proc/self/status") {
        Ok(s) => s
            .lines()
            .find_map(|l| {
                l.strip_prefix("VmHWM:")
                    .map(|rest| rest.trim().trim_end_matches(" kB"))
            })
            .and_then(|kb| kb.trim().parse::<f64>().ok())
            .map(|kb| kb / 1024.0)
            .unwrap_or(0.0),
        Err(_) => 0.0,
    }
}

fn schema_en() -> scrutari_easy::Schema {
    SchemaBuilder::new()
        .keyword("pk")
        .unwrap()
        .text("title")
        .unwrap()
        .text("body")
        .unwrap()
        .field("num", FieldType::Number)
        .unwrap()
        .field("price", FieldType::Double)
        .unwrap()
        .field("flag", FieldType::Boolean)
        .unwrap()
        .keyword("cat")
        .unwrap()
        .build()
}

fn schema_zh() -> scrutari_easy::Schema {
    SchemaBuilder::new()
        .keyword("pk")
        .unwrap()
        .field(
            "title",
            FieldType::Text {
                analyzer: AnalyzerKind::Jieba,
                stored: true,
            },
        )
        .unwrap()
        .field(
            "body",
            FieldType::Text {
                analyzer: AnalyzerKind::Jieba,
                stored: false,
            },
        )
        .unwrap()
        .field("num", FieldType::Number)
        .unwrap()
        .keyword("cat")
        .unwrap()
        .build()
}

fn schema_num() -> scrutari_easy::Schema {
    SchemaBuilder::new()
        .keyword("pk")
        .unwrap()
        .field("val", FieldType::Number)
        .unwrap()
        .field("price", FieldType::Double)
        .unwrap()
        .field("flag", FieldType::Boolean)
        .unwrap()
        .keyword("cat")
        .unwrap()
        .build()
}

struct Case {
    name: &'static str,
    build: fn() -> Query,
}

fn rng(lo: i64, hi: i64, field: &str) -> Query {
    Query::Range {
        field: field.into(),
        low: Some(encode_zvlong_be(lo).to_vec()),
        high: Some(encode_zvlong_be(hi).to_vec()),
        include_low: true,
        include_high: false,
    }
}

fn t(field: &str, w: &str) -> Query {
    Query::Term {
        field: field.into(),
        term: w.as_bytes().to_vec(),
        boost: 1.0,
    }
}

/// 查询集：与 ircompare::Cases 逐条等价（名称一致便于报告并排）。
fn cases(ds: &str) -> Vec<Case> {
    match ds {
        "en" => vec![
            Case {
                name: "term_common(body:the)",
                build: || t("body", "the"),
            },
            Case {
                name: "term_medium(body:people)",
                build: || t("body", "people"),
            },
            Case {
                name: "term_rare(body:tundra)",
                build: || t("body", "tundra"),
            },
            Case {
                name: "and(people,world)",
                build: || Query::And(vec![t("body", "people"), t("body", "world")]),
            },
            Case {
                name: "or4(fox,dog,river,night)",
                build: || {
                    Query::Or(vec![
                        t("body", "fox"),
                        t("body", "dog"),
                        t("body", "river"),
                        t("body", "night"),
                    ])
                },
            },
            Case {
                name: "phrase(quick brown)",
                build: || Query::Phrase {
                    field: "body".into(),
                    terms: vec![b"quick".to_vec(), b"brown".to_vec()],
                },
            },
            Case {
                name: "prefix(go*)",
                build: || Query::Prefix {
                    field: "body".into(),
                    prefix: b"go".to_vec(),
                },
            },
            Case {
                name: "wildcard(qu_ck)",
                // scrutari 语法 qu?ck；case 名与 iresearch `qu_ck` 对齐（等价语义）
                build: || Query::Wildcard {
                    field: "body".into(),
                    pattern: b"qu?ck".to_vec(),
                },
            },
            Case {
                name: "range(num 10k..20k)",
                build: || rng(10_000, 20_000, "num"),
            },
            Case {
                name: "field_exists(num)",
                build: || Query::FieldExists {
                    field: "num".into(),
                },
            },
            Case {
                name: "term(cat:news)",
                build: || t("cat", "news"),
            },
        ],
        "zh" => vec![
            Case {
                name: "term_common(body:数据)",
                build: || t("body", "数据"),
            },
            Case {
                name: "term_rare(body:基因组)",
                build: || t("body", "基因组"),
            },
            Case {
                name: "probe_term(全文)",
                build: || t("body", "全文"),
            },
            Case {
                name: "probe_term(索引)",
                build: || t("body", "索引"),
            },
            Case {
                // phrase = [全文,索引,全文,索引] 连续四 token 探针（分词探查用）
                name: "probe_phrase_t(全文索引全文索引)",
                build: || Query::Phrase {
                    field: "body".into(),
                    terms: vec![
                        "全文".as_bytes().to_vec(),
                        "索引".as_bytes().to_vec(),
                        "全文".as_bytes().to_vec(),
                        "索引".as_bytes().to_vec(),
                    ],
                },
            },
            Case {
                name: "or2(数据,系统)",
                build: || Query::Or(vec![t("body", "数据"), t("body", "系统")]),
            },
            Case {
                // 与 iresearch Phrase("倒排结构") 等价：两引擎 token 序列均为
                // [倒排,结构]（无全词重叠，tokens dump 验证）
                name: "phrase(倒排结构)",
                build: || Query::Phrase {
                    field: "body".into(),
                    terms: vec!["倒排".as_bytes().to_vec(), "结构".as_bytes().to_vec()],
                },
            },
        ],
        _ => vec![
            Case {
                name: "range_narrow(val 100..200)",
                build: || rng(100, 200, "val"),
            },
            Case {
                name: "range_medium(val 0..10000)",
                build: || rng(0, 10_000, "val"),
            },
            Case {
                name: "range_wide(val 1000..1e6)",
                build: || rng(1_000, 1_000_000, "val"),
            },
            Case {
                name: "field_exists(val)",
                build: || Query::FieldExists {
                    field: "val".into(),
                },
            },
            Case {
                name: "term(flag:1)",
                build: || t("flag", "1"),
            },
            Case {
                name: "and(range,cat=a)",
                build: || Query::And(vec![rng(0, 10_000, "val"), t("cat", "a")]),
            },
        ],
    }
}

/// count 模式（结果集对拍）：top_k=usize::MAX 全量收集 → hits.len()=全匹配数。
fn mode_count(index: &EasyIndex, ds: &str) {
    let s = index.searcher().expect("searcher");
    let only = env_or("COMPARE_ONLY", "");
    for c in cases(ds) {
        if !case_selected(c.name, &only) {
            continue;
        }
        let hits = s
            .search(
                &(c.build)(),
                &SearchOptions {
                    top_k: usize::MAX,
                    scorer: ScorerKind::Bm25,
                    use_wand: false,
                },
            )
            .expect("search");
        println!("T\t{ds}\t{}\t{}", c.name, hits.len());
    }
}

/// search 模式（时延）：每轮重建 Query（含 prepare，与 iresearch
/// NewQuery+Execute 全程对应），SearchOptions 与 comdriver TopN 对齐。
fn mode_search(index: &EasyIndex, ds: &str) {
    let s = index.searcher().expect("searcher");
    let warmup: usize = env_or("COMPARE_WARMUP", "10").parse().expect("warmup");
    let iters: usize = env_or("COMPARE_ITERS", "100").parse().expect("iters");
    let topk: usize = env_or("COMPARE_TOPK", "10").parse().expect("topk");
    let use_wand = env_or("COMPARE_WAND", "0") == "1";
    let only = env_or("COMPARE_ONLY", "");
    for c in cases(ds) {
        if !case_selected(c.name, &only) {
            continue;
        }
        let st = measure_iters(warmup, iters, || {
            let hits = s
                .search(
                    &(c.build)(),
                    &SearchOptions {
                        top_k: topk,
                        scorer: ScorerKind::Bm25,
                        use_wand,
                    },
                )
                .expect("search");
            std::hint::black_box(hits.len());
        });
        println!(
            "Q\t{ds}\t{}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{}",
            c.name,
            st.p50_ns as f64 / 1000.0,
            st.p99_ns as f64 / 1000.0,
            st.min_ns as f64 / 1000.0,
            st.mean_ns as f64 / 1000.0,
            st.iters,
        );
    }
}

/// index 模式：预载语料（不计入写耗时）→ 分批 add+commit → WRITE 行。
fn mode_index(ds: &str, corpus: &Path, index_dir: &PathBuf, commit_every: usize) {
    let schema = match ds {
        "en" => schema_en(),
        "zh" => schema_zh(),
        _ => schema_num(),
    };
    // 预载全部文档（不计时；与 ircompare 逐行解析同口径）
    let en = if ds == "en" {
        Some(load_en_jsonl(corpus))
    } else {
        None
    };
    let zh = if ds == "zh" {
        Some(load_zh_jsonl(corpus))
    } else {
        None
    };
    let num = if ds == "num" {
        Some(load_num_jsonl(corpus))
    } else {
        None
    };
    let docs_n = en.as_ref().map_or_else(
        || {
            zh.as_ref()
                .map_or_else(|| num.as_ref().unwrap().len(), |v| v.len())
        },
        |v| v.len(),
    );
    std::fs::remove_dir_all(index_dir).ok();
    std::fs::create_dir_all(index_dir).ok();

    let index = EasyIndex::open(
        Box::new(scrutari::directory::FsDirectory::new(index_dir).expect("fs dir")),
        schema,
        IndexOptions {
            segment_docs_max: commit_every,
            verify_checksums: false,
            auto_merge: None,
        },
    )
    .expect("open");

    let t0 = std::time::Instant::now();
    let mut i = 0usize;
    while i < docs_n {
        let end = (i + commit_every).min(docs_n);
        let mut w = index.writer();
        for j in i..end {
            let doc = if let Some(v) = &en {
                doc_en(&v[j])
            } else if let Some(v) = &zh {
                doc_zh(&v[j])
            } else {
                doc_num(&num.as_ref().unwrap()[j])
            };
            w.add_document(&doc).expect("add doc");
        }
        w.commit().expect("commit");
        i = end;
    }
    let secs = t0.elapsed().as_secs_f64();
    let bytes = dir_bytes(index_dir);
    println!(
        "WRITE\t{ds}\t{docs_n}\t{secs:.3}\t{:.0}\t{bytes}\t{:.1}",
        docs_n as f64 / secs,
        vm_hwm_mb()
    );
    std::mem::forget(index); // 保留索引目录供 search/count 模式复用
}

fn doc_en(d: &crate::corpus::EnDoc) -> Document {
    Document::new()
        .text("pk", d.pk.clone())
        .text("title", d.title.clone())
        .text("body", d.body.clone())
        .number("num", d.num)
        .double("price", d.price)
        .boolean("flag", d.flag)
        .text("cat", d.cat)
}

fn doc_zh(d: &crate::corpus::ZhDoc) -> Document {
    Document::new()
        .text("pk", d.pk.clone())
        .text("title", d.title.clone())
        .text("body", d.body.clone())
        .number("num", d.num)
        .text("cat", d.cat)
}

fn doc_num(d: &crate::corpus::NumDoc) -> Document {
    Document::new()
        .text("pk", d.pk.clone())
        .number("val", d.val_u32 as i64)
        .double("price", d.price)
        .boolean("flag", d.flag)
        .text("cat", d.cat)
}

#[test]
#[ignore = "compare bench: COMPARE_MODE=... cargo test --release -p scrutari-bench --all-features compare_bench -- --ignored --nocapture"]
fn compare_bench() {
    let mode = env_or("COMPARE_MODE", "index");
    let ds = env_or("COMPARE_DATASET", "en");
    let corpus = PathBuf::from(env_or("COMPARE_CORPUS", "/root/corpus/en.jsonl"));
    let index_dir = PathBuf::from(env_or("COMPARE_INDEX", "/tmp/sr-bench/en"));
    let commit_every: usize = env_or("COMPARE_COMMIT_EVERY", "20000").parse().expect("ce");

    match mode.as_str() {
        "index" => mode_index(&ds, &corpus, &index_dir, commit_every),
        "count" => {
            let index = open_index(&ds, &index_dir);
            mode_count(&index, &ds);
        }
        "search" => {
            let index = open_index(&ds, &index_dir);
            mode_search(&index, &ds);
        }
        m => panic!("unknown COMPARE_MODE: {m}"),
    }
}

fn open_index(ds: &str, index_dir: &Path) -> EasyIndex {
    let schema = match ds {
        "en" => schema_en(),
        "zh" => schema_zh(),
        _ => schema_num(),
    };
    // COMPARE_DIR=fs|mmap（读路径 A/B 实验；M10a 发现 FsDirectory 惰性
    // FileSlice 每块访问走 pread 系统调用，term_common 计时区内 6.3% 内核读）
    let dir: Box<dyn scrutari::directory::Directory> = match env_or("COMPARE_DIR", "fs").as_str() {
        "mmap" => Box::new(scrutari::directory::MmapDirectory::new(index_dir).expect("mmap dir")),
        _ => Box::new(scrutari::directory::FsDirectory::new(index_dir).expect("fs dir")),
    };
    EasyIndex::open(
        dir,
        schema,
        IndexOptions {
            segment_docs_max: usize::MAX,
            verify_checksums: false,
            auto_merge: None,
        },
    )
    .expect("reopen")
}
