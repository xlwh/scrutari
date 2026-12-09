//! M5 golden 测试：column_existence（Query::FieldExists，M5b）。
//!
//! 语料：6 docs（k0..k5），偶数 doc 显式设置 num 值（k0/k2/k4），
//! 奇数 doc 未设置（稠密零值 + 存在性 = 未设置）。

use scrutari::analysis::standard::{StandardOptions, StandardStream};
use scrutari::analysis::{Token, TokenStream};
use scrutari::directory::MemoryDirectory;
use scrutari::formats::fastfield::{FFType, FFValue};
use scrutari::index::{FieldFeatures, IndexOptions, IndexReader, IndexWriter};
use scrutari::search::scorer::ScorerKind;
use scrutari::search::{prepare, search, Query, SearchOptions};

fn analyze(text: &str) -> Vec<Token> {
    let mut s = StandardStream::new(StandardOptions::default());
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

/// 语料 body 词（k0..k5 对应）。
const BODIES: [&str; 6] = ["fox", "dog", "cat", "fox", "dog", "bird"];

fn build() -> (IndexReader, IndexWriter) {
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    w.declare_field("pk", FieldFeatures::text()).unwrap();
    w.declare_field("body", FieldFeatures::text()).unwrap();
    w.declare_field("num", FieldFeatures::value(FFType::U64))
        .unwrap();
    let mut b = w.get_batch();
    for i in 0..6u64 {
        b.start_doc();
        b.add_tokens("pk", &analyze(&format!("k{i}"))).unwrap();
        b.add_tokens("body", &analyze(BODIES[i as usize])).unwrap();
        if i % 2 == 0 {
            b.add_value("num", FFValue::U64(i * 10)).unwrap();
        }
        b.end_doc();
    }
    w.commit().unwrap();
    drop(b);
    let reader = w.open_reader().unwrap();
    (reader, w)
}

/// 从 hits 还原 pk 串（每 doc 的 pk term 唯一）。
fn pks_of(reader: &IndexReader, hits: &[scrutari::search::Hit]) -> Vec<String> {
    let snap = reader.snapshot();
    let fid = snap.field_id("pk").unwrap();
    let mut out = Vec::new();
    for h in hits {
        let seg = &snap.segments()[h.segment];
        let mut found = String::new();
        let mut it = seg.terms_iter(fid).unwrap();
        while let Some(e) = it.next_entry().unwrap() {
            let mut pit = seg.postings(fid, &e.meta).unwrap();
            while let Some((doc, _)) = pit.advance() {
                if doc == h.doc {
                    found = String::from_utf8_lossy(&e.term).into_owned();
                    break;
                }
            }
            if !found.is_empty() {
                break;
            }
        }
        out.push(found);
    }
    out.sort();
    out
}

#[test]
fn test_field_exists_basic() {
    let (reader, _w) = build();
    let p = prepare(&Query::FieldExists {
        field: "num".into(),
    })
    .unwrap();
    let hits = search(&reader.snapshot(), &p, &opts(10)).unwrap();
    assert_eq!(pks_of(&reader, &hits), vec!["k0", "k2", "k4"]);
}

#[test]
fn test_field_exists_and_term() {
    let (reader, _w) = build();
    let q = Query::And(vec![
        Query::FieldExists {
            field: "num".into(),
        },
        Query::Term {
            field: "body".into(),
            term: b"dog".to_vec(),
            boost: 1.0,
        },
    ]);
    let p = prepare(&q).unwrap();
    let hits = search(&reader.snapshot(), &p, &opts(10)).unwrap();
    // body=dog: k1(未设置)/k4(有值) → 交集 k4
    assert_eq!(pks_of(&reader, &hits), vec!["k4"]);
}

#[test]
fn test_field_exists_excludes_deleted() {
    let (_reader, w) = build();
    // 删除 k2（显式设置过 num）
    let mut b = w.get_batch();
    b.remove("pk", b"k2");
    w.commit().unwrap();
    drop(b);
    let r2 = w.open_reader().unwrap();
    let p = prepare(&Query::FieldExists {
        field: "num".into(),
    })
    .unwrap();
    let hits = search(&r2.snapshot(), &p, &opts(10)).unwrap();
    assert_eq!(pks_of(&r2, &hits), vec!["k0", "k4"]);
}

#[test]
fn test_field_exists_non_ff_field_empty() {
    let (reader, _w) = build();
    // body 无 fastfield 特征 → FieldExists 空结果
    let p = prepare(&Query::FieldExists {
        field: "body".into(),
    })
    .unwrap();
    let hits = search(&reader.snapshot(), &p, &opts(10)).unwrap();
    assert!(hits.is_empty());
}

#[test]
fn test_segment_existence_column_direct() {
    let (reader, _w) = build();
    let snap = reader.snapshot();
    let fid = snap.field_id("num").unwrap();
    for seg in snap.segments() {
        let ex = seg.field_exists_docs(fid).expect("existence column");
        let docs: Vec<u32> = ex.iter().collect();
        assert_eq!(docs, vec![0, 2, 4], "显式设置值的 docs（含后续删除判定前）");
        // ff 列本身可用
        let ff = seg.fastfield(fid).expect("ff column");
        assert_eq!(ff.get(1).unwrap(), FFValue::U64(0)); // 未设置 → 稠密零值
        assert_eq!(ff.get(2).unwrap(), FFValue::U64(20));
    }
}

// ---- M5d：ngram_similarity（查询文本 ngram 化 → MinMatch） ----

use scrutari::analysis::ngram::{NgramOptions, NgramStream};

/// 文本 → distinct ngram 集合（UTF-8 字符粒度，min..=max）。
fn ngrams_of(text: &str, min: usize, max: usize) -> std::collections::BTreeSet<Vec<u8>> {
    let opts = NgramOptions {
        min_gram: min,
        max_gram: max,
        preserve_original: false,
        binary: false,
        start_marker: String::new(),
        end_marker: String::new(),
    };
    let mut st = NgramStream::new(opts).unwrap();
    assert!(st.reset(text.as_bytes()));
    let mut out = std::collections::BTreeSet::new();
    while let Some(t) = st.next() {
        out.insert(t.term.clone());
    }
    out
}

#[test]
fn test_ngram_similarity_matches_bruteforce() {
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    w.declare_field("pk", FieldFeatures::text()).unwrap();
    w.declare_field("body", FieldFeatures::text()).unwrap();
    let texts: [(&str, &str); 6] = [
        ("k0", "hello world"),
        ("k1", "help me now"),
        ("k2", "yellow sun"),
        ("k3", "hello there friend"),
        ("k4", "completely different stuff"),
        ("k5", "quick brown fox"),
    ];
    let mut b = w.get_batch();
    for (pk, text) in texts {
        b.start_doc();
        b.add_tokens("pk", &analyze(pk)).unwrap();
        // body 用 ngram(2,3) 分析器语义写入
        let opts = NgramOptions {
            min_gram: 2,
            max_gram: 3,
            preserve_original: false,
            binary: false,
            start_marker: String::new(),
            end_marker: String::new(),
        };
        let mut st = NgramStream::new(opts).unwrap();
        assert!(st.reset(text.as_bytes()));
        let toks: Vec<Token> = std::iter::from_fn(|| st.next().cloned()).collect();
        b.add_tokens("body", &toks).unwrap();
        b.end_doc();
    }
    w.commit().unwrap();
    drop(b);
    let reader = w.open_reader().unwrap();

    // brute-force 参照：overlap = |query_grams ∩ doc_grams| / |query_grams| ≥ th
    let query_text = "hello world";
    let q_grams = ngrams_of(query_text, 2, 3);
    for th in [0.3f32, 0.5, 0.8, 1.0] {
        let mut expected = Vec::new();
        for (pk, text) in texts {
            let d_grams = ngrams_of(text, 2, 3);
            let hit = q_grams.iter().filter(|g| d_grams.contains(*g)).count();
            if (hit as f32) >= th * q_grams.len() as f32 {
                expected.push(pk.to_string());
            }
        }
        expected.sort();

        let q = Query::NgramSimilarity {
            field: "body".into(),
            text: query_text.as_bytes().to_vec(),
            min_gram: 2,
            max_gram: 3,
            threshold: th,
        };
        let p = prepare(&q).unwrap();
        let hits = search(&reader.snapshot(), &p, &opts(10)).unwrap();
        assert_eq!(pks_of(&reader, &hits), expected, "threshold {th}");
    }
}

#[test]
fn test_ngram_similarity_validation_and_empty() {
    // 非法参数
    assert!(prepare(&Query::NgramSimilarity {
        field: "f".into(),
        text: b"ab".to_vec(),
        min_gram: 0,
        max_gram: 2,
        threshold: 0.5,
    })
    .is_err());
    assert!(prepare(&Query::NgramSimilarity {
        field: "f".into(),
        text: b"ab".to_vec(),
        min_gram: 3,
        max_gram: 2,
        threshold: 0.5,
    })
    .is_err());
    assert!(prepare(&Query::NgramSimilarity {
        field: "f".into(),
        text: b"ab".to_vec(),
        min_gram: 1,
        max_gram: 2,
        threshold: 0.0,
    })
    .is_err());
    assert!(prepare(&Query::NgramSimilarity {
        field: "f".into(),
        text: b"ab".to_vec(),
        min_gram: 1,
        max_gram: 2,
        threshold: 1.5,
    })
    .is_err());
    // 无字段 → 空结果
    let (reader, _w) = build();
    let q = Query::NgramSimilarity {
        field: "nope".into(),
        text: b"hello".to_vec(),
        min_gram: 2,
        max_gram: 3,
        threshold: 0.5,
    };
    let p = prepare(&q).unwrap();
    let hits = search(&reader.snapshot(), &p, &opts(10)).unwrap();
    assert!(hits.is_empty());
}
