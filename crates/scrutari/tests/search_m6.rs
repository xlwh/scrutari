//! M6 golden 测试：ByNestedFilter（父子嵌套 join，M6c）。
//!
//! 语义（对齐 iresearch by_nested_filter）：group/nested 文档通过 `key_field`
//! 共享 join key term；**join 在段内执行**（iresearch 语义：nested 子文档与
//! 父文档同段写入；跨段父/子不 join）。分数 = group 子查询分数。

use scrutari::analysis::raw::RawStream;
use scrutari::analysis::standard::{StandardOptions, StandardStream};
use scrutari::analysis::{Token, TokenStream};
use scrutari::directory::MemoryDirectory;
use scrutari::index::{FieldFeatures, IndexOptions, IndexReader, IndexWriter};
use scrutari::search::scorer::ScorerKind;
use scrutari::search::{prepare, search, Query, SearchOptions};

fn raw(text: &str) -> Vec<Token> {
    let mut s = RawStream::new();
    assert!(s.reset(text.as_bytes()));
    std::iter::from_fn(|| s.next().cloned()).collect()
}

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

/// 语料（单段，父/子同段）：
/// 父 k1(g1)/k2(g2)/k3(g3)；子 c1(g1, red fox)/c2(g2, red dog)/c3(g3, blue cat)。
fn build() -> (IndexReader, IndexWriter) {
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    let kw = FieldFeatures {
        freq: true,
        pos: false,
        offsets: false,
        norms: false,
        values: None,
    };
    w.declare_field("pk", kw).unwrap();
    w.declare_field("kind", kw).unwrap();
    w.declare_field("gid", kw).unwrap();
    w.declare_field("body", FieldFeatures::text()).unwrap();
    let mut b = w.get_batch();
    let add =
        |b: &mut scrutari::index::WriterBatch, pk: &str, kind: &str, gid: &str, body: &str| {
            b.start_doc();
            b.add_tokens("pk", &raw(pk)).unwrap();
            b.add_tokens("kind", &raw(kind)).unwrap();
            b.add_tokens("gid", &raw(gid)).unwrap();
            b.add_stored("pk", pk.as_bytes()).unwrap();
            b.add_tokens("body", &analyze(body)).unwrap();
            b.end_doc();
        };
    add(&mut b, "k1", "parent", "g1", "alpha parent text");
    add(&mut b, "k2", "parent", "g2", "beta parent text");
    add(&mut b, "k3", "parent", "g3", "gamma parent text");
    add(&mut b, "c1", "child", "g1", "red fox");
    add(&mut b, "c2", "child", "g2", "red dog");
    add(&mut b, "c3", "child", "g3", "blue cat");
    w.commit().unwrap();
    drop(b);
    (w.open_reader().unwrap(), w)
}

fn nested_query(nested: Query) -> Query {
    Query::ByNestedFilter {
        key_field: "gid".into(),
        group: Box::new(Query::Term {
            field: "kind".into(),
            term: b"parent".to_vec(),
            boost: 1.0,
        }),
        nested: Box::new(nested),
    }
}

fn pks_of(reader: &IndexReader, hits: &[scrutari::search::Hit]) -> Vec<String> {
    let snap = reader.snapshot();
    let fid = snap.field_id("pk").unwrap();
    let mut out = Vec::new();
    for h in hits {
        let seg = &snap.segments()[h.segment];
        let sd = seg.stored(h.doc).unwrap().expect("pk stored");
        out.push(String::from_utf8_lossy(sd.get(fid as u16).unwrap()).into_owned());
    }
    out.sort();
    out
}

fn term_q(field: &str, term: &[u8]) -> Query {
    Query::Term {
        field: field.into(),
        term: term.to_vec(),
        boost: 1.0,
    }
}

