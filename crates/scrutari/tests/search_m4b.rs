//! M4b golden 测试：prefix/wildcard/fuzzy/range/granular_range/phrase/terms/min_match
//! 对 brute-force 参照实现（结果集 100% 一致）。

use scrutari::analysis::standard::{StandardOptions, StandardStream};
use scrutari::analysis::{Token, TokenStream};
use scrutari::directory::MemoryDirectory;
use scrutari::index::{FieldFeatures, IndexOptions, IndexWriter};
use scrutari::search::scorer::ScorerKind;
use scrutari::search::{prepare, search, Query, SearchOptions};

fn analyze(text: &str) -> Vec<Token> {
    let mut s = StandardStream::new(StandardOptions::default());
    assert!(s.reset(text.as_bytes()));
    std::iter::from_fn(|| s.next().cloned()).collect()
}

/// 语料：pk + body + num（数值字段走 raw term，zvfloat 字节）。
const DOCS: &[(&str, &str, f64)] = &[
    ("d1", "brown fox runs fast", 1.5),
    ("d2", "quick brown dog", 3.0),
    ("d3", "fox jumps high", 7.25),
    ("d4", "the brown bear sleeps", 2.0),
    ("d5", "foxy lady dances", -0.5),
    ("d6", "a red fox in the box", 10.0),
];

fn build() -> (
    scrutari::index::IndexReader,
    Vec<(&'static str, &'static str, f64)>,
) {
    let dir = Box::new(MemoryDirectory::new());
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
    w.declare_field("body", FieldFeatures::text()).unwrap();
    w.declare_field(
        "num",
        FieldFeatures {
            freq: true,
            pos: false,
            offsets: false,
            norms: false,

            values: None,
        },
    )
    .unwrap();
    let mut b = w.get_batch();
    for (pk, body, num) in DOCS {
        b.start_doc();
        b.add_tokens("pk", &analyze(pk)).unwrap();
        b.add_tokens("body", &analyze(body)).unwrap();
        let zv = scrutari::common::zv::encode_zvfloat_be(*num);
        let tk = Token {
            term: zv.to_vec(),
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
    (w.open_reader().unwrap(), DOCS.to_vec())
}

fn pks_of(
    reader: &scrutari::index::IndexReader,
    hits: &[scrutari::search::Hit],
) -> Vec<&'static str> {
    let snap = reader.snapshot();
    let pk_fid = snap.field_id("pk").unwrap();
    let mut out = Vec::new();
    for h in hits {
        let seg = &snap.segments()[h.segment];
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
                    out.push(Box::leak(s.to_string().into_boxed_str()));
                }
                break;
            }
        }
    }
    out
}

fn run(reader: &scrutari::index::IndexReader, q: &Query) -> Vec<&'static str> {
    let p = prepare(q).unwrap();
    let hits = search(
        &reader.snapshot(),
        &p,
        &SearchOptions {
            top_k: 100,
            scorer: ScorerKind::Bm25,
            use_wand: false,
        },
    )
    .unwrap();
    pks_of(reader, &hits)
}

fn toks(body: &str) -> Vec<String> {
    analyze(body)
        .iter()
        .map(|t| String::from_utf8_lossy(&t.term).into_owned())
        .collect()
}

