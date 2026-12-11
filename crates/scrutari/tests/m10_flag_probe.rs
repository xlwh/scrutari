//! M10 topk 剪枝等价性回归测试（原临时探针转正——本测试在 M10 期间抓出
//! θ 剪枝 strict 阈值的过剪缺陷，保留为常驻回归）。
//!
//! 两个验证面：
//! 1. 自建 4k 索引（PROBE_INDEX 未设）：flag 场景（freq=false、无 norms、
//!    全平局多段）——topk 与全排序 k∈{1,10,100,1000} 逐项等价；
//! 2. PROBE_INDEX=<dir>：直接打开既有真实索引（跨块 term 的 topk 等价，
//!    变 freq + 变 norms 场景）。
//!
//! 运行：`cargo test -p scrutari --all-features --test m10_flag_probe`
//! （真实索引：`PROBE_INDEX=/tmp/sr-bench-num cargo test ... -- --nocapture`）

use scrutari::directory::FsDirectory;
use scrutari::index::{FieldFeatures, IndexOptions, IndexWriter};
use scrutari::search::scorer::ScorerKind;
use scrutari::search::{prepare, search, Query, SearchOptions};
use std::path::Path;

fn build(dir_path: &Path, n: usize) {
    let dir = Box::new(FsDirectory::new(dir_path).unwrap());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    w.declare_field(
        "pk",
        FieldFeatures {
            freq: true,
            pos: false,
            offsets: false,
            norms: false,
            values: None,
        },
    )
    .unwrap();
    w.declare_field(
        "flag",
        FieldFeatures {
            freq: false,
            pos: false,
            offsets: false,
            norms: false,
            values: Some(scrutari::formats::fastfield::FFType::Bool),
        },
    )
    .unwrap();
    let mut i = 0usize;
    while i < n {
        let end = (i + 1000).min(n);
        let mut b = w.get_batch();
        for j in i..end {
            b.start_doc();
            let tk = scrutari::analysis::Token {
                term: format!("k{j}").into_bytes(),
                position: 0,
                start: 0,
                end: 0,
                inc: 1,
            };
            b.add_tokens("pk", &[tk]).unwrap();
            let fk = scrutari::analysis::Token {
                term: if j % 2 == 0 {
                    b"1".to_vec()
                } else {
                    b"0".to_vec()
                },
                position: 0,
                start: 0,
                end: 0,
                inc: 1,
            };
            b.add_tokens("flag", &[fk]).unwrap();
            b.end_doc();
        }
        w.commit().unwrap();
        drop(b);
        i = end;
    }
}

fn pks(_reader: &scrutari::index::IndexReader, hits: &[scrutari::search::Hit]) -> Vec<String> {
    // 直接打印 (segment, doc) 即可判定一致性（topk vs 全排序的 doc 序列）
    hits.iter()
        .map(|h| format!("s{}d{}", h.segment, h.doc))
        .collect()
}

#[test]
fn probe_flag_topk_equivalence() {
    // PROBE_INDEX=<dir>：直接打开既有索引（远程真实 num 数据集验证）
    let tmp = tempfile::tempdir().unwrap();
    let index_dir = match std::env::var("PROBE_INDEX") {
        Ok(p) => std::path::PathBuf::from(p),
        Err(_) => {
            build(tmp.path(), 4000); // 4 段 × 1000 docs，flag=1 → 2000 docs
            tmp.path().to_path_buf()
        }
    };
    let dir = Box::new(FsDirectory::new(&index_dir).unwrap());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    w.declare_field(
        "pk",
        FieldFeatures {
            freq: true,
            pos: false,
            offsets: false,
            norms: false,
            values: None,
        },
    )
    .unwrap();
    w.declare_field(
        "flag",
        FieldFeatures {
            freq: false,
            pos: false,
            offsets: false,
            norms: false,
            values: Some(scrutari::formats::fastfield::FFType::Bool),
        },
    )
    .unwrap();
    let r = w.open_reader().unwrap();

    // M10 严格阈值正确性探针：body 变 freq + 变 norms + 多块 term 的
    // topk vs 全排序等价（真实索引；freq=ceil(x) 的 doc 若被过剪即暴露）
    {
        let qb = Query::Term {
            field: "body".into(),
            term: b"the".to_vec(),
            boost: 1.0,
        };
        let full_b = search(
            &r.snapshot(),
            &prepare(&qb).unwrap(),
            &SearchOptions {
                top_k: usize::MAX,
                scorer: ScorerKind::Bm25,
                use_wand: false,
            },
        )
        .unwrap();
        println!(
            "body-the full len={} top5={:?}",
            full_b.len(),
            full_b[..5.min(full_b.len())]
                .iter()
                .map(|h| (h.segment, h.doc, h.score))
                .collect::<Vec<_>>()
        );
        for k in [10usize, 50, 200] {
            let got = search(
                &r.snapshot(),
                &prepare(&qb).unwrap(),
                &SearchOptions {
                    top_k: k,
                    scorer: ScorerKind::Bm25,
                    use_wand: false,
                },
            )
            .unwrap();
            let want = &full_b[..k.min(full_b.len())];
            println!("body-the k={k} got_len={}", got.len());
            for (i, (g, w_)) in got.iter().zip(want).enumerate() {
                assert_eq!(
                    (g.segment, g.doc),
                    (w_.segment, w_.doc),
                    "body-the k={k} 第{i}项 doc 不一致: got s{}d{}({}) want s{}d{}({})",
                    g.segment,
                    g.doc,
                    g.score,
                    w_.segment,
                    w_.doc,
                    w_.score
                );
            }
        }
        println!("BODY-THE-PROBE-OK");
    }
    let q = Query::Term {
        field: "flag".into(),
        term: b"1".to_vec(),
        boost: 1.0,
    };

    // 通用全排序参照（MAX）
    let full = search(
        &r.snapshot(),
        &prepare(&q).unwrap(),
        &SearchOptions {
            top_k: usize::MAX,
            scorer: ScorerKind::Bm25,
            use_wand: false,
        },
    )
    .unwrap();
    println!("full len={} first5={:?}", full.len(), &pks(&r, &full)[..5]);
    println!(
        "full scores first5={:?}",
        full.iter().take(5).map(|h| h.score).collect::<Vec<_>>()
    );

    for k in [1usize, 10, 100, 1000] {
        let got = search(
            &r.snapshot(),
            &prepare(&q).unwrap(),
            &SearchOptions {
                top_k: k,
                scorer: ScorerKind::Bm25,
                use_wand: false,
            },
        )
        .unwrap();
        let want = &full[..k.min(full.len())];
        println!("k={k} got_len={}", got.len());
        for (g, w_) in got.iter().zip(want) {
            assert_eq!(
                (g.segment, g.doc),
                (w_.segment, w_.doc),
                "k={k} doc 不一致: got s{}d{} want s{}d{}",
                g.segment,
                g.doc,
                w_.segment,
                w_.doc
            );
            assert!((g.score - w_.score).abs() < 1e-5, "k={k} 分数不一致");
        }
    }
    println!("PROBE-OK");
}
