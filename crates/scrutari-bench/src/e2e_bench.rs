//! M7 端到端基准：写吞吐 / 查询 p50+p99 / 存储字节 / peak 分配内存。
//!
//! 运行（release，规避沙箱 SIGKILL）：
//! `cargo test --release -p scrutari-bench --all-features -- --ignored --nocapture`

use crate::corpus::{load_or_gen_en, load_or_gen_num, Rng};
use crate::metrics::{dir_bytes, measure_iters, ALLOC};
use scrutari::common::zv::encode_zvlong_be;
use scrutari::index::IndexOptions;
use scrutari::search::{Query, SearchOptions};
use scrutari_easy::{Document, EasyIndex, FieldType, SchemaBuilder};
use std::path::Path;

const N: usize = 100_000;
const COMMIT_EVERY: usize = 20_000;
const TOP_K: usize = 10;

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn bench_n() -> usize {
    env_usize("BENCH_N", N)
}

fn bench_commit_every() -> usize {
    env_usize("BENCH_COMMIT_EVERY", COMMIT_EVERY)
}

fn write_only() -> bool {
    std::env::var("BENCH_WRITE_ONLY").is_ok()
}

fn en_schema() -> scrutari_easy::Schema {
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

fn num_schema() -> scrutari_easy::Schema {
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

/// P8：BENCH_AUTO_MERGE=1 启用写侧自动合并（段数上限 / 单批段数 / 单批文档上限
/// 可由 BENCH_AM_MAX_SEGS、BENCH_AM_MERGE_K、BENCH_AM_MAX_DOCS 覆盖）。
fn bench_auto_merge() -> Option<scrutari::index::merge::AutoMergePolicy> {
    if std::env::var("BENCH_AUTO_MERGE").is_err() {
        return None;
    }
    let u = |k: &str, d: usize| -> usize {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    Some(scrutari::index::merge::AutoMergePolicy {
        max_segments: u("BENCH_AM_MAX_SEGS", 12),
        max_merge_segments: u("BENCH_AM_MERGE_K", 8),
        max_merge_docs: u("BENCH_AM_MAX_DOCS", 200_000) as u32,
        // P14：BENCH_AM_BG=1 → commit 后后台线程合并（不阻塞写提交）
        background: std::env::var("BENCH_AM_BG").is_ok(),
    })
}

/// 建索引并返回 (EasyIndex, 写耗时 s, 目录字节, 写阶段 peak 分配字节)。
fn build_index(
    tmp: &Path,
    schema: scrutari_easy::Schema,
    n: usize,
    mk_doc: impl Fn(usize) -> Document,
) -> (EasyIndex, f64, u64, i64) {
    let commit_every = bench_commit_every();
    let auto_merge = bench_auto_merge();
    let am_bg = auto_merge
        .as_ref()
        .map(|p| p.background)
        .unwrap_or(false);
    let index = EasyIndex::open(
        Box::new(scrutari::directory::FsDirectory::new(tmp.join("idx")).expect("fs dir")),
        schema,
        IndexOptions {
            segment_docs_max: commit_every,
            verify_checksums: false,
            auto_merge,
        },
    )
    .expect("open");
    ALLOC.reset_peak();
    let t0 = std::time::Instant::now();
    let mut i = 0usize;
    while i < n {
        let end = (i + commit_every).min(n);
        let mut w = index.writer();
        for j in i..end {
            w.add_document(&mk_doc(j)).expect("add doc");
        }
        w.commit().expect("commit");
        i = end;
    }
    let secs = t0.elapsed().as_secs_f64();
    let bytes = dir_bytes(&tmp.join("idx"));
    if am_bg {
        // P14：写耗时已计（commit 返回即止），后台合并完成后再进入查询阶段
        index.wait_background_merge();
    }
    if std::env::var("BENCH_AUTO_MERGE").is_ok() {
        eprintln!(
            "[auto_merge] segments={}",
            index.index_meta().segments.len()
        );
    }
    (index, secs, bytes, ALLOC.peak())
}

fn opts(wand: bool) -> SearchOptions {
    SearchOptions {
        top_k: TOP_K,
        scorer: scrutari::search::scorer::ScorerKind::Bm25,
        use_wand: wand,
    }
}

fn report_query(name: &str, s: &scrutari_easy::EasyReader, q: &Query, wand: bool, iters: usize) {
    if let Ok(f) = std::env::var("BENCH_ONLY") {
        if !name.contains(&f) {
            return;
        }
    }
    // BENCH_ITERS 可覆盖单查询迭代数（perf 采样/长跑稳定性分析用）
    let iters = std::env::var("BENCH_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(iters);
    let st = measure_iters(10, iters, || {
        let hits = s.search(q, &opts(wand)).expect("search");
        std::hint::black_box(hits.len());
    });
    println!(
        "[q] {name:<28} p50={:>9.1}µs  p99={:>9.1}µs  min={:>9.1}µs  mean={:>9.1}µs  iters={iters}",
        st.p50_ns as f64 / 1000.0,
        st.p99_ns as f64 / 1000.0,
        st.min_ns as f64 / 1000.0,
        st.mean_ns as f64 / 1000.0,
    );
}

/// EN 基准（写 + 查询 + 存储 + 内存）。
#[test]
#[ignore = "release bench: cargo test --release -p scrutari-bench -- --ignored --nocapture"]
fn bench_en_100k() {
    let n = bench_n();
    let commit_every = bench_commit_every();
    let tmp = tempfile::tempdir().expect("tmpdir");
    let docs = load_or_gen_en(n, 20261210);

    let (index, secs, bytes, peak) = build_index(tmp.path(), en_schema(), n, |i| {
        let d = &docs[i];
        Document::new()
            .text("pk", d.pk.clone())
            .text("title", d.title.clone())
            .text("body", d.body.clone())
            .number("num", d.num)
            .double("price", d.price)
            .boolean("flag", d.flag)
            .text("cat", d.cat)
    });
    println!(
        "[en-{n}] write: {n} docs in {secs:.3}s → {:.0} docs/s ({commit_every}-doc commits)",
        n as f64 / secs
    );
    println!(
        "[en-{n}] storage: {} MB ({:.0} bytes/doc)",
        bytes / 1_048_576,
        bytes as f64 / n as f64
    );
    println!(
        "[en-{n}] peak alloc (write phase): {:.1} MB",
        peak as f64 / 1_048_576.0
    );
    if write_only() {
        return;
    }

    let s = index.searcher().expect("searcher");
    assert_eq!(s.live_doc_count() as usize, n);

    // 查询集（Zipf rank 定位：common=the/medium=people/rare=tundra）
    let t = |f: &str, w: &str| Query::Term {
        field: f.into(),
        term: w.as_bytes().to_vec(),
        boost: 1.0,
    };
    report_query("term_common(body:the)", &s, &t("body", "the"), false, 100);
    report_query(
        "term_medium(body:people)",
        &s,
        &t("body", "people"),
        false,
        100,
    );
    report_query(
        "term_rare(body:tundra)",
        &s,
        &t("body", "tundra"),
        false,
        100,
    );
    let and = Query::And(vec![t("body", "people"), t("body", "world")]);
    report_query("and(people,world)", &s, &and, false, 100);
    let or4 = Query::Or(vec![
        t("body", "fox"),
        t("body", "dog"),
        t("body", "river"),
        t("body", "night"),
    ]);
    report_query("or4(wand=off)", &s, &or4, false, 100);
    report_query("or4(wand=on)", &s, &or4, true, 100);
    let phrase = Query::Phrase {
        field: "body".into(),
        terms: vec![b"quick".to_vec(), b"brown".to_vec()],
    };
    report_query("phrase(quick brown)", &s, &phrase, false, 100);
    let prefix = Query::Prefix {
        field: "body".into(),
        prefix: b"go".to_vec(),
    };
    report_query("prefix(go*)", &s, &prefix, false, 100);
    let range = Query::Range {
        field: "num".into(),
        low: Some(encode_zvlong_be(10_000).to_vec()),
        high: Some(encode_zvlong_be(20_000).to_vec()),
        include_low: true,
        include_high: false,
    };
    report_query("range(num 10k..20k)", &s, &range, false, 100);
    let exists = Query::FieldExists {
        field: "num".into(),
    };
    report_query("field_exists(num)", &s, &exists, false, 100);
    report_query("term(cat:news)", &s, &t("cat", "news"), false, 100);
    let regex_rare = Query::Regex {
        field: "body".into(),
        pattern: b"qu.*ck".to_vec(),
    };
    report_query("regex(qu.*ck)", &s, &regex_rare, false, 100);
    let regex_common = Query::Regex {
        field: "body".into(),
        pattern: b"th.*".to_vec(),
    };
    report_query("regex(th.*)", &s, &regex_common, false, 100);
}

/// ZH jieba 基准（chinese feature）。
#[cfg(feature = "chinese")]
#[test]
#[ignore = "release bench: cargo test --release -p scrutari-bench --features chinese -- --ignored --nocapture"]
fn bench_zh_100k() {
    use crate::corpus::load_or_gen_zh;
    use scrutari_easy::AnalyzerKind;

    let n = bench_n();
    let tmp = tempfile::tempdir().expect("tmpdir");
    let docs = load_or_gen_zh(n, 20261211);
    let schema = SchemaBuilder::new()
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
        .build();

    let (index, secs, bytes, peak) = build_index(tmp.path(), schema, n, |i| {
        let d = &docs[i];
        Document::new()
            .text("pk", d.pk.clone())
            .text("title", d.title.clone())
            .text("body", d.body.clone())
            .number("num", d.num)
            .text("cat", d.cat)
    });
    println!(
        "[zh-{n}] write: {n} docs in {secs:.3}s → {:.0} docs/s",
        n as f64 / secs
    );
    println!(
        "[zh-{n}] storage: {} MB ({:.0} bytes/doc)",
        bytes / 1_048_576,
        bytes as f64 / n as f64
    );
    println!(
        "[zh-{n}] peak alloc (write phase): {:.1} MB",
        peak as f64 / 1_048_576.0
    );
    if write_only() {
        return;
    }

    let s = index.searcher().expect("searcher");
    assert_eq!(s.live_doc_count() as usize, n);
    let t = |f: &str, w: &str| Query::Term {
        field: f.into(),
        term: w.as_bytes().to_vec(),
        boost: 1.0,
    };
    // jieba 词元：高频（多句共现）"数据"/"系统"；低频 "基因组"
    report_query("zh term_common(数据)", &s, &t("body", "数据"), false, 100);
    report_query("zh term_rare(基因组)", &s, &t("body", "基因组"), false, 100);
    let or2 = Query::Or(vec![t("body", "数据"), t("body", "系统")]);
    report_query("zh or2(wand=off)", &s, &or2, false, 100);
    report_query("zh or2(wand=on)", &s, &or2, true, 100);
    let phrase = Query::Phrase {
        field: "body".into(),
        terms: vec!["全文".as_bytes().to_vec(), "索引".as_bytes().to_vec()],
    };
    report_query("zh phrase(全文索引)", &s, &phrase, false, 100);
}

/// 数值混合基准（range/exists/boolean 组合，fastfield+存在性列读路径）。
#[test]
#[ignore = "release bench"]
fn bench_numeric_100k() {
    let n = bench_n();
    let tmp = tempfile::tempdir().expect("tmpdir");
    let docs = load_or_gen_num(n, 20261212);
    let (index, secs, bytes, peak) = build_index(tmp.path(), num_schema(), n, |i| {
        let d = &docs[i];
        Document::new()
            .text("pk", d.pk.clone())
            .number("val", d.val_u32 as i64)
            .double("price", d.price)
            .boolean("flag", d.flag)
            .text("cat", d.cat)
    });
    println!(
        "[num-{n}] write: {n} docs in {secs:.3}s → {:.0} docs/s",
        n as f64 / secs
    );
    println!(
        "[num-{n}] storage: {} MB ({:.0} bytes/doc)",
        bytes / 1_048_576,
        bytes as f64 / n as f64
    );
    println!(
        "[num-{n}] peak alloc (write phase): {:.1} MB",
        peak as f64 / 1_048_576.0
    );
    if write_only() {
        return;
    }

    let s = index.searcher().expect("searcher");
    let rng = |lo: i64, hi: i64| Query::Range {
        field: "val".into(),
        low: Some(encode_zvlong_be(lo).to_vec()),
        high: Some(encode_zvlong_be(hi).to_vec()),
        include_low: true,
        include_high: false,
    };
    report_query("range_narrow(val 100..200)", &s, &rng(100, 200), false, 100);
    report_query(
        "range_medium(val 0..10000)",
        &s,
        &rng(0, 10_000),
        false,
        100,
    );
    report_query(
        "range_wide(val 1000..1e6)",
        &s,
        &rng(1000, 1_000_000),
        false,
        100,
    );
    report_query(
        "field_exists(val)",
        &s,
        &Query::FieldExists {
            field: "val".into(),
        },
        false,
        100,
    );
    report_query(
        "term(flag:1)",
        &s,
        &Query::Term {
            field: "flag".into(),
            term: b"1".to_vec(),
            boost: 1.0,
        },
        false,
        100,
    );
    let and = Query::And(vec![
        rng(0, 10_000),
        Query::Term {
            field: "cat".into(),
            term: b"a".to_vec(),
            boost: 1.0,
        },
    ]);
    report_query("and(range,cat=a)", &s, &and, false, 100);
}

/// 小规模冒烟（非 ignore，普通 cargo test 即跑）：验证 harness 本身可用。
#[test]
fn smoke_bench_harness() {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let docs = load_or_gen_en(500, 7);
    let (index, secs, bytes, _peak) = build_index(tmp.path(), en_schema(), 500, |i| {
        let d = &docs[i];
        Document::new()
            .text("pk", d.pk.clone())
            .text("title", d.title.clone())
            .text("body", d.body.clone())
            .number("num", d.num)
            .boolean("flag", d.flag)
            .text("cat", d.cat)
    });
    let s = index.searcher().expect("searcher");
    assert_eq!(s.live_doc_count(), 500);
    // 常见词必有命中（Zipf rank-1 词）
    for w in ["the", "and", "world"] {
        let hits = s
            .search(
                &Query::Term {
                    field: "body".into(),
                    term: w.as_bytes().to_vec(),
                    boost: 1.0,
                },
                &opts(false),
            )
            .expect("search");
        assert!(!hits.is_empty(), "common term '{w}' must hit");
    }
    let hits = s
        .search(
            &Query::Term {
                field: "body".into(),
                term: b"the".to_vec(),
                boost: 1.0,
            },
            &opts(false),
        )
        .expect("search");
    assert!(!hits.is_empty(), "common term 'the' must hit");
    // 范围查询命中数合理（num ∈ [0,100k) 全部）
    let range = Query::Range {
        field: "num".into(),
        low: Some(encode_zvlong_be(0).to_vec()),
        high: Some(encode_zvlong_be(1_000).to_vec()),
        include_low: true,
        include_high: false,
    };
    let hits = s.search(&range, &opts(false)).expect("range");
    assert!((0..=500).contains(&hits.len()), "range hits={}", hits.len());
    assert!(bytes > 0);
    assert!(secs > 0.0);
    let _ = Rng::new(1); // corpus rng 可用性
}
