//! M7 golden 测试：ff-backed range 快路径（M7c）与 term 路径的等价性。
//!
//! 同一语料建两份索引：A = easy Number 字段（有 ff 列 → 快路径），
//! B = raw zv token（无 ff 列 → term 路径）。断言：各 range 的 (pk, score)
//! 完全一致（快路径打分与 term 路径逐 term 精确相同）+ freq>1 时守卫回退。

use scrutari::analysis::raw::RawStream;
use scrutari::analysis::{Token, TokenStream};
use scrutari::common::zv::{encode_zvfloat_be, encode_zvlong_be};
use scrutari::directory::MemoryDirectory;
use scrutari::index::{FieldFeatures, IndexOptions, IndexReader, IndexWriter};
use scrutari::search::scorer::ScorerKind;
use scrutari::search::{prepare, search, Query, SearchOptions};

fn raw(text: &str) -> Vec<Token> {
    let mut s = RawStream::new();
    assert!(s.reset(text.as_bytes()));
    std::iter::from_fn(|| s.next().cloned()).collect()
}

fn opts(top_k: usize) -> SearchOptions {
    SearchOptions {
        top_k,
        scorer: ScorerKind::Bm25,
        use_wand: false,
    }
}

/// 语料（i64 值，含负数/边界）：pk → num。
const VALUES: [(i64, &str); 12] = [
    (-100, "a"),
    (-5, "b"),
    (0, "c"),
    (3, "d"),
    (3, "e"), // 重复值（不同 doc）
    (10, "f"),
    (25, "g"),
    (49, "h"),
    (50, "i"),
    (51, "j"),
    (999, "k"),
    (1_000_000, "l"),
];

/// A：easy Number（zvlong term + I64 ff 列 → ff 快路径）。
fn build_ff() -> IndexReader {
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    w.declare_field("pk", FieldFeatures::text()).unwrap();
    w.declare_field(
        "num",
        FieldFeatures::value(scrutari::formats::fastfield::FFType::I64),
    )
    .unwrap();
    let mut b = w.get_batch();
    for (v, pk) in VALUES {
        b.start_doc();
        b.add_tokens("pk", &raw(pk)).unwrap();
        // 与 easy Number 语义一致：zv term + ff value 双写（字段统计来源相同）
        let tk = Token {
            term: encode_zvlong_be(v).to_vec(),
            position: 0,
            start: 0,
            end: 8,
            inc: 1,
        };
        b.add_tokens("num", &[tk]).unwrap();
        b.add_value("num", scrutari::formats::fastfield::FFValue::I64(v))
            .unwrap();
        b.end_doc();
    }
    w.commit().unwrap();
    drop(b);
    w.open_reader().unwrap()
}

/// B：raw zv token（无 ff 列 → term 路径）。
fn build_term_path() -> IndexReader {
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    w.declare_field("pk", FieldFeatures::text()).unwrap();
    w.declare_field("num", FieldFeatures::text()).unwrap();
    let mut b = w.get_batch();
    for (v, pk) in VALUES {
        b.start_doc();
        b.add_tokens("pk", &raw(pk)).unwrap();
        let tk = Token {
            term: encode_zvlong_be(v).to_vec(),
            position: 0,
            start: 0,
            end: 8,
            inc: 1,
        };
        b.add_tokens("num", &[tk]).unwrap();
        b.end_doc();
    }
    w.commit().unwrap();
    drop(b);
    w.open_reader().unwrap()
}

