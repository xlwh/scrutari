//! 系统级基准：索引打开/冷读、并发读吞吐与 MVCC 快照语义。
//!
//! 运行（release）：
//! `cargo test --release -p scrutari-bench --all-features bench_system -- --ignored --nocapture --test-threads=1`
//!
//! - `bench_system_open_cold`：`SYS_MODE=build` 建盘上索引；`SYS_MODE=measure`
//!   重新打开并测 open/searcher/first-query（冷读需外部 drop_caches）。
//!   `SYS_KIND=fs|mmap`、`SYS_DIR=<dir>`、`SYS_N=<docs>`。
//! - `bench_system_parallel_read`：多线程独立 searcher 混合查询吞吐。

use crate::corpus::{load_or_gen_en, EnDoc};
use crate::metrics::{measure_iters, ALLOC};
use scrutari::common::zv::encode_zvlong_be;
use scrutari::directory::{Directory, FsDirectory, MmapDirectory};
use scrutari::index::IndexOptions;
use scrutari::search::scorer::ScorerKind;
use scrutari::search::{Hit, Query, SearchOptions};
use scrutari_easy::{Document, EasyIndex, FieldType, SchemaBuilder};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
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

fn mk_doc(d: &EnDoc) -> Document {
    Document::new()
        .text("pk", d.pk.clone())
        .text("title", d.title.clone())
        .text("body", d.body.clone())
        .number("num", d.num)
        .double("price", d.price)
        .boolean("flag", d.flag)
        .text("cat", d.cat)
}

