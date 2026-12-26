//! M6d 端到端集成测试：建索引→搜索→更新→删除→合并→快照读全流程
//! （全字段类型 Text/Keyword/Number/Float/Double/Boolean/StoredOnly），
//! 另含 ByNestedFilter 对拍。

use scrutari::common::zv::encode_zvlong_be;
use scrutari::directory::FsDirectory;
use scrutari::formats::fastfield::FFValue;
use scrutari::index::merge::DocsPolicy;
use scrutari::index::IndexOptions;
use scrutari::search::{Query, SearchOptions};
use scrutari_easy::{Document, EasyIndex, FieldType, SchemaBuilder, StoredValue};

fn schema() -> scrutari_easy::Schema {
    SchemaBuilder::new()
        .keyword("pk")
        .unwrap()
        .text("title")
        .unwrap()
        .field("num", FieldType::Number)
        .unwrap()
        .field("price", FieldType::Double)
        .unwrap()
        .field("ratio", FieldType::Float)
        .unwrap()
        .field("ok", FieldType::Boolean)
        .unwrap()
        .field("payload", FieldType::StoredOnly)
        .unwrap()
        .build()
}

fn doc(i: u32) -> Document {
    Document::new()
        .text("pk", format!("k{i}"))
        .text(
            "title",
            if i.is_multiple_of(2) {
                "alpha fox jumps high"
            } else {
                "beta dog runs fast"
            },
        )
        .number("num", (i as i64 - 3) * 10)
        .double("price", i as f64 * 1.5)
        .float("ratio", 0.5)
        .boolean("ok", i.is_multiple_of(2))
        .stored("payload", format!("payload-{i}"))
}

fn term_q(field: &str, term: &[u8]) -> Query {
    Query::Term {
        field: field.into(),
        term: term.to_vec(),
        boost: 1.0,
    }
}

/// 从 hits 取 pk 集合（经 stored）。
fn pks(index: &EasyIndex, hits: &[scrutari::search::Hit]) -> Vec<String> {
    let s = index.searcher().unwrap();
    let mut out = Vec::new();
    for h in hits {
        for (name, v) in s.stored(h).unwrap() {
            if name == "pk" {
                if let StoredValue::Text(t) = v {
                    out.push(t);
                }
            }
        }
    }
    out.sort();
    out
}

fn search_pks(index: &EasyIndex, q: &Query, wand: bool) -> Vec<String> {
    let s = index.searcher().unwrap();
    let hits = s
        .search(
            q,
            &SearchOptions {
                top_k: 100,
                scorer: scrutari::search::scorer::ScorerKind::Bm25,
                use_wand: wand,
            },
        )
        .unwrap();
    pks(index, &hits)
}

