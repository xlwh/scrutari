//! M5c 集成测试：删除后合并正确性 + 多轮写删合压 IO 稳定性。
//!
//! 正确性基线：合并前后（1）pk→stored/norm/fastfield/existence 全对；
//! （2）各查询结果集（pk 集合）一致（分数允许变化：BM25 段级统计在
//! 合并后按 live doc 重算，对齐 iresearch 语义）；（3）合并段 doc id
//! 连续且无 docs_mask；（4）合并后新删除查询仍按 tick 正确遮蔽。

use scrutari::analysis::standard::{StandardOptions, StandardStream};
use scrutari::analysis::{Token, TokenStream};
use scrutari::directory::MemoryDirectory;
use scrutari::formats::fastfield::{FFType, FFValue};
use scrutari::index::merge::{DocsPolicy, TierPolicy};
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

/// 语料：10 docs（k0..k9），偶数 pk 设 num 值。
const PKS: [&str; 10] = ["k0", "k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9"];
const BODIES: [&str; 10] = [
    "fox runs fast",
    "quick brown dog",
    "cat sleeps",
    "fox jumps high",
    "dog barks loud",
    "bird flies away",
    "fox and dog play",
    "cat and bird",
    "red fox box",
    "the lazy dog",
];

struct Builder {
    w: IndexWriter,
    b: scrutari::index::WriterBatch,
}

impl Builder {
    fn new() -> Self {
        let dir = Box::new(MemoryDirectory::new());
        let w = IndexWriter::open(
            dir,
            IndexOptions {
                segment_docs_max: 5,
                verify_checksums: false,
                auto_merge: None,
            },
        )
        .unwrap();
        w.declare_field("pk", FieldFeatures::text()).unwrap();
        w.declare_field("body", FieldFeatures::text()).unwrap();
        w.declare_field("num", FieldFeatures::value(FFType::U64))
            .unwrap();
        let b = w.get_batch();
        Builder { w, b }
    }

    fn add_doc(&mut self, i: usize) {
        self.b.start_doc();
        self.b.add_tokens("pk", &analyze(PKS[i])).unwrap();
        self.b.add_tokens("body", &analyze(BODIES[i])).unwrap();
        self.b.set_norm("body", 100 + i as u8).unwrap();
        self.b.add_stored("pk", PKS[i].as_bytes()).unwrap();
        self.b.add_stored("body", BODIES[i].as_bytes()).unwrap();
        if i.is_multiple_of(2) {
            self.b
                .add_value("num", FFValue::U64(i as u64 * 100))
                .unwrap();
        }
        self.b.end_doc();
    }

    fn remove(&mut self, pk: &str) {
        self.b.remove("pk", pk.as_bytes());
    }
}

/// 全部 doc 状态快照：pk → (body_stored, norm, num_value)。
fn doc_state(
    reader: &IndexReader,
) -> std::collections::BTreeMap<String, (String, u8, Option<u64>)> {
    let snap = reader.snapshot();
    let pk_fid = snap.field_id("pk").unwrap();
    let body_fid = snap.field_id("body").unwrap();
    let num_fid = snap.field_id("num").unwrap();
    let mut out = std::collections::BTreeMap::new();
    for seg in snap.segments() {
        for doc in 0..seg.doc_count() {
            if seg.docs_mask().map(|m| m.contains(doc)).unwrap_or(false) {
                continue;
            }
            let sd = seg.stored(doc).unwrap().expect("stored present");
            let pk = String::from_utf8_lossy(sd.get(pk_fid as u16).unwrap()).into_owned();
            let body = String::from_utf8_lossy(sd.get(body_fid as u16).unwrap()).into_owned();
            let norm = seg.norm(body_fid, doc).unwrap().unwrap_or(0);
            let num = seg
                .field_exists_docs(num_fid)
                .filter(|ex| ex.contains(doc))
                .map(
                    |_| match seg.fastfield(num_fid).unwrap().get(doc).unwrap() {
                        FFValue::U64(v) => v,
                        _ => panic!("num is u64"),
                    },
                );
            out.insert(pk, (body, norm, num));
        }
    }
    out
}

