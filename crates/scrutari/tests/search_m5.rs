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