#[test]
fn test_e2e_write_search_update_delete_merge_snapshot() {
    let tmp = tempfile::TempDir::new().unwrap();
    let index = EasyIndex::open(
        Box::new(FsDirectory::new(tmp.path()).unwrap()),
        schema(),
        IndexOptions {
            segment_docs_max: 3,
            verify_checksums: false,
            auto_merge: None,
        },
    )
    .unwrap();

    // ---- 1) 建索引：6 docs → 2+ 段 ----
    {
        let mut w = index.writer();
        for i in 0..6u32 {
            w.add_document(&doc(i)).unwrap();
        }
        w.commit().unwrap();
    }
    let s1 = index.searcher().unwrap();
    assert_eq!(s1.live_doc_count(), 6);

    // 各字段类型查询
    assert_eq!(
        search_pks(&index, &term_q("title", b"fox"), false),
        vec!["k0", "k2", "k4"]
    );
    // Number 范围（zvlong 字节序 term，[-20, 10] 含界）
    let num_range = Query::Range {
        field: "num".into(),
        low: Some(encode_zvlong_be(-20).to_vec()),
        high: Some(encode_zvlong_be(10).to_vec()),
        include_low: true,
        include_high: true,
    };
    assert_eq!(
        search_pks(&index, &num_range, false),
        vec!["k1", "k2", "k3", "k4"]
    );
    // Boolean term（"1"）
    assert_eq!(
        search_pks(&index, &term_q("ok", b"1"), false),
        vec!["k0", "k2", "k4"]
    );
    // Double GranularRange（zvfloat，[3, 6]）→ price ∈ {3.0, 4.5, 6.0} = k2,k3,k4
    let price_range = Query::GranularRange {
        field: "price".into(),
        low: Some(3.0),
        high: Some(6.0),
        include_low: true,
        include_high: true,
    };
    assert_eq!(
        search_pks(&index, &price_range, false),
        vec!["k2", "k3", "k4"]
    );
    // FieldExists + WAND smoke（Or-of-terms 开/关一致）
    assert_eq!(
        search_pks(
            &index,
            &Query::FieldExists {
                field: "num".into()
            },
            false
        ),
        vec!["k0", "k1", "k2", "k3", "k4", "k5"]
    );
    let or = Query::Or(vec![term_q("title", b"fox"), term_q("title", b"dog")]);
    assert_eq!(
        search_pks(&index, &or, false),
        search_pks(&index, &or, true)
    );

    // stored/value 回读
    {
        let s = index.searcher().unwrap();
        let hits = s
            .search(&term_q("pk", b"k2"), &SearchOptions::default())
            .unwrap();
        assert_eq!(hits.len(), 1);
        let stored = s.stored(&hits[0]).unwrap();
        assert_eq!(
            stored.iter().find(|(n, _)| n == "pk").unwrap().1,
            StoredValue::Text("k2".into())
        );
        assert_eq!(
            stored.iter().find(|(n, _)| n == "payload").unwrap().1,
            StoredValue::Bytes(b"payload-2".to_vec())
        );
        assert_eq!(s.value(&hits[0], "num").unwrap(), Some(FFValue::I64(-10)));
        assert_eq!(s.value(&hits[0], "price").unwrap(), Some(FFValue::F64(3.0)));
        assert_eq!(s.value(&hits[0], "ok").unwrap(), Some(FFValue::Bool(true)));
    }

    // ---- 2) 更新（replace k3）+ 删除（k4） ----
    {
        let mut w = index.writer();
        w.replace(
            "pk",
            "k3",
            &Document::new()
                .text("pk", "k3")
                .text("title", "gamma fox sleeps")
                .number("num", -30)
                .double("price", 99.0)
                .float("ratio", 0.25)
                .boolean("ok", false)
                .stored("payload", "payload-3b"),
        )
        .unwrap();
        w.remove("pk", "k4").unwrap();
        w.commit().unwrap();
    }
    let s2 = index.searcher().unwrap();
    assert_eq!(s2.live_doc_count(), 5);
    assert_eq!(
        search_pks(&index, &term_q("title", b"fox"), false),
        vec!["k0", "k2", "k3"]
    );
    assert!(!search_pks(&index, &term_q("title", b"jumps"), false).contains(&"k4".to_string()));

    // ---- 3) 合并 ----
    let gen = index
        .consolidate(&DocsPolicy { below_docs: 1000 })
        .unwrap()
        .expect("merged");
    assert!(gen > 0);
    let s3 = index.searcher().unwrap();
    let ins = s3.inspect();
    assert_eq!(ins.segments.len(), 1, "合并后单段");
    // 合并后结果集与合并前一致
    assert_eq!(
        search_pks(&index, &term_q("title", b"fox"), false),
        vec!["k0", "k2", "k3"]
    );
    assert_eq!(
        search_pks(&index, &num_range, false),
        vec!["k1", "k2"],
        "k3 已 replace（num=-30 出界）、k4 已删"
    );
    // 合并段上的 replace 语义仍正确（mask 生效）
    {
        let mut w = index.writer();
        w.replace(
            "pk",
            "k0",
            &Document::new()
                .text("pk", "k0")
                .text("title", "delta owl hoots")
                .number("num", 50)
                .double("price", 1.0)
                .float("ratio", 0.1)
                .boolean("ok", false)
                .stored("payload", "payload-0b"),
        )
        .unwrap();
        w.commit().unwrap();
    }
    assert_eq!(
        search_pks(&index, &term_q("title", b"fox"), false),
        vec!["k2", "k3"]
    );
    assert_eq!(
        search_pks(&index, &term_q("title", b"owl"), false),
        vec!["k0"]
    );

    // ---- 4) 快照读隔离：s1（合并前的旧快照）仍见旧世界 ----
    assert_eq!(
        search_pks(&index, &term_q("title", b"fox"), false),
        vec!["k2", "k3"]
    );
    {
        // s1 是旧 reader：其快照（k4 仍在、k3 为旧值）不被后续 commit/merge 影响
        let hits = s1
            .search(&term_q("pk", b"k4"), &SearchOptions::default())
            .unwrap();
        assert_eq!(hits.len(), 1, "旧快照 MVCC 隔离：s1 仍见 k4");
        assert!(s1
            .search(&term_q("title", b"sleeps"), &SearchOptions::default())
            .unwrap()
            .is_empty());
    }
    // inspect 终态
    let ins = s3.inspect();
    assert!(ins.fields.iter().any(|f| f.name == "title"));
    assert!(ins.segments[0].byte_size > 0);
}

#[test]
fn test_e2e_nested_join() {
    // 父/子同段（iresearch nested 语义）：gid keyword join key
    let tmp = tempfile::TempDir::new().unwrap();
    let sc = SchemaBuilder::new()
        .keyword("pk")
        .unwrap()
        .keyword("kind")
        .unwrap()
        .keyword("gid")
        .unwrap()
        .text("body")
        .unwrap()
        .build();
    let index = EasyIndex::open(
        Box::new(FsDirectory::new(tmp.path()).unwrap()),
        sc,
        IndexOptions::default(),
    )
    .unwrap();
    {
        let mut w = index.writer();
        let add =
            |w: &mut scrutari_easy::EasyWriter, pk: &str, kind: &str, gid: &str, body: &str| {
                w.add_document(
                    &Document::new()
                        .text("pk", pk)
                        .text("kind", kind)
                        .text("gid", gid)
                        .text("body", body),
                )
                .unwrap();
            };
        add(&mut w, "k1", "parent", "g1", "alpha parent");
        add(&mut w, "k2", "parent", "g2", "beta parent");
        add(&mut w, "c1", "child", "g1", "red fox");
        add(&mut w, "c2", "child", "g2", "blue cat");
        w.commit().unwrap();
    }
    let q = Query::ByNestedFilter {
        key_field: "gid".into(),
        group: Box::new(term_q("kind", b"parent")),
        nested: Box::new(term_q("body", b"fox")),
    };
    // nested fox → c1(g1) → 父 k1
    assert_eq!(search_pks(&index, &q, false), vec!["k1".to_string()]);
    // nested blue → c2(g2) → 父 k2
    let q2 = Query::ByNestedFilter {
        key_field: "gid".into(),
        group: Box::new(term_q("kind", b"parent")),
        nested: Box::new(term_q("body", b"blue")),
    };
    assert_eq!(search_pks(&index, &q2, false), vec!["k2".to_string()]);
}