/// 单段 doc 连续性：合并段无 mask、doc_count == live。
fn assert_contiguous(reader: &IndexReader) {
    let snap = reader.snapshot();
    for seg in snap.segments() {
        assert!(
            seg.docs_mask().map(|m| m.is_empty()).unwrap_or(true),
            "merged segment must have no mask"
        );
        assert_eq!(seg.doc_count(), seg.live_doc_count(), "doc id 连续");
    }
}

fn pks_of(reader: &IndexReader, hits: &[scrutari::search::Hit]) -> Vec<String> {
    let snap = reader.snapshot();
    let pk_fid = snap.field_id("pk").unwrap();
    let mut out = Vec::new();
    for h in hits {
        let seg = &snap.segments()[h.segment];
        let sd = seg.stored(h.doc).unwrap().expect("stored");
        out.push(String::from_utf8_lossy(sd.get(pk_fid as u16).unwrap()).into_owned());
    }
    out.sort();
    out
}

fn search_pks(reader: &IndexReader, q: &Query) -> Vec<String> {
    let p = prepare(q).unwrap();
    let hits = search(&reader.snapshot(), &p, &opts(100)).unwrap();
    pks_of(reader, &hits)
}

#[test]
fn test_merge_correctness_after_deletions() {
    // ---- 建索引：10 docs → 2 段（segment_docs_max=5），删 k1/k5 ----
    let mut bd = Builder::new();
    for i in 0..10 {
        bd.add_doc(i);
    }
    bd.remove("k1");
    bd.remove("k5");
    bd.w.commit().unwrap();
    drop(bd.b);

    let pre = bd.w.open_reader().unwrap();
    let state_pre = doc_state(&pre);
    assert_eq!(state_pre.len(), 8, "删除后 8 个 live doc");
    assert!(!state_pre.contains_key("k1") && !state_pre.contains_key("k5"));

    let queries = [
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
        Query::Or(vec![
            Query::Term {
                field: "body".into(),
                term: b"fox".to_vec(),
                boost: 1.0,
            },
            Query::Term {
                field: "body".into(),
                term: b"cat".to_vec(),
                boost: 1.0,
            },
        ]),
        Query::All,
    ];
    let pre_results: Vec<Vec<String>> = queries.iter().map(|q| search_pks(&pre, q)).collect();

    // ---- 合并（docs 策略：全部小段）----
    let policy = DocsPolicy { below_docs: 100 };
    let gen = bd.w.consolidate(&policy).unwrap().expect("merged");
    assert!(gen > 0);

    let post = bd.w.open_reader().unwrap();
    // 合并后单段
    assert_eq!(post.snapshot().segments().len(), 1, "2 段合并为 1 段");
    assert_contiguous(&post);

    // pk→stored/norm/num 全对
    let state_post = doc_state(&post);
    assert_eq!(state_post, state_pre, "合并前后 doc 状态完全一致");

    // 查询结果集一致
    for (i, q) in queries.iter().enumerate() {
        let post_pks = search_pks(&post, q);
        assert_eq!(post_pks, pre_results[i], "query #{i} 结果集一致");
    }

    // existence 直接校验（合并重映射后的新 id）：
    // live 序 = k0,k2,k3,k4,k6,k7,k8,k9 → k0=0,k2=1,k4=3,k6=4,k8=6
    let snap = post.snapshot();
    let num_fid = snap.field_id("num").unwrap();
    for seg in snap.segments() {
        let ex = seg.field_exists_docs(num_fid).unwrap();
        let docs: Vec<u32> = ex.iter().collect();
        assert_eq!(docs, vec![0, 1, 3, 4, 6], "存在性列随合并重建（新 id）");
        let ff = seg.fastfield(num_fid).unwrap();
        assert_eq!(ff.get(0).unwrap(), FFValue::U64(0)); // k0 = 0*100
        assert_eq!(ff.get(1).unwrap(), FFValue::U64(200)); // k2 = 2*100
        assert_eq!(ff.get(3).unwrap(), FFValue::U64(400)); // k4
        assert_eq!(ff.get(4).unwrap(), FFValue::U64(600)); // k6
        assert_eq!(ff.get(6).unwrap(), FFValue::U64(800)); // k8
                                                           // 未设置 doc（k3=2, k7=5, k9=7）= 稠密零值
        for d in [2u32, 5, 7] {
            assert_eq!(ff.get(d).unwrap(), FFValue::U64(0), "unset doc {d}");
        }
    }
}

