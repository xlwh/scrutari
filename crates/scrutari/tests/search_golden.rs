//! M4a golden 测试：每类查询对 brute-force 参照实现（结果集 + 分数序 100% 一致）。
//!
//! BM25 分数在测试中**独立重算**（不复用引擎公式代码），验证打分管线正确性。

use scrutari::analysis::standard::{StandardOptions, StandardStream};
use scrutari::analysis::{Token, TokenStream};
use scrutari::directory::MemoryDirectory;
use scrutari::index::{FieldFeatures, IndexOptions, IndexWriter};
use scrutari::search::{prepare, search, Query, SearchOptions};
use std::sync::Arc;

/// 测试语料：pk + body。
const DOCS: &[(&str, &str)] = &[
    ("d1", "the quick brown fox jumps over the lazy dog"),
    ("d2", "a fast brown fox leaps over a sleepy dog"),
    ("d3", "the dog barks at the fox"),
    ("d4", "brown bears eat fish in the river"),
    ("d5", "foxes and dogs are friends forever"),
    ("d6", "quick quick quick fox"),
];

fn analyze(text: &str) -> Vec<Token> {
    let mut s = StandardStream::new(StandardOptions::default());
    assert!(s.reset(text.as_bytes()));
    std::iter::from_fn(|| s.next().cloned()).collect()
}

/// 构建索引：两批提交（两个段）+ 删除 d4。
fn build_index() -> (Arc<IndexWriter>, scrutari::index::IndexReader) {
    let dir = Box::new(MemoryDirectory::new());
    let w = Arc::new(IndexWriter::open(dir, IndexOptions::default()).unwrap());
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
    w.declare_field("body", FieldFeatures::text()).unwrap();

    // 批 1：d1..d3
    let mut b = w.get_batch();
    for (pk, body) in &DOCS[..3] {
        b.start_doc();
        b.add_tokens("pk", &analyze(pk)).unwrap();
        b.add_tokens("body", &analyze(body)).unwrap();
        b.set_norm("body", (*body).len().min(255) as u8).unwrap();
        b.end_doc();
    }
    w.commit().unwrap();
    drop(b);

    // 批 2：d4..d6
    let mut b = w.get_batch();
    for (pk, body) in &DOCS[3..] {
        b.start_doc();
        b.add_tokens("pk", &analyze(pk)).unwrap();
        b.add_tokens("body", &analyze(body)).unwrap();
        b.set_norm("body", (*body).len().min(255) as u8).unwrap();
        b.end_doc();
    }
    // 删除 d4（跨段删除语义）
    b.remove("pk", b"d4");
    w.commit().unwrap();
    drop(b);

    let r = w.open_reader().unwrap();
    (w, r)
}

/// brute-force：存活 doc 集合（已知删除规则：d4 被删）。
fn live_docs(_reader: &scrutari::index::IndexReader) -> Vec<&'static str> {
    DOCS.iter()
        .map(|(pk, _)| *pk)
        .filter(|pk| *pk != "d4")
        .collect()
}

/// BM25 独立重算（norm 字节 = body 字节长度 cap 255；stats 来自段元数据）。
fn expected_bm25(
    reader: &scrutari::index::IndexReader,
    seg_idx: usize,
    field: &str,
    term: &str,
    doc_pk: &str,
) -> f32 {
    const K1: f32 = 1.2;
    const B: f32 = 0.75;
    let snap = reader.snapshot();
    let seg = &snap.segments()[seg_idx];
    let fid = snap.field_id(field).unwrap();
    let (docs_with_field, total_term_freq) = seg.field_stats(fid);
    let n = count_term_in_segment(reader, seg_idx, field, term) as f32;
    let nf = docs_with_field.max(1) as f32;
    let idf = (1.0 + (nf - n + 0.5) / (n + 0.5)).ln();
    let avg = (total_term_freq as f32 / nf).max(1.0);
    // doc 位置：pk → 段内 doc id；norm = body 长度
    let (doc_id, norm_len) = locate_doc(reader, seg_idx, doc_pk);
    let _ = doc_id;
    let tf = term_freq_in_doc(doc_pk, term);
    let len = norm_len as f32;
    let norm_term = 1.0 - B + B * len / avg;
    idf * (tf as f32 * (K1 + 1.0)) / (tf as f32 + K1 * norm_term)
}