/// hits → (pk, score)（分数按 pk 排序后对齐比较）。
fn hits_of(reader: &IndexReader, q: &Query) -> Vec<(String, f32)> {
    let p = prepare(q).unwrap();
    let hits = search(&reader.snapshot(), &p, &opts(100)).unwrap();
    let snap = reader.snapshot();
    let fid = snap.field_id("pk").unwrap();
    let mut out = Vec::new();
    for h in hits {
        let seg = &snap.segments()[h.segment];
        let mut it = seg.terms_iter(fid).unwrap();
        let mut pk = String::new();
        while let Some(e) = it.next_entry().unwrap() {
            let mut pit = seg.postings(fid, &e.meta).unwrap();
            while let Some((doc, _)) = pit.advance() {
                if doc == h.doc {
                    pk = String::from_utf8_lossy(&e.term).into_owned();
                    break;
                }
            }
            if !pk.is_empty() {
                break;
            }
        }
        out.push((pk, h.score));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn range_i64(lo: Option<i64>, hi: Option<i64>, il: bool, ih: bool) -> Query {
    Query::Range {
        field: "num".into(),
        low: lo.map(|v| encode_zvlong_be(v).to_vec()),
        high: hi.map(|v| encode_zvlong_be(v).to_vec()),
        include_low: il,
        include_high: ih,
    }
}

#[test]
fn test_ff_range_equivalence_with_term_path() {
    let ff_reader = build_ff();
    let term_reader = build_term_path();
    let cases = [
        range_i64(Some(-10), Some(60), true, true), // 常规闭区间
        range_i64(Some(3), Some(50), false, false), // 开区间（3/50 排除）
        range_i64(Some(49), None, true, true),      // 仅下界
        range_i64(None, Some(0), true, true),       // 仅上界（含负数）
        range_i64(Some(1000000), Some(2000000), true, true), // 单点命中
        range_i64(Some(-1_000_000), Some(1_000_000), true, true), // 全域
    ];
    for (i, q) in cases.iter().enumerate() {
        let a = hits_of(&ff_reader, q);
        let b = hits_of(&term_reader, q);
        assert!(!a.is_empty() || i == 5, "case {i} 应有命中（除全域外必有）");
        assert_eq!(a.len(), b.len(), "case {i} 数量一致");
        for ((pa, sa), (pb, sb)) in a.iter().zip(&b) {
            assert_eq!(pa, pb, "case {i} pk 一致");
            assert!(
                (sa - sb).abs() < 1e-5,
                "case {i} {pa} 分数一致 {sa} vs {sb}"
            );
        }
    }
}

#[test]
fn test_ff_range_freq_guard_fallback() {
    // 同一 doc 写同一 zv 值两次（freq=2）→ freq 守卫 → 回退 term 路径
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    w.declare_field("pk", FieldFeatures::text()).unwrap();
    w.declare_field(
        "num",
        FieldFeatures::value(scrutari::formats::fastfield::FFType::I64),
    )
    .unwrap();
    let mut b = w.get_batch();
    b.start_doc();
    b.add_tokens("pk", &raw("dup")).unwrap();
    b.add_value("num", scrutari::formats::fastfield::FFValue::I64(42))
        .unwrap();
    b.end_doc();
    // freq=2 doc：ff=42 但同一 term 写两次 token
    b.start_doc();
    b.add_tokens("pk", &raw("twice")).unwrap();
    b.add_value("num", scrutari::formats::fastfield::FFValue::I64(7))
        .unwrap();
    let tk = Token {
        term: encode_zvlong_be(7).to_vec(),
        position: 0,
        start: 0,
        end: 8,
        inc: 1,
    };
    b.add_tokens("num", &[tk.clone(), tk]).unwrap();
    b.end_doc();
    w.commit().unwrap();
    drop(b);

    let r = w.open_reader().unwrap();
    // range [0, 100)：twice 命中（freq 守卫回退 term 路径仍正确）；dup 命中
    let hits = hits_of(&r, &range_i64(Some(0), Some(100), true, true));
    let pks: Vec<&str> = hits.iter().map(|(p, _)| p.as_str()).collect();
    // freq>1 → 守卫回退 term 路径：结果与纯 term 语义精确一致
    //（"dup" 只写了 ff 值无 zv token → term 语义下不可见）
    assert_eq!(pks, vec!["twice"], "freq>1 守卫回退 = term 路径精确语义");
}

#[test]
fn test_ff_range_f64_and_delete() {
    // F64 ff（easy Double 语义）+ 删除后过滤
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    w.declare_field("pk", FieldFeatures::text()).unwrap();
    w.declare_field(
        "price",
        FieldFeatures::value(scrutari::formats::fastfield::FFType::F64),
    )
    .unwrap();
    let mut b = w.get_batch();
    for (v, pk) in [(1.5f64, "a"), (3.0, "b"), (-2.0, "c"), (10.0, "d")] {
        b.start_doc();
        b.add_tokens("pk", &raw(pk)).unwrap();
        let tk = Token {
            term: encode_zvfloat_be(v).to_vec(),
            position: 0,
            start: 0,
            end: 8,
            inc: 1,
        };
        b.add_tokens("price", &[tk]).unwrap();
        b.add_value("price", scrutari::formats::fastfield::FFValue::F64(v))
            .unwrap();
        b.end_doc();
    }
    b.remove("pk", b"c");
    w.commit().unwrap();
    drop(b);
    let r = w.open_reader().unwrap();
    let q = Query::GranularRange {
        field: "price".into(),
        low: Some(-3.0),
        high: Some(5.0),
        include_low: true,
        include_high: true,
    };
    let hits = hits_of(&r, &q);
    let pks: Vec<&str> = hits.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(pks, vec!["a", "b"], "F64 fastpath + 删除过滤（c 已删）");
    // 与 term 路径（zvfloat token）等价：B 含全部 4 docs（未删除），
    // 字段统计与 A 一致（docs_with_field=4 计入被删 c）；按共同 pk 比分数
    let dir2 = Box::new(MemoryDirectory::new());
    let w2 = IndexWriter::open(dir2, IndexOptions::default()).unwrap();
    w2.declare_field("pk", FieldFeatures::text()).unwrap();
    w2.declare_field("price", FieldFeatures::text()).unwrap();
    let mut b2 = w2.get_batch();
    for (v, pk) in [(1.5f64, "a"), (3.0, "b"), (-2.0, "c"), (10.0, "d")] {
        b2.start_doc();
        b2.add_tokens("pk", &raw(pk)).unwrap();
        let tk = Token {
            term: encode_zvfloat_be(v).to_vec(),
            position: 0,
            start: 0,
            end: 8,
            inc: 1,
        };
        b2.add_tokens("price", &[tk]).unwrap();
        b2.end_doc();
    }
    w2.commit().unwrap();
    drop(b2);
    let r2 = w2.open_reader().unwrap();
    let a = hits_of(&r, &q);
    let b = hits_of(&r2, &q);
    // B（无删除）= [a,b,c]；A（c 被删）= [a,b]
    let b_pks: Vec<&String> = b.iter().map(|(p, _)| p).collect();
    assert_eq!(
        a.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    assert!(b_pks.contains(&&"a".to_string()) && b_pks.contains(&&"c".to_string()));
    // 共同 pk 的分数必须一致（stats 同源）
    for (pa, sa) in &a {
        let (_, sb) = b.iter().find(|(p, _)| p == pa).expect("pk in both");
        assert!((sa - sb).abs() < 1e-5, "{pa} 分数一致 {sa} vs {sb}");
    }
}

// ---- M7c：单 term top-k θ 剪枝（skip 块 max_freq）与通用路径等价性 ----

use scrutari::index::FieldFeatures as FF;

/// 两段语料：term "x" 的 freq 变化（1..=6 循环）+ 平局 doc（freq 恒 1）。
fn build_two_seg(top_k_test: bool) -> IndexReader {
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(
        dir,
        IndexOptions {
            segment_docs_max: 20,
            verify_checksums: false,
            auto_merge: None,
        },
    )
    .unwrap();
    w.declare_field("pk", FF::text()).unwrap();
    w.declare_field("body", FF::text()).unwrap();
    let mut b = w.get_batch();
    // 段 1：40 docs，freq = (i % 6) + 1（变化）；norm 恒 100（平局组同分）
    for i in 0..40u32 {
        b.start_doc();
        b.add_tokens("pk", &raw(&format!("p{i}"))).unwrap();
        let freq = (i % 6) as usize + 1;
        let toks: Vec<Token> = (0..freq)
            .map(|_| Token {
                term: b"x".to_vec(),
                position: 0,
                start: 0,
                end: 1,
                inc: 1,
            })
            .collect();
        b.add_tokens("body", &toks).unwrap();
        b.set_norm("body", 100).unwrap();
        b.end_doc();
    }
    if top_k_test {
        w.commit().unwrap();
        drop(b);
    }
    // 段 2：40 docs 同构（跨段统计与 tie 场景）
    if top_k_test {
        let mut b2 = w.get_batch();
        for i in 0..40u32 {
            b2.start_doc();
            b2.add_tokens("pk", &raw(&format!("q{i}"))).unwrap();
            let freq = ((i + 3) % 6) as usize + 1;
            let toks: Vec<Token> = (0..freq)
                .map(|_| Token {
                    term: b"x".to_vec(),
                    position: 0,
                    start: 0,
                    end: 1,
                    inc: 1,
                })
                .collect();
            b2.add_tokens("body", &toks).unwrap();
            b2.set_norm("body", 100).unwrap();
            b2.end_doc();
        }
        w.commit().unwrap();
        drop(b2);
    }
    w.open_reader().unwrap()
}

/// hits → [(pk, score)]（全局序：score desc, (seg,doc) asc）。
fn ranked(reader: &IndexReader, q: &Query, k: usize) -> Vec<(String, u32, f32)> {
    let p = prepare(q).unwrap();
    let hits = search(
        &reader.snapshot(),
        &p,
        &SearchOptions {
            top_k: k,
            scorer: ScorerKind::Bm25,
            use_wand: false,
        },
    )
    .unwrap();
    let snap = reader.snapshot();
    let fid = snap.field_id("pk").unwrap();
    let mut out = Vec::new();
    for h in &hits {
        let seg = &snap.segments()[h.segment];
        let mut it = seg.terms_iter(fid).unwrap();
        let mut pk = String::new();
        while let Some(e) = it.next_entry().unwrap() {
            let mut pit = seg.postings(fid, &e.meta).unwrap();
            while let Some((doc, _)) = pit.advance() {
                if doc == h.doc {
                    pk = String::from_utf8_lossy(&e.term).into_owned();
                    break;
                }
            }
            if !pk.is_empty() {
                break;
            }
        }
        out.push((pk, h.doc, h.score));
    }
    out
}

#[test]
fn test_blockmax_topk_prefix_equivalence() {
    let r = build_two_seg(true);
    let q = Query::Term {
        field: "body".into(),
        term: b"x".to_vec(),
        boost: 1.0,
    };
    // 通用参照（top_k=MAX → 通用路径）
    let full = ranked(&r, &q, usize::MAX);
    assert_eq!(full.len(), 80, "全部 80 docs 命中");
    for k in [1usize, 2, 3, 7, 16, 50, 80] {
        let got = ranked(&r, &q, k);
        let want = &full[..k.min(full.len())];
        assert_eq!(got.len(), want.len(), "k={k} 数量");
        for (g, w) in got.iter().zip(want) {
            assert_eq!(g.0, w.0, "k={k} doc 序列一致（{} vs {}）", g.0, w.0);
            assert!((g.2 - w.2).abs() < 1e-5, "k={k} {} 分数一致", g.0);
        }
    }
}

#[test]
fn test_blockmax_topk_all_ties() {
    // 全平局：单段 60 docs，freq 恒 1 + norm 恒 80 → 分数全等 →
    // top-k 边界的 tie-break（doc 升序）必须与通用路径一致
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    w.declare_field("pk", FF::text()).unwrap();
    w.declare_field("body", FF::text()).unwrap();
    let mut b = w.get_batch();
    for i in 0..60u32 {
        b.start_doc();
        b.add_tokens("pk", &raw(&format!("t{i}"))).unwrap();
        let tk = Token {
            term: b"x".to_vec(),
            position: 0,
            start: 0,
            end: 1,
            inc: 1,
        };
        b.add_tokens("body", &[tk.clone(), tk]).unwrap(); // freq=2
        b.set_norm("body", 80).unwrap();
        b.end_doc();
    }
    w.commit().unwrap();
    drop(b);
    let r = w.open_reader().unwrap();
    let q = Query::Term {
        field: "body".into(),
        term: b"x".to_vec(),
        boost: 1.0,
    };
    let full = ranked(&r, &q, usize::MAX);
    for k in [1usize, 5, 30, 60] {
        let got = ranked(&r, &q, k);
        let want = &full[..k];
        for (g, w2) in got.iter().zip(want) {
            assert_eq!(g.0, w2.0, "k={k} 平局 tie-break 一致");
        }
    }
}