#[test]
fn test_delete_after_merge_tick_semantics() {
    let mut bd = Builder::new();
    for i in 0..10 {
        bd.add_doc(i);
    }
    bd.w.commit().unwrap();
    drop(bd.b);

    // 合并
    bd.w.consolidate(&DocsPolicy { below_docs: 100 }).unwrap();
    // 合并后的段仍按 tick 遮蔽新删除查询
    let mut b2 = bd.w.get_batch();
    b2.remove("pk", b"k6");
    bd.w.commit().unwrap();
    drop(b2);

    let r = bd.w.open_reader().unwrap();
    assert_eq!(
        search_pks(
            &r,
            &Query::Term {
                field: "pk".into(),
                term: b"k6".to_vec(),
                boost: 1.0,
            }
        ),
        Vec::<String>::new(),
        "合并段上的删除查询生效"
    );
    assert_eq!(
        search_pks(
            &r,
            &Query::Term {
                field: "pk".into(),
                term: b"k7".to_vec(),
                boost: 1.0,
            }
        ),
        vec!["k7".to_string()]
    );
}

#[test]
fn test_tier_policy_consolidate() {
    let mut bd = Builder::new();
    for i in 0..10 {
        bd.add_doc(i);
    }
    bd.w.commit().unwrap();
    drop(bd.b);
    // tier：两个 5-doc 段 → 同层合并
    let gen =
        bd.w.consolidate(&TierPolicy {
            segments_per_merge: 2,
        })
        .unwrap()
        .expect("tier merge");
    assert!(gen > 0);
    let r = bd.w.open_reader().unwrap();
    assert_eq!(r.snapshot().segments().len(), 1);
    assert_eq!(doc_state(&r).len(), 10);
}

#[test]
fn test_io_stability_multi_round() {
    use scrutari::directory::FsDirectory;
    let tmp = tempfile::TempDir::new().unwrap();
    let w = IndexWriter::open(
        Box::new(FsDirectory::new(tmp.path()).unwrap()),
        IndexOptions {
            segment_docs_max: 4,
            verify_checksums: false,
            auto_merge: None,
        },
    )
    .unwrap();
    w.declare_field("pk", FieldFeatures::text()).unwrap();
    w.declare_field("body", FieldFeatures::text()).unwrap();

    // 12 轮写删合压：每轮校验无文件泄漏 + 段数收敛
    for round in 0..12u32 {
        let mut b = w.get_batch();
        for j in 0..3u32 {
            let pk = format!("r{round}_d{j}");
            b.start_doc();
            b.add_tokens("pk", &analyze(&pk)).unwrap();
            b.add_tokens("body", &analyze("fox dog cat")).unwrap();
            b.end_doc();
        }
        if round > 0 {
            b.remove("pk", format!("r{}_d0", round - 1).as_bytes());
        }
        w.commit().unwrap();
        drop(b);
        // round 0 仅 1 段 → None（合法）；≥ round 1 必有合并
        if round > 0 {
            w.consolidate(&DocsPolicy { below_docs: 1000 })
                .unwrap()
                .expect("merge every round after the first");
        }

        // IO 稳定性：目录文件 ⊆ 当前 meta 引用 ∪ *.meta.json ∪ index_meta.json
        // （活跃 reader 已全部 drop → 引用释放；旧段/旧 mask 文件必须被清理）
        let meta = w.index_meta();
        let mut allowed: std::collections::HashSet<String> = std::collections::HashSet::new();
        allowed.insert("index_meta.json".to_string());
        for seg in &meta.segments {
            for f in &seg.files {
                allowed.insert(f.clone());
            }
            allowed.insert(format!("{}.meta.json", seg.name));
        }
        let mut leaked = Vec::new();
        for entry in std::fs::read_dir(tmp.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if !allowed.contains(&name) {
                leaked.push(name);
            }
        }
        assert!(leaked.is_empty(), "round {round}: 泄漏文件 {leaked:?}");
        assert!(
            meta.segments.len() <= 2,
            "多轮合并后段数应收敛（round {round}: {}）",
            meta.segments.len()
        );
    }

    // 终态校验：全部 12 轮文档状态正确（pk 无 stored → 经 pk term 反查）
    let r = w.open_reader().unwrap();
    let snap = r.snapshot();
    let pk_fid = snap.field_id("pk").unwrap();
    let mut live_pks = std::collections::BTreeSet::new();
    for seg in snap.segments() {
        let mut it = seg.terms_iter(pk_fid).unwrap();
        while let Some(e) = it.next_entry().unwrap() {
            let mut pit = seg.postings(pk_fid, &e.meta).unwrap();
            while let Some((doc, _)) = pit.advance() {
                let masked = seg.docs_mask().map(|m| m.contains(doc)).unwrap_or(false);
                if !masked {
                    live_pks.insert(String::from_utf8_lossy(&e.term).into_owned());
                }
            }
        }
    }
    // r{round}_d0 已删（round 1..11 各删上一轮的 d0），d1/d2 全部存活
    assert_eq!(live_pks.len(), 12 * 3 - 11, "终态 live doc 数");
    for round in 0..12u32 {
        for j in 1..3u32 {
            assert!(live_pks.contains(&format!("r{round}_d{j}")));
        }
        if round > 0 {
            assert!(!live_pks.contains(&format!("r{}_d0", round - 1)));
        }
    }
}