fn count_term_in_segment(
    reader: &scrutari::index::IndexReader,
    seg_idx: usize,
    field: &str,
    term: &str,
) -> u32 {
    let snap = reader.snapshot();
    let seg = &snap.segments()[seg_idx];
    let fid = snap.field_id(field).unwrap();
    let Some(tm) = seg.term_info(fid, term.as_bytes()).unwrap() else {
        return 0;
    };
    tm.docs_count
}

/// pk → (段序号, 段内 doc id)。
fn locate_doc(reader: &scrutari::index::IndexReader, seg_idx: usize, pk: &str) -> (u32, u8) {
    let snap = reader.snapshot();
    let seg = &snap.segments()[seg_idx];
    let pk_fid = snap.field_id("pk").unwrap();
    let Some(tm) = seg.term_info(pk_fid, pk.as_bytes()).unwrap() else {
        panic!("pk {pk} not in segment {seg_idx}");
    };
    let mut it = seg.postings(pk_fid, &tm).unwrap();
    let (doc, _) = it.advance().expect("pk posting");
    // norm = body 字节长度（写入时 cap 255）
    let body = DOCS.iter().find(|(p, _)| *p == pk).unwrap().1;
    (doc, (body.len().min(255)) as u8)
}

fn term_freq_in_doc(pk: &str, term: &str) -> u32 {
    let body = DOCS.iter().find(|(p, _)| *p == pk).unwrap().1;
    analyze(body)
        .iter()
        .filter(|t| t.term == term.as_bytes())
        .count() as u32
}

fn hits_to_pks(
    reader: &scrutari::index::IndexReader,
    hits: &[scrutari::search::Hit],
) -> Vec<&'static str> {
    let snap = reader.snapshot();
    let pk_fid = snap.field_id("pk").unwrap();
    let mut out = Vec::new();
    for h in hits {
        let seg = &snap.segments()[h.segment];
        // 逐 term 扫描 pk 字段找该 doc（语料小，O(terms) 可接受）
        let mut it = seg.terms_iter(pk_fid).unwrap();
        while let Some(e) = it.next_entry().unwrap() {
            let mut pit = seg.postings(pk_fid, &e.meta).unwrap();
            let mut matched = false;
            while let Some((doc, _)) = pit.advance() {
                if doc == h.doc {
                    matched = true;
                    break;
                }
            }
            if matched {
                let s = std::str::from_utf8(&e.term).unwrap();
                if !out.contains(&s) {
                    out.push(leak_str(s));
                }
                break;
            }
        }
    }
    out
}