/// P8：SYS_AUTO_MERGE=1 启用自动段合并（参数 env 同 e2e_bench：SYS_AM_*）。
fn sys_auto_merge() -> Option<scrutari::index::merge::AutoMergePolicy> {
    if std::env::var("SYS_AUTO_MERGE").is_err() {
        return None;
    }
    let u = |k: &str, d: usize| -> usize {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    Some(scrutari::index::merge::AutoMergePolicy {
        max_segments: u("SYS_AM_MAX_SEGS", 12),
        max_merge_segments: u("SYS_AM_MERGE_K", 8),
        max_merge_docs: u("SYS_AM_MAX_DOCS", 200_000) as u32,
        // P14：SYS_AM_BG=1 → commit 后后台线程合并
        background: std::env::var("SYS_AM_BG").is_ok(),
    })
}

fn open_with_kind(dir: &Path, kind: &str, schema: scrutari_easy::Schema) -> EasyIndex {
    let backend: Box<dyn Directory> = match kind {
        "mmap" => Box::new(MmapDirectory::new(dir).expect("mmap dir")),
        _ => Box::new(FsDirectory::new(dir).expect("fs dir")),
    };
    EasyIndex::open(
        backend,
        schema,
        IndexOptions {
            segment_docs_max: 20_000,
            verify_checksums: false,
            auto_merge: None,
        },
    )
    .expect("open")
}

fn search_opts() -> SearchOptions {
    SearchOptions {
        top_k: 10,
        scorer: ScorerKind::Bm25,
        use_wand: false,
    }
}

/// 代表性查询集（每次重建 Query，包含 prepare 开销）。
fn build_queries() -> Vec<(&'static str, Query)> {
    let t = |f: &str, w: &str| Query::Term {
        field: f.into(),
        term: w.as_bytes().to_vec(),
        boost: 1.0,
    };
    vec![
        ("term(people)", t("body", "people")),
        (
            "or4(fox,dog,river,night)",
            Query::Or(vec![
                t("body", "fox"),
                t("body", "dog"),
                t("body", "river"),
                t("body", "night"),
            ]),
        ),
        (
            "phrase(quick brown)",
            Query::Phrase {
                field: "body".into(),
                terms: vec![b"quick".to_vec(), b"brown".to_vec()],
            },
        ),
        (
            "prefix(go*)",
            Query::Prefix {
                field: "body".into(),
                prefix: b"go".to_vec(),
            },
        ),
        (
            "range(num 10k..20k)",
            Query::Range {
                field: "num".into(),
                low: Some(encode_zvlong_be(10_000).to_vec()),
                high: Some(encode_zvlong_be(20_000).to_vec()),
                include_low: true,
                include_high: false,
            },
        ),
        (
            "field_exists(num)",
            Query::FieldExists {
                field: "num".into(),
            },
        ),
    ]
}

fn hits_checksum(hits: &[Hit]) -> u64 {
    let mut sum = hits.len() as u64;
    for h in hits {
        sum = sum
            .wrapping_mul(1_000_003)
            .wrapping_add(h.segment as u64)
            .wrapping_mul(1_000_003)
            .wrapping_add(h.doc as u64);
    }
    sum
}

/// 建索引（SYS_MODE=build）或重新打开做 open/冷读测量（SYS_MODE=measure）。
#[test]
#[ignore = "release bench"]
fn bench_system_open_cold() {
    let mode = env_or("SYS_MODE", "build");
    let dir = PathBuf::from(env_or(
        "SYS_DIR",
        "/root/work/scrutari-perf-results/idx-en-100k",
    ));
    let n = env_usize("SYS_N", 100_000);
    if mode == "build" {
        let docs = load_or_gen_en(n, 20261210);
        let auto_merge = sys_auto_merge();
        let am_bg = auto_merge.as_ref().map(|p| p.background).unwrap_or(false);
        let seg_docs = env_usize("SYS_SEG_DOCS", 20_000).max(1);
        let index = EasyIndex::open(
            Box::new(FsDirectory::new(&dir).expect("fs dir")),
            en_schema(),
            IndexOptions {
                segment_docs_max: seg_docs,
                verify_checksums: false,
                auto_merge,
            },
        )
        .expect("open");
        let t0 = Instant::now();
        let mut i = 0usize;
        while i < n {
            let end = (i + seg_docs).min(n);
            let mut w = index.writer();
            for d in &docs[i..end] {
                w.add_document(&mk_doc(d)).expect("add doc");
            }
            w.commit().expect("commit");
            i = end;
        }
        let secs = t0.elapsed().as_secs_f64();
        if am_bg {
            index.wait_background_merge();
        }
        println!(
            "SYS_BUILD\tdir={}\tn={n}\twrite_s={secs:.3}\tdocs_per_s={:.0}\tsegments={}",
            dir.display(),
            n as f64 / secs,
            index.index_meta().segments.len()
        );
        return;
    }
    let kind = env_or("SYS_KIND", "mmap");
    let t0 = Instant::now();
    let index = open_with_kind(&dir, &kind, en_schema());
    let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
    // searcher 打开（IndexReader::open：文件打开/mmap + 段元数据解析）
    let mut opens = Vec::new();
    for _ in 0..10 {
        let t = Instant::now();
        let s = index.searcher().expect("searcher");
        opens.push(t.elapsed().as_secs_f64() * 1000.0);
        drop(s);
    }
    opens.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!(
        "SYS_OPEN\tkind={kind}\tn={n}\tindex_open_ms={open_ms:.2}\tsearcher_open_ms_med={:.2}\tsearcher_open_ms_min={:.2}",
        opens[opens.len() / 2],
        opens[0]
    );
    let s = index.searcher().expect("searcher");
    assert_eq!(s.live_doc_count() as usize, n);
    let iters = env_usize("SYS_ITERS", 30);
    let only = env_or("SYS_ONLY", "");
    let mut qs = build_queries();
    qs.push((
        "regex(th.*)",
        Query::Regex {
            field: "body".into(),
            pattern: b"th.*".to_vec(),
        },
    ));
    qs.push((
        "regex(qu.*ck)",
        Query::Regex {
            field: "body".into(),
            pattern: b"qu.*ck".to_vec(),
        },
    ));
    for (name, q) in qs {
        if !name.contains(&only) {
            continue;
        }
        let t = Instant::now();
        let hits = s.search(&q, &search_opts()).expect("search");
        let first_us = t.elapsed().as_secs_f64() * 1e6;
        std::hint::black_box(hits_checksum(&hits));
        let st = measure_iters(3, iters, || {
            let hits = s.search(&q, &search_opts()).expect("search");
            std::hint::black_box(hits.len());
        });
        println!(
            "SYS_COLD\tkind={kind}\t{name:<26}\tfirst_us={first_us:>9.1}\twarm_p50_us={:>9.1}",
            st.p50_ns as f64 / 1000.0
        );
    }
}

/// 并发读吞吐：每线程独立 EasyReader，混合查询集；校验结果与单线程一致。
#[test]
#[ignore = "release bench"]
fn bench_system_parallel_read() {
    let n = env_usize("SYS_N", 100_000);
    let threads_list: Vec<usize> = env_or("SYS_THREADS", "1,2,4,8,16")
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    let per_thread_iters = env_usize("SYS_ITERS", 120);
    let tmp = tempfile::tempdir().expect("tmpdir");
    let docs = load_or_gen_en(n, 20261210);
    let index = EasyIndex::open(
        Box::new(FsDirectory::new(tmp.path().join("idx")).expect("fs dir")),
        en_schema(),
        IndexOptions {
            segment_docs_max: 20_000,
            verify_checksums: false,
            auto_merge: None,
        },
    )
    .expect("open");
    let mut i = 0usize;
    while i < n {
        let end = (i + 20_000).min(n);
        let mut w = index.writer();
        for d in &docs[i..end] {
            w.add_document(&mk_doc(d)).expect("add doc");
        }
        w.commit().expect("commit");
        i = end;
    }
    // 读后端：fs 复用写索引的 searcher；mmap 另开只读索引（与 compare_bench 同口径）
    let read_kind = env_or("SYS_READ_KIND", "fs");
    let mmap_index = if read_kind == "mmap" {
        Some(open_with_kind(&tmp.path().join("idx"), "mmap", en_schema()))
    } else {
        None
    };
    let open_reader = || match &mmap_index {
        Some(ri) => ri.searcher().expect("searcher"),
        None => index.searcher().expect("searcher"),
    };
    let queries = build_queries();
    let queries_per_round = queries.len();
    assert_eq!(
        per_thread_iters % queries_per_round,
        0,
        "SYS_ITERS 须为查询集大小的整数倍"
    );
    // 关闭分配跟踪：全局原子计数在多线程高频 alloc 下会人为制造缓存行竞争
    ALLOC.set_enabled(false);
    // 单线程参考校验和（每线程循环 = rounds 轮完整查询集）
    let round_sum = {
        let s = open_reader();
        let mut acc = 0u64;
        for (_, q) in &queries {
            let hits = s.search(q, &search_opts()).expect("search");
            acc = acc.wrapping_add(hits_checksum(&hits));
        }
        acc
    };
    let expected = round_sum.wrapping_mul((per_thread_iters / queries_per_round) as u64);
    let qref = &queries;
    for &t in &threads_list {
        let readers: Vec<_> = (0..t).map(|_| open_reader()).collect();
        let t0 = Instant::now();
        let sums: Vec<u64> = std::thread::scope(|scope| {
            let handles: Vec<_> = readers
                .into_iter()
                .map(|s| {
                    scope.spawn(move || {
                        let mut acc = 0u64;
                        for k in 0..per_thread_iters {
                            let (_, q) = &qref[k % queries_per_round];
                            let hits = s.search(q, &search_opts()).expect("search");
                            acc = acc.wrapping_add(hits_checksum(&hits));
                        }
                        acc
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().expect("join")).collect()
        });
        let secs = t0.elapsed().as_secs_f64();
        let total_queries = t * per_thread_iters;
        for sum in &sums {
            assert_eq!(*sum, expected, "并发读结果校验和不一致");
        }
        println!(
            "SYS_PARALLEL\tkind={read_kind}\tthreads={t}\tqueries={total_queries}\tsecs={secs:.3}\tqps={:.0}\tus_per_q={:.1}\tchecksum=ok",
            total_queries as f64 / secs,
            secs * 1e6 / total_queries as f64
        );
    }
    ALLOC.set_enabled(true);
}

/// 段数对查询的影响与 consolidate 收益（默认 1M 文档 / 50 段 → 1 段）。
#[test]
#[ignore = "release bench"]
fn bench_system_consolidate() {
    let mode = env_or("SYS_MODE", "measure");
    let dir = PathBuf::from(env_or("SYS_DIR", "/root/work/bench-data/idx-en-1m"));
    let kind = env_or("SYS_KIND", "mmap");
    let n = env_usize("SYS_N", 1_000_000);
    let iters = env_usize("SYS_ITERS", 20);
    if mode == "build" {
        let docs = load_or_gen_en(n, 20261210);
        let index = open_with_kind(&dir, "fs", en_schema());
        let t0 = Instant::now();
        let mut i = 0usize;
        while i < n {
            let end = (i + 20_000).min(n);
            let mut w = index.writer();
            for d in &docs[i..end] {
                w.add_document(&mk_doc(d)).expect("add doc");
            }
            w.commit().expect("commit");
            i = end;
        }
        println!(
            "SEG_BUILD\tn={n}\twrite_s={:.3}\tsegments={}",
            t0.elapsed().as_secs_f64(),
            index.index_meta().segments.len()
        );
        return;
    }
    if mode == "consolidate" {
        let index = open_with_kind(&dir, "fs", en_schema());
        let before = index.index_meta().segments.len();
        let t0 = Instant::now();
        let gen = index
            .consolidate(&scrutari::index::merge::DocsPolicy {
                below_docs: u32::MAX,
            })
            .expect("consolidate");
        let secs = t0.elapsed().as_secs_f64();
        let after = index.index_meta().segments.len();
        println!(
            "SEG_CONSOLIDATE\tsegments_before={before}\tsegments_after={after}\tsecs={secs:.3}\tnew_gen={gen:?}"
        );
        return;
    }
    let index = open_with_kind(&dir, &kind, en_schema());
    let segments = index.index_meta().segments.len();
    let s = index.searcher().expect("searcher");
    assert_eq!(s.live_doc_count() as usize, n);
    let t = |f: &str, w: &str| Query::Term {
        field: f.into(),
        term: w.as_bytes().to_vec(),
        boost: 1.0,
    };
    let queries: Vec<(&str, Query)> = vec![
        ("term(the)", t("body", "the")),
        ("term(tundra)", t("body", "tundra")),
        (
            "or4(fox,dog,river,night)",
            Query::Or(vec![
                t("body", "fox"),
                t("body", "dog"),
                t("body", "river"),
                t("body", "night"),
            ]),
        ),
        (
            "phrase(quick brown)",
            Query::Phrase {
                field: "body".into(),
                terms: vec![b"quick".to_vec(), b"brown".to_vec()],
            },
        ),
        (
            "prefix(go*)",
            Query::Prefix {
                field: "body".into(),
                prefix: b"go".to_vec(),
            },
        ),
        (
            "regex(th.*)",
            Query::Regex {
                field: "body".into(),
                pattern: b"th.*".to_vec(),
            },
        ),
        (
            "range(num 10k..20k)",
            Query::Range {
                field: "num".into(),
                low: Some(encode_zvlong_be(10_000).to_vec()),
                high: Some(encode_zvlong_be(20_000).to_vec()),
                include_low: true,
                include_high: false,
            },
        ),
        (
            "field_exists(num)",
            Query::FieldExists {
                field: "num".into(),
            },
        ),
    ];
    for (name, q) in &queries {
        let st = measure_iters(2, iters, || {
            let hits = s.search(q, &search_opts()).expect("search");
            std::hint::black_box(hits.len());
        });
        println!(
            "SEG_QUERY\tkind={kind}\tsegments={segments}\t{name:<26}\tp50_us={:>9.1}",
            st.p50_ns as f64 / 1000.0
        );
    }
}

/// P11：fastfield 点查基准（`EasyReader::value`：顺序扫 vs 随机访问）。
#[test]
#[ignore]
fn bench_system_ffget() {
    let dir = PathBuf::from(env_or("SYS_DIR", "/root/work/bench-data/idx-en-100k"));
    let kind = env_or("SYS_KIND", "fs");
    let iters = env_usize("SYS_ITERS", 5);
    let index = open_with_kind(&dir, &kind, en_schema());
    let s = index.searcher().expect("searcher");
    let hits = s
        .search(
            &Query::FieldExists {
                field: "num".into(),
            },
            &SearchOptions {
                top_k: 100_000,
                scorer: ScorerKind::None,
                use_wand: false,
            },
        )
        .expect("search");
    let n = hits.len().max(1);
    let seq = measure_iters(iters, 1, || {
        let mut acc = 0u64;
        for h in &hits {
            acc ^= s.value(h, "num").unwrap().map(|v| v.as_u64()).unwrap_or(0);
        }
        std::hint::black_box(acc);
    });
    // 确定性 Fisher-Yates 打乱访问顺序（随机点查）
    let mut order: Vec<usize> = (0..hits.len()).collect();
    let mut st = 0x9E37_79B9_7F4A_7C15u64;
    for i in (1..order.len()).rev() {
        st = st
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let j = (st >> 33) as usize % (i + 1);
        order.swap(i, j);
    }
    let rnd = measure_iters(iters, 1, || {
        let mut acc = 0u64;
        for &i in &order {
            acc ^= s.value(&hits[i], "num").unwrap().map(|v| v.as_u64()).unwrap_or(0);
        }
        std::hint::black_box(acc);
    });
    println!(
        "SEG_FFGET\tkind={kind}\tn={n}\tseq_ns={:.1}\trnd_ns={:.1}",
        seq.p50_ns as f64 / n as f64,
        rnd.p50_ns as f64 / n as f64
    );
}

/// MVCC 快照语义：旧 reader 在写者提交后仍读旧快照，新 reader 看到新数据。
#[test]
fn test_snapshot_isolation_mvcc() {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let docs = load_or_gen_en(1_000, 7);
    let index = EasyIndex::open(
        Box::new(FsDirectory::new(tmp.path().join("idx")).expect("fs dir")),
        en_schema(),
        IndexOptions {
            segment_docs_max: 20_000,
            verify_checksums: false,
            auto_merge: None,
        },
    )
    .expect("open");
    {
        let mut w = index.writer();
        for d in &docs {
            w.add_document(&mk_doc(d)).expect("add doc");
        }
        w.commit().expect("commit");
    }
    let s_old = index.searcher().expect("searcher");
    assert_eq!(s_old.live_doc_count(), 1_000);
    {
        let mut w = index.writer();
        for d in &docs[..100] {
            w.add_document(&mk_doc(d)).expect("add doc");
        }
        w.commit().expect("commit");
    }
    assert_eq!(s_old.live_doc_count(), 1_000, "旧快照不应看到新提交");
    let s_new = index.searcher().expect("searcher");
    assert_eq!(s_new.live_doc_count(), 1_100);
}
