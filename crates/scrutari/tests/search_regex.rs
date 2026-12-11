//! M9 golden 测试：Query::Regex 对 brute-force 参照实现（结果集 100% 一致），
//! 以及 prepare 校验拒绝用例与 wildcard 语义交叉验证。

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

/// 语料：pk + body（与 search_m4b 同语料）。
const DOCS: &[(&str, &str)] = &[
    ("d1", "brown fox runs fast"),
    ("d2", "quick brown dog"),
    ("d3", "fox jumps high"),
    ("d4", "the brown bear sleeps"),
    ("d5", "foxy lady dances"),
    ("d6", "a red fox in the box"),
];

fn build() -> (
    scrutari::index::IndexReader,
    Vec<(&'static str, &'static str)>,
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
    let mut b = w.get_batch();
    for (pk, body) in DOCS {
        b.start_doc();
        b.add_tokens("pk", &analyze(pk)).unwrap();
        b.add_tokens("body", &analyze(body)).unwrap();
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

/// brute-force 参照：body 分词后逐 term 用 regex-automata 全 term 匹配判定。
///
/// 引擎语义 = 模式匹配整个 term（anchored 起始 + key 末态判定），等价于
/// 对整个 term 做 `^(?:pat)$` 的非锚定 is_match——参照实现须同语义包裹，
/// 否则 "foxy" 含 "fox" 会被非锚定搜索误命中。
fn brute_force_regex(corpus: &[(&'static str, &'static str)], pattern: &str) -> Vec<&'static str> {
    let wrapped = format!("^(?:{pattern})$");
    let regex = regex_automata::dfa::regex::Regex::new(&wrapped).unwrap();
    corpus
        .iter()
        .filter(|(_, body)| toks(body).iter().any(|t| regex.is_match(t)))
        .map(|(pk, ..)| *pk)
        .collect()
}

fn regex_query(pattern: &str) -> Query {
    Query::Regex {
        field: "body".into(),
        pattern: pattern.as_bytes().to_vec(),
    }
}

#[test]
fn test_regex_golden() {
    let (r, corpus) = build();
    let cases: &[&str] = &[
        // 字面量
        "fox",
        // alternation
        "fox|dog",
        // char class
        "f[ox]x",
        "[a-z]{3}",
        // 通配点号
        "f.x",
        "f..y",
        // 量词
        "qu+ick",
        "o{2}",
        // 字符集否定
        "[^b]ox",
        // 全匹配 .*（对齐 wildcard "*"）
        ".*",
        // 前缀/后缀（wildcard f*x / f?x 的 regex 等价）
        "f.*x",
        "f.x",
        // 尾锚 `$`（全 term 匹配下与无 $ 等价；显式 $ 不得破坏语义）
        "fox$",
        "^(?:fox)$",
        // 大小写字面量（standard 分析器已 lowercase）
        "FOX",
        // 无匹配
        "zebra",
        "zz*",
    ];
    for pat in cases {
        let got = run(&r, &regex_query(pat));
        let want = brute_force_regex(&corpus, pat);
        assert_eq!(
            sorted(got),
            sorted(want),
            "regex '{pat}' 结果集与 brute-force 不一致"
        );
    }
}

#[test]
fn test_regex_wildcard_cross() {
    let (r, _) = build();
    // 交叉验证：`f*x` ≡ regex `f.*x`（wildcard 模式须匹配整个 term，
    // regex 全 term 匹配语义一致）
    let w = run(
        &r,
        &Query::Wildcard {
            field: "body".into(),
            pattern: b"f*x".to_vec(),
        },
    );
    let g = run(&r, &regex_query("f.*x"));
    assert_eq!(sorted(w), sorted(g), "wildcard f*x ≡ regex f.*x");

    // `qu?ck` ≡ `qu.ck`
    let w = run(
        &r,
        &Query::Wildcard {
            field: "body".into(),
            pattern: b"qu?ck".to_vec(),
        },
    );
    let g = run(&r, &regex_query("qu.ck"));
    assert_eq!(sorted(w), sorted(g), "wildcard qu?ck ≡ regex qu.ck");
}

#[test]
fn test_regex_nested_boolean() {
    let (r, _) = build();
    // And：regex ∧ 普通 term
    let got = run(
        &r,
        &Query::And(vec![
            regex_query("f.x"),
            Query::Term {
                field: "body".into(),
                term: b"fox".to_vec(),
                boost: 1.0,
            },
        ]),
    );
    let want: Vec<&str> = DOCS
        .iter()
        .filter(|(_, body)| {
            let t = toks(body);
            t.iter().any(|w| {
                regex_automata::dfa::regex::Regex::new("f.x")
                    .unwrap()
                    .is_match(w)
            }) && t.iter().any(|w| w == "fox")
        })
        .map(|(pk, ..)| *pk)
        .collect();
    assert_eq!(sorted(got), sorted(want), "And(regex f.x, fox)");

    // Not：regex 命中 − 普通命中
    let got = run(
        &r,
        &Query::Not {
            incl: Box::new(regex_query(".*ox.*")),
            excl: Box::new(Query::Term {
                field: "body".into(),
                term: b"fox".to_vec(),
                boost: 1.0,
            }),
        },
    );
    let want: Vec<&str> = DOCS
        .iter()
        .filter(|(_, body)| {
            let t = toks(body);
            t.iter().any(|w| {
                regex_automata::dfa::regex::Regex::new(".*ox.*")
                    .unwrap()
                    .is_match(w)
            }) && !t.iter().any(|w| w == "fox")
        })
        .map(|(pk, ..)| *pk)
        .collect();
    assert_eq!(sorted(got), sorted(want), "Not(.*ox.* − fox)");
}

#[test]
fn test_regex_prepare_validation() {
    // 非法模式编译失败拒绝
    let p = prepare(&regex_query("([unclosed"));
    assert!(p.is_err(), "invalid regex must be rejected");
    // 空字段/空模式拒绝
    assert!(
        prepare(&Query::Regex {
            field: "".into(),
            pattern: b"fox".to_vec(),
        })
        .is_err(),
        "empty field"
    );
    assert!(
        prepare(&Query::Regex {
            field: "body".into(),
            pattern: Vec::new(),
        })
        .is_err(),
        "empty pattern"
    );
    // 非法 UTF-8 模式拒绝
    assert!(
        prepare(&Query::Regex {
            field: "body".into(),
            pattern: vec![0xff, 0xfe],
        })
        .is_err(),
        "non-UTF-8 pattern"
    );
    // lookaround（dense DFA 不支持）拒绝
    assert!(
        prepare(&regex_query("fo(?=x)")).is_err(),
        "lookaround must be rejected"
    );
}

#[test]
fn test_regex_bench_scored() {
    // 打分语义：与 wildcard 一致（命中 term 的 freq 打分）——分数 > 0 且
    // 结果集同 pattern 的 term 路径一致（golden 已对拍），此处仅验证可打分
    let (r, _) = build();
    let p = prepare(&regex_query("fox|dog")).unwrap();
    let hits = search(
        &r.snapshot(),
        &p,
        &SearchOptions {
            top_k: 100,
            scorer: ScorerKind::Bm25,
            use_wand: false,
        },
    )
    .unwrap();
    assert!(!hits.is_empty());
    assert!(
        hits.iter().all(|h| h.score > 0.0),
        "regex hits must be scored (freq-based like wildcard)"
    );
}