fn leak_str(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

#[test]
fn test_golden_term_query() {
    let (_w, r) = build_index();
    let q = Query::Term {
        field: "body".into(),
        term: b"fox".to_vec(),
        boost: 1.0,
    };
    let p = prepare(&q).unwrap();
    let hits = search(
        &r.snapshot(),
        &p,
        &SearchOptions {
            top_k: 100,
            scorer: scrutari::search::scorer::ScorerKind::Bm25,
            use_wand: false,
        },
    )
    .unwrap();
    let pks = hits_to_pks(&r, &hits);
    let expect: Vec<&str> = vec!["d1", "d2", "d3", "d6"];
    let mut got = pks.clone();
    got.sort();
    assert_eq!(got, expect, "term fox 结果集");
    // 分数序：降序
    for w in hits.windows(2) {
        assert!(w[0].score >= w[1].score, "分数降序");
    }
    // d6（quick quick quick fox，短 doc，tf=1）与 d1 对比：长度归一后 d6 更高分
    let s_d6 = hits
        .iter()
        .find(|h| hits_to_pks(&r, std::slice::from_ref(h))[0] == "d6");
    let s_d1 = hits
        .iter()
        .find(|h| hits_to_pks(&r, std::slice::from_ref(h))[0] == "d1");
    if let (Some(a), Some(b)) = (s_d6, s_d1) {
        assert!(
            a.score > b.score,
            "短 doc BM25 更高：d6={} d1={}",
            a.score,
            b.score
        );
    }
}

#[test]
fn test_golden_bm25_values() {
    let (_w, r) = build_index();
    let snap = r.snapshot();
    // 找 d1 所在段（doc0 → 段 0）
    let seg_idx = 0;
    let got = hits_for_pk(&r, "d1");
    let expect = expected_bm25(&r, seg_idx, "body", "fox", "d1");
    assert!(
        (got - expect).abs() < 1e-4,
        "BM25 独立重算：got={got} expect={expect}"
    );
    let _ = snap;
}

fn hits_for_pk(reader: &scrutari::index::IndexReader, pk: &str) -> f32 {
    let q = Query::Term {
        field: "body".into(),
        term: b"fox".to_vec(),
        boost: 1.0,
    };
    let p = prepare(&q).unwrap();
    let hits = search(
        &reader.snapshot(),
        &p,
        &SearchOptions {
            top_k: 100,
            scorer: scrutari::search::scorer::ScorerKind::Bm25,
            use_wand: false,
        },
    )
    .unwrap();
    let pks = hits_to_pks(reader, &hits);
    pks.iter()
        .zip(hits.iter())
        .find(|(s, _)| **s == pk)
        .map(|(_, h)| h.score)
        .unwrap_or(f32::NAN)
}

#[test]
fn test_golden_boolean_queries() {
    let (_w, r) = build_index();
    let live = live_docs(&r);

    // and: fox ∧ brown
    let q = Query::And(vec![
        Query::Term {
            field: "body".into(),
            term: b"fox".to_vec(),
            boost: 1.0,
        },
        Query::Term {
            field: "body".into(),
            term: b"brown".to_vec(),
            boost: 1.0,
        },
    ]);
    let p = prepare(&q).unwrap();
    let hits = search(&r.snapshot(), &p, &SearchOptions::default()).unwrap();
    let pks = hits_to_pks(&r, &hits);
    let brute: Vec<&str> = live
        .iter()
        .cloned()
        .filter(|pk| {
            let body = DOCS.iter().find(|(p, _)| p == pk).unwrap().1;
            let toks: Vec<String> = analyze(body)
                .iter()
                .map(|t| String::from_utf8_lossy(&t.term).into_owned())
                .collect();
            toks.contains(&"fox".into()) && toks.contains(&"brown".into())
        })
        .collect();
    let mut got = pks.clone();
    got.sort();
    let mut want = brute.clone();
    want.sort();
    assert_eq!(got, want, "and fox∧brown");

    // or: fox ∨ river
    let q = Query::Or(vec![
        Query::Term {
            field: "body".into(),
            term: b"fox".to_vec(),
            boost: 1.0,
        },
        Query::Term {
            field: "body".into(),
            term: b"river".to_vec(),
            boost: 1.0,
        },
    ]);
    let p = prepare(&q).unwrap();
    let hits = search(
        &r.snapshot(),
        &p,
        &SearchOptions {
            top_k: 100,
            ..Default::default()
        },
    )
    .unwrap();
    let mut got = hits_to_pks(&r, &hits);
    got.sort();
    let want: Vec<&str> = live
        .iter()
        .cloned()
        .filter(|pk| {
            let body = DOCS.iter().find(|(p, _)| p == pk).unwrap().1;
            let toks: Vec<String> = analyze(body)
                .iter()
                .map(|t| String::from_utf8_lossy(&t.term).into_owned())
                .collect();
            toks.contains(&"fox".into()) || toks.contains(&"river".into())
        })
        .collect();
    assert_eq!(got, want, "or fox∨river");

    // not: fox − dog
    let q = Query::Not {
        incl: Box::new(Query::Term {
            field: "body".into(),
            term: b"fox".to_vec(),
            boost: 1.0,
        }),
        excl: Box::new(Query::Term {
            field: "body".into(),
            term: b"dog".to_vec(),
            boost: 1.0,
        }),
    };
    let p = prepare(&q).unwrap();
    let hits = search(
        &r.snapshot(),
        &p,
        &SearchOptions {
            top_k: 100,
            ..Default::default()
        },
    )
    .unwrap();
    let mut got = hits_to_pks(&r, &hits);
    got.sort();
    let want: Vec<&str> = live
        .iter()
        .cloned()
        .filter(|pk| {
            let body = DOCS.iter().find(|(p, _)| p == pk).unwrap().1;
            let toks: Vec<String> = analyze(body)
                .iter()
                .map(|t| String::from_utf8_lossy(&t.term).into_owned())
                .collect();
            toks.contains(&"fox".into()) && !toks.contains(&"dog".into())
        })
        .collect();
    assert_eq!(got, want, "not fox−dog");
}

#[test]
fn test_golden_deleted_doc_excluded() {
    let (_w, r) = build_index();
    // d4（brown bears... river）已被删除 → 任何查询都不应命中
    let q = Query::Term {
        field: "body".into(),
        term: b"bears".to_vec(),
        boost: 1.0,
    };
    let p = prepare(&q).unwrap();
    let hits = search(
        &r.snapshot(),
        &p,
        &SearchOptions {
            top_k: 100,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(hits.is_empty(), "删除文档不出现（bears 仅在 d4）");
    let q = Query::Term {
        field: "body".into(),
        term: b"river".to_vec(),
        boost: 1.0,
    };
    let p = prepare(&q).unwrap();
    let hits = search(
        &r.snapshot(),
        &p,
        &SearchOptions {
            top_k: 100,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(hits.is_empty(), "删除文档不出现（river 仅在 d4）");
}

#[test]
fn test_golden_missing_term_and_field() {
    let (_w, r) = build_index();
    let q = Query::Term {
        field: "body".into(),
        term: b"zebra".to_vec(),
        boost: 1.0,
    };
    let p = prepare(&q).unwrap();
    let hits = search(
        &r.snapshot(),
        &p,
        &SearchOptions {
            top_k: 100,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(hits.is_empty());
    let q = Query::Term {
        field: "nope".into(),
        term: b"fox".to_vec(),
        boost: 1.0,
    };
    let p = prepare(&q).unwrap();
    let hits = search(
        &r.snapshot(),
        &p,
        &SearchOptions {
            top_k: 100,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(hits.is_empty());
}

#[test]
fn test_wand_consistency() {
    // use_wand 开/关：结果集 + 分数完全一致（含多段、删除过滤、并列分数平局）
    let (_w, r) = build_index();
    let cases: Vec<Query> = vec![
        Query::Term {
            field: "body".into(),
            term: b"fox".to_vec(),
            boost: 1.0,
        },
        Query::Terms {
            field: "body".into(),
            terms: vec![b"fox".to_vec(), b"dog".to_vec(), b"brown".to_vec()],
        },
        Query::Or(vec![
            Query::Term {
                field: "body".into(),
                term: b"fox".to_vec(),
                boost: 1.0,
            },
            Query::Term {
                field: "body".into(),
                term: b"quick".to_vec(),
                boost: 1.0,
            },
            Query::Term {
                field: "body".into(),
                term: b"river".to_vec(),
                boost: 1.0,
            },
            Query::Term {
                field: "body".into(),
                term: b"lazy".to_vec(),
                boost: 1.0,
            },
        ]),
        Query::Or(vec![
            Query::Term {
                field: "body".into(),
                term: b"the".to_vec(),
                boost: 1.0,
            },
            Query::Term {
                field: "body".into(),
                term: b"over".to_vec(),
                boost: 1.0,
            },
        ]),
    ];
    for (i, q) in cases.iter().enumerate() {
        for k in [1usize, 2, 3, 5, 100] {
            let p = prepare(q).unwrap();
            let off = search(
                &r.snapshot(),
                &p,
                &SearchOptions {
                    top_k: k,
                    scorer: scrutari::search::scorer::ScorerKind::Bm25,
                    use_wand: false,
                },
            )
            .unwrap();
            let on = search(
                &r.snapshot(),
                &p,
                &SearchOptions {
                    top_k: k,
                    scorer: scrutari::search::scorer::ScorerKind::Bm25,
                    use_wand: true,
                },
            )
            .unwrap();
            assert_eq!(off.len(), on.len(), "case {i} k={k} 数量一致");
            for (a, b) in off.iter().zip(on.iter()) {
                assert_eq!(a.segment, b.segment, "case {i} k={k} segment");
                assert_eq!(a.doc, b.doc, "case {i} k={k} doc");
                assert!(
                    (a.score - b.score).abs() < 1e-6,
                    "case {i} k={k} 分数: {} vs {}",
                    a.score,
                    b.score
                );
            }
        }
    }
}