#[test]
fn test_auto_merge_policy_on_commit() {
    use scrutari::directory::FsDirectory;
    use scrutari::index::merge::AutoMergePolicy;
    let tmp = tempfile::TempDir::new().unwrap();
    let w = IndexWriter::open(
        Box::new(FsDirectory::new(tmp.path()).unwrap()),
        IndexOptions {
            segment_docs_max: 2,
            verify_checksums: false,
            auto_merge: Some(AutoMergePolicy {
                max_segments: 3,
                max_merge_segments: 4,
                max_merge_docs: 1000,
                background: false,
            }),
        },
    )
    .unwrap();
    w.declare_field("pk", FieldFeatures::text()).unwrap();
    let mut b = w.get_batch();
    for i in 0..20u32 {
        let pk = format!("d{i}");
        b.start_doc();
        b.add_tokens("pk", &analyze(&pk)).unwrap();
        b.end_doc();
    }
    w.commit().unwrap();
    drop(b);
    let meta = w.index_meta();
    assert!(
        meta.segments.len() <= 3,
        "commit 尾部自动合并后段数应压到阈值内：{}",
        meta.segments.len()
    );
    let r = w.open_reader().unwrap();
    assert_eq!(r.snapshot().live_doc_count(), 20);
}

#[test]
fn test_auto_merge_background_on_commit() {
    use scrutari::directory::FsDirectory;
    use scrutari::index::merge::AutoMergePolicy;
    let tmp = tempfile::TempDir::new().unwrap();
    let w = IndexWriter::open(
        Box::new(FsDirectory::new(tmp.path()).unwrap()),
        IndexOptions {
            segment_docs_max: 2,
            verify_checksums: false,
            auto_merge: Some(AutoMergePolicy {
                max_segments: 3,
                max_merge_segments: 4,
                max_merge_docs: 1000,
                background: true,
            }),
        },
    )
    .unwrap();
    w.declare_field("pk", FieldFeatures::text()).unwrap();
    let mut b = w.get_batch();
    for i in 0..20u32 {
        let pk = format!("d{i}");
        b.start_doc();
        b.add_tokens("pk", &analyze(&pk)).unwrap();
        b.end_doc();
    }
    w.commit().unwrap();
    drop(b);
    // 后台合并完成（同步点）后段数应压回阈值内，数据不丢
    w.wait_background_merge();
    let meta = w.index_meta();
    assert!(
        meta.segments.len() <= 3,
        "后台自动合并后段数应压到阈值内：{}",
        meta.segments.len()
    );
    let r = w.open_reader().unwrap();
    assert_eq!(r.snapshot().live_doc_count(), 20);
}