fn sorted(mut v: Vec<&'static str>) -> Vec<&'static str> {
    v.sort();
    v
}

#[test]
fn test_prefix_wildcard_fuzzy() {
    let (r, _) = build();
    // prefix "fox" → fox, foxy（brown 无）
    let got = run(
        &r,
        &Query::Prefix {
            field: "body".into(),
            prefix: b"fox".to_vec(),
        },
    );
    assert_eq!(
        sorted(got),
        sorted(vec!["d1", "d3", "d5", "d6"]),
        "prefix fox"
    );

    // 无匹配前缀/通配符必须为空（回归：FieldPrefixedAutomaton 经 fst::search
    // 时依赖 is_match，PrefixAutomaton 死态 u16::MAX 曾被误判为匹配 → 返回全量）
    let got = run(
        &r,
        &Query::Prefix {
            field: "body".into(),
            prefix: b"zzzz".to_vec(),
        },
    );
    assert!(got.is_empty(), "prefix zzzz");
    let got = run(
        &r,
        &Query::Wildcard {
            field: "body".into(),
            pattern: b"zzzz*".to_vec(),
        },
    );
    assert!(got.is_empty(), "wildcard zzzz*");

    // wildcard "f*x"：模式须匹配整个 term → 以 x 结尾的 fox（d1/d3/d6）；foxy 不匹配
    let got = run(
        &r,
        &Query::Wildcard {
            field: "body".into(),
            pattern: b"f*x".to_vec(),
        },
    );
    assert_eq!(sorted(got), sorted(vec!["d1", "d3", "d6"]), "wildcard f*x");

    // wildcard "qu?ck" → quick
    let got = run(
        &r,
        &Query::Wildcard {
            field: "body".into(),
            pattern: b"qu?ck".to_vec(),
        },
    );
    assert_eq!(sorted(got), sorted(vec!["d2"]), "wildcard qu?ck");

    // fuzzy fox (ed≤1) → fox, foxy（box? ed(fox,box)=2 → 否）
    let got = run(
        &r,
        &Query::Fuzzy {
            field: "body".into(),
            term: b"fox".to_vec(),
            max_edits: 1,
        },
    );
    assert_eq!(
        sorted(got),
        sorted(vec!["d1", "d3", "d5", "d6"]),
        "fuzzy fox ed1"
    );

    // fuzzy fox (ed≤2) → + box(ed1: f→b) + dog(ed2: f→d,x→g)
    let got = run(
        &r,
        &Query::Fuzzy {
            field: "body".into(),
            term: b"fox".to_vec(),
            max_edits: 2,
        },
    );
    assert_eq!(
        sorted(got),
        sorted(vec!["d1", "d2", "d3", "d5", "d6"]),
        "fuzzy fox ed2"
    );
}

#[test]
fn test_range_and_granular() {
    let (r, _) = build();
    // term range: body ∈ [fox, foxzzz]（字节序）
    let got = run(
        &r,
        &Query::Range {
            field: "body".into(),
            low: Some(b"fox".to_vec()),
            high: Some(b"foxzzz".to_vec()),
            include_low: true,
            include_high: true,
        },
    );
    assert_eq!(
        sorted(got),
        sorted(vec!["d1", "d3", "d5", "d6"]),
        "term range fox..foxzzz"
    );

    // granular numeric: num ∈ [2.0, 7.5]
    let got = run(
        &r,
        &Query::GranularRange {
            field: "num".into(),
            low: Some(2.0),
            high: Some(7.5),
            include_low: true,
            include_high: true,
        },
    );
    let want: Vec<&str> = DOCS
        .iter()
        .filter(|(_, _, n)| (2.0..=7.5).contains(n))
        .map(|(pk, ..)| *pk)
        .collect();
    assert_eq!(sorted(got), sorted(want), "granular 2.0..7.5");

    // granular numeric: num > 5
    let got = run(
        &r,
        &Query::GranularRange {
            field: "num".into(),
            low: Some(5.0),
            high: None,
            include_low: false,
            include_high: true,
        },
    );
    let want: Vec<&str> = DOCS
        .iter()
        .filter(|(.., n)| *n > 5.0)
        .map(|(pk, ..)| *pk)
        .collect();
    assert_eq!(sorted(got), sorted(want), "granular >5");
}

#[test]
fn test_phrase() {
    let (r, _) = build();
    // "brown fox"：d1（brown fox 相邻）
    let got = run(
        &r,
        &Query::Phrase {
            field: "body".into(),
            terms: vec![b"brown".to_vec(), b"fox".to_vec()],
        },
    );
    assert_eq!(sorted(got), sorted(vec!["d1"]), "phrase brown fox");
    // "fox jumps"：d3
    let got = run(
        &r,
        &Query::Phrase {
            field: "body".into(),
            terms: vec![b"fox".to_vec(), b"jumps".to_vec()],
        },
    );
    assert_eq!(sorted(got), sorted(vec!["d3"]), "phrase fox jumps");
    // "fox dog"：无相邻 → 空
    let got = run(
        &r,
        &Query::Phrase {
            field: "body".into(),
            terms: vec![b"fox".to_vec(), b"dog".to_vec()],
        },
    );
    assert!(got.is_empty(), "phrase fox dog");
}

#[test]
fn test_terms_and_min_match() {
    let (r, _) = build();
    // terms [fox, dog]
    let got = run(
        &r,
        &Query::Terms {
            field: "body".into(),
            terms: vec![b"fox".to_vec(), b"dog".to_vec()],
        },
    );
    let want: Vec<&str> = DOCS
        .iter()
        .filter(|(_, body, _)| {
            let t = toks(body);
            t.contains(&"fox".into()) || t.contains(&"dog".into())
        })
        .map(|(pk, ..)| *pk)
        .collect();
    assert_eq!(sorted(got), sorted(want), "terms fox|dog");

    // min_match 2: [brown, fox, dog]
    let got = run(
        &r,
        &Query::MinMatch {
            subs: vec![
                Query::Term {
                    field: "body".into(),
                    term: b"brown".to_vec(),
                    boost: 1.0,
                },
                Query::Term {
                    field: "body".into(),
                    term: b"fox".to_vec(),
                    boost: 1.0,
                },
                Query::Term {
                    field: "body".into(),
                    term: b"dog".to_vec(),
                    boost: 1.0,
                },
            ],
            min_match: 2,
        },
    );
    let want: Vec<&str> = DOCS
        .iter()
        .filter(|(_, body, _)| {
            let t = toks(body);
            let n = ["brown", "fox", "dog"]
                .iter()
                .filter(|w| t.iter().any(|s| s.as_str() == **w))
                .count();
            n >= 2
        })
        .map(|(pk, ..)| *pk)
        .collect();
    assert_eq!(sorted(got), sorted(want), "min_match 2/3");
}