#[test]
fn test_nested_filter_basic() {
    let (reader, _w) = build();
    // fox → c1(g1) → k1
    let hits = {
        let p = prepare(&nested_query(term_q("body", b"fox"))).unwrap();
        search(&reader.snapshot(), &p, &opts(10)).unwrap()
    };
    assert_eq!(pks_of(&reader, &hits), vec!["k1".to_string()]);
    // red → c1+c2 → k1+k2
    let hits = {
        let p = prepare(&nested_query(term_q("body", b"red"))).unwrap();
        search(&reader.snapshot(), &p, &opts(10)).unwrap()
    };
    assert_eq!(
        pks_of(&reader, &hits),
        vec!["k1".to_string(), "k2".to_string()]
    );
    // blue → c3 → k3
    let hits = {
        let p = prepare(&nested_query(term_q("body", b"blue"))).unwrap();
        search(&reader.snapshot(), &p, &opts(10)).unwrap()
    };
    assert_eq!(pks_of(&reader, &hits), vec!["k3".to_string()]);
    // nested 无命中 → 空
    let hits = {
        let p = prepare(&nested_query(term_q("body", b"zebra"))).unwrap();
        search(&reader.snapshot(), &p, &opts(10)).unwrap()
    };
    assert!(hits.is_empty());
}

#[test]
fn test_nested_filter_deletion() {
    let (_reader, w) = build();
    // 删除 c2 → red 只剩 c1 → k1
    let mut b = w.get_batch();
    b.remove("pk", b"c2");
    w.commit().unwrap();
    drop(b);
    let r2 = w.open_reader().unwrap();
    let p = prepare(&nested_query(term_q("body", b"red"))).unwrap();
    let hits = search(&r2.snapshot(), &p, &opts(10)).unwrap();
    assert_eq!(pks_of(&r2, &hits), vec!["k1".to_string()]);
}

#[test]
fn test_nested_filter_score_preserved() {
    let (reader, _w) = build();
    // group 单独的分数 vs 嵌套过滤后的分数（同 doc 应相等：分数 = group）
    let p_group = prepare(&term_q("kind", b"parent")).unwrap();
    let group_hits = search(&reader.snapshot(), &p_group, &opts(10)).unwrap();
    let p_nested = prepare(&nested_query(term_q("body", b"fox"))).unwrap();
    let nested_hits = search(&reader.snapshot(), &p_nested, &opts(10)).unwrap();
    assert_eq!(nested_hits.len(), 1);
    let k1_group = group_hits
        .iter()
        .find(|h| pks_of(&reader, std::slice::from_ref(h)) == vec!["k1".to_string()])
        .expect("k1 in group");
    assert_eq!(
        nested_hits[0].score, k1_group.score,
        "嵌套过滤保留 group 分数"
    );
}

#[test]
fn test_nested_filter_cross_segment_empty() {
    // 段内 join 语义：父与子跨段 → 不 join（空结果）
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    let kw = FieldFeatures {
        freq: true,
        pos: false,
        offsets: false,
        norms: false,
        values: None,
    };
    w.declare_field("pk", kw).unwrap();
    w.declare_field("kind", kw).unwrap();
    w.declare_field("gid", kw).unwrap();
    w.declare_field("body", FieldFeatures::text()).unwrap();
    // 批 1：父
    {
        let mut b = w.get_batch();
        b.start_doc();
        b.add_tokens("pk", &raw("k1")).unwrap();
        b.add_tokens("kind", &raw("parent")).unwrap();
        b.add_tokens("gid", &raw("g1")).unwrap();
        b.end_doc();
        w.commit().unwrap();
        drop(b);
    }
    // 批 2：子（另一段）
    {
        let mut b = w.get_batch();
        b.start_doc();
        b.add_tokens("pk", &raw("c1")).unwrap();
        b.add_tokens("kind", &raw("child")).unwrap();
        b.add_tokens("gid", &raw("g1")).unwrap();
        b.add_tokens("body", &analyze("red fox")).unwrap();
        b.end_doc();
        w.commit().unwrap();
        drop(b);
    }
    let reader = w.open_reader().unwrap();
    let p = prepare(&nested_query(term_q("body", b"fox"))).unwrap();
    let hits = search(&reader.snapshot(), &p, &opts(10)).unwrap();
    assert!(hits.is_empty(), "跨段父/子不 join（iresearch 同段语义）");
}

#[test]
fn test_nested_filter_validation() {
    // 空 key_field
    assert!(prepare(&Query::ByNestedFilter {
        key_field: String::new(),
        group: Box::new(Query::All),
        nested: Box::new(Query::All),
    })
    .is_err());
    // 子查询非法传导
    assert!(prepare(&Query::ByNestedFilter {
        key_field: "gid".into(),
        group: Box::new(Query::Term {
            field: String::new(),
            term: b"x".to_vec(),
            boost: 1.0,
        }),
        nested: Box::new(Query::All),
    })
    .is_err());
}
