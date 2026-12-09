//! M3 集成测试：IndexWriter 并发写入、MVCC 快照、删除/替换、回滚、崩溃恢复。
//!
//! 事务语义（对齐 iresearch RAII Transaction）：batch 存活到 commit 之后；
//! 在 commit 前 drop 即回滚其全部未提交文档。

use scrutari::analysis::standard::{StandardOptions, StandardStream};
use scrutari::analysis::{Token, TokenStream};
use scrutari::directory::{FsDirectory, MemoryDirectory};
use scrutari::index::{FieldFeatures, IndexOptions, IndexReader, IndexWriter, WriterBatch};
use std::sync::Arc;
use tempfile::TempDir;

/// 用 standard 分析器产生 token。
fn analyze(text: &str) -> Vec<Token> {
    let mut s = StandardStream::new(StandardOptions::default());
    assert!(s.reset(text.as_bytes()));
    std::iter::from_fn(|| s.next().cloned()).collect()
}

struct Doc<'a> {
    pk: &'a str,
    body: &'a str,
    norm: u8,
}

fn write_doc(batch: &mut WriterBatch, doc: &Doc) {
    batch.start_doc();
    batch.add_tokens("pk", &analyze(doc.pk)).unwrap();
    batch.add_tokens("body", &analyze(doc.body)).unwrap();
    batch.set_norm("body", doc.norm).unwrap();
    batch.add_stored("body", doc.body.as_bytes()).unwrap();
    batch.end_doc();
}

fn declare_fields(w: &IndexWriter) {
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
}

fn count_term_live(reader: &IndexReader, field: &str, term: &str) -> usize {
    let snap = reader.snapshot();
    let fid = snap.field_id(field).expect("field");
    let mut n = 0usize;
    for seg in snap.segments() {
        if let Some(tm) = seg.term_info(fid, term.as_bytes()).unwrap() {
            let mut it = seg.postings(fid, &tm).unwrap();
            while let Some((doc, _)) = it.advance() {
                let masked = seg.docs_mask().map(|m| m.contains(doc)).unwrap_or(false);
                if !masked {
                    n += 1;
                }
            }
        }
    }
    n
}

#[test]
fn test_basic_commit_and_reload() {
    let tmp = TempDir::new().unwrap();
    let dir = Box::new(FsDirectory::new(tmp.path()).unwrap());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    declare_fields(&w);

    let mut b = w.get_batch();
    write_doc(
        &mut b,
        &Doc {
            pk: "k1",
            body: "red fox",
            norm: 100,
        },
    );
    write_doc(
        &mut b,
        &Doc {
            pk: "k2",
            body: "blue fox",
            norm: 120,
        },
    );
    let g1 = w.commit().unwrap();
    drop(b);
    assert_eq!(g1, 1);

    let r = w.open_reader().unwrap();
    assert_eq!(r.snapshot().live_doc_count(), 2);
    assert_eq!(count_term_live(&r, "body", "fox"), 2);
    assert_eq!(r.generation(), 1);

    // 第二轮提交
    let mut b = w.get_batch();
    write_doc(
        &mut b,
        &Doc {
            pk: "k3",
            body: "red car",
            norm: 90,
        },
    );
    w.commit().unwrap();
    drop(b);
    r.reload().unwrap();
    assert_eq!(r.snapshot().live_doc_count(), 3);
    assert_eq!(r.generation(), 2);
}

#[test]
fn test_concurrent_batches_no_lost_updates() {
    let dir = Box::new(MemoryDirectory::new());
    let w = Arc::new(IndexWriter::open(dir, IndexOptions::default()).unwrap());
    declare_fields(&w);

    const THREADS: usize = 4;
    const DOCS: usize = 50;
    let batches: Vec<WriterBatch> = std::thread::scope(|s| {
        let mut out = Vec::new();
        for t in 0..THREADS {
            let w = Arc::clone(&w);
            out.push(s.spawn(move || {
                // declare_field 幂等：各线程可独立声明并取得相同 id
                declare_fields(&w);
                let mut b = w.get_batch();
                for i in 0..DOCS {
                    let body = format!("thread{t} doc{i} shared");
                    write_doc(
                        &mut b,
                        &Doc {
                            pk: &format!("t{t}-i{i}"),
                            body: &body,
                            norm: 50,
                        },
                    );
                }
                b // batch 随句柄返回，存活到 commit 之后
            }));
        }
        out.into_iter().map(|h| h.join().unwrap()).collect()
    });
    w.commit().unwrap();
    drop(batches);

    let r = w.open_reader().unwrap();
    let snap = r.snapshot();
    assert_eq!(
        snap.live_doc_count(),
        (THREADS * DOCS) as u32,
        "no lost updates"
    );
    for t in 0..THREADS {
        assert_eq!(count_term_live(&r, "body", &format!("thread{t}")), DOCS);
    }
    assert_eq!(count_term_live(&r, "body", "shared"), THREADS * DOCS);
}

#[test]
fn test_mvcc_snapshot_isolation() {
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    declare_fields(&w);

    let mut b = w.get_batch();
    write_doc(
        &mut b,
        &Doc {
            pk: "old",
            body: "before commit",
            norm: 1,
        },
    );
    w.commit().unwrap();
    drop(b);

    let r = w.open_reader().unwrap();
    let stale = r.snapshot();
    assert_eq!(stale.live_doc_count(), 1);

    // 提交新文档 → 旧快照不变，reload 后可见
    let mut b = w.get_batch();
    write_doc(
        &mut b,
        &Doc {
            pk: "new",
            body: "after commit",
            norm: 1,
        },
    );
    w.commit().unwrap();
    drop(b);

    assert_eq!(stale.live_doc_count(), 1, "stale snapshot unchanged");
    assert_eq!(r.snapshot().live_doc_count(), 1, "未 reload 不变");
    r.reload().unwrap();
    assert_eq!(r.snapshot().live_doc_count(), 2);
}

#[test]
fn test_delete_by_term_and_mask() {
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    declare_fields(&w);

    let mut b = w.get_batch();
    for (pk, body) in [
        ("k1", "alpha doc"),
        ("k2", "beta doc"),
        ("k3", "alpha again"),
    ] {
        write_doc(&mut b, &Doc { pk, body, norm: 10 });
    }
    w.commit().unwrap();
    drop(b);
    let r = w.open_reader().unwrap();
    assert_eq!(r.snapshot().live_doc_count(), 3);
    assert_eq!(count_term_live(&r, "body", "alpha"), 2);

    // 删除 pk=k1
    let mut b = w.get_batch();
    b.remove("pk", b"k1");
    w.commit().unwrap();
    drop(b);
    r.reload().unwrap();
    assert_eq!(r.snapshot().live_doc_count(), 2, "k1 masked");
    assert_eq!(count_term_live(&r, "body", "alpha"), 1);

    // 再删 k3 → alpha 全部消失
    let mut b = w.get_batch();
    b.remove("pk", b"k3");
    w.commit().unwrap();
    drop(b);
    r.reload().unwrap();
    assert_eq!(r.snapshot().live_doc_count(), 1);
    assert_eq!(count_term_live(&r, "body", "alpha"), 0);
}

#[test]
fn test_replace_semantics() {
    // iresearch replace：先发谓词，再写新版本；新版本 tick 更晚不被遮蔽
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    declare_fields(&w);

    let mut b = w.get_batch();
    write_doc(
        &mut b,
        &Doc {
            pk: "k1",
            body: "version one",
            norm: 1,
        },
    );
    w.commit().unwrap();
    drop(b);

    // replace k1：remove(pk=k1) → 写新 doc（同 pk，新 body）
    let mut b = w.get_batch();
    b.remove("pk", b"k1");
    write_doc(
        &mut b,
        &Doc {
            pk: "k1",
            body: "version two",
            norm: 2,
        },
    );
    w.commit().unwrap();
    drop(b);

    let r = w.open_reader().unwrap();
    assert_eq!(r.snapshot().live_doc_count(), 1, "旧版本被遮蔽，新版本存活");
    assert_eq!(count_term_live(&r, "body", "one"), 0);
    assert_eq!(count_term_live(&r, "body", "two"), 1);
    // stored 字段验证新版本内容
    let snap = r.snapshot();
    let fid = snap.field_id("body").unwrap();
    let mut found = String::new();
    for seg in snap.segments() {
        for doc in 0..seg.doc_count() {
            let masked = seg.docs_mask().map(|m| m.contains(doc)).unwrap_or(false);
            if masked {
                continue;
            }
            if let Some(sd) = seg.stored(doc).unwrap() {
                if let Some(v) = sd.get(fid as u16) {
                    found = String::from_utf8_lossy(v).into_owned();
                }
            }
        }
    }
    assert_eq!(found, "version two");
}

#[test]
fn test_rollback_discards_uncommitted() {
    let dir = Box::new(MemoryDirectory::new());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    declare_fields(&w);

    let mut b = w.get_batch();
    write_doc(
        &mut b,
        &Doc {
            pk: "kept",
            body: "will commit",
            norm: 1,
        },
    );
    w.commit().unwrap();
    drop(b);

    // 该 batch 将被回滚（commit 前 drop）
    let mut b = w.get_batch();
    write_doc(
        &mut b,
        &Doc {
            pk: "gone",
            body: "rolled back",
            norm: 1,
        },
    );
    drop(b); // rollback

    let mut b2 = w.get_batch();
    write_doc(
        &mut b2,
        &Doc {
            pk: "kept2",
            body: "second commit",
            norm: 1,
        },
    );
    w.commit().unwrap();
    drop(b2);

    let r = w.open_reader().unwrap();
    assert_eq!(r.snapshot().live_doc_count(), 2, "回滚文档未提交");
    assert_eq!(count_term_live(&r, "body", "rolled"), 0);
}

#[test]
fn test_crash_recovery_and_tick_clock() {
    let tmp = TempDir::new().unwrap();
    {
        let dir = Box::new(FsDirectory::new(tmp.path()).unwrap());
        let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
        declare_fields(&w);
        let mut b = w.get_batch();
        write_doc(
            &mut b,
            &Doc {
                pk: "a",
                body: "first gen",
                norm: 1,
            },
        );
        w.commit().unwrap();
        drop(b);
        // 模拟崩溃：writer 直接析构
    }
    // 重新打开：只信 index_meta
    let dir = Box::new(FsDirectory::new(tmp.path()).unwrap());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    let r = w.open_reader().unwrap();
    assert_eq!(r.snapshot().live_doc_count(), 1, "崩溃后恢复上一提交");
    assert_eq!(r.generation(), 1);

    // 新写入的 tick 必须 > 旧段全部 tick（删除语义成立）
    declare_fields(&w);
    let mut b = w.get_batch();
    b.remove("pk", b"a");
    write_doc(
        &mut b,
        &Doc {
            pk: "a",
            body: "second gen",
            norm: 2,
        },
    );
    w.commit().unwrap();
    drop(b);
    r.reload().unwrap();
    assert_eq!(r.snapshot().live_doc_count(), 1);
    assert_eq!(count_term_live(&r, "body", "second"), 1);
    assert_eq!(count_term_live(&r, "body", "first"), 0, "跨代删除生效");
}

#[test]
fn test_commit_during_active_writing() {
    // tick 边界：commit 时 active 写入不阻塞；所有文档最终全部可见
    let dir = Box::new(MemoryDirectory::new());
    let w = Arc::new(IndexWriter::open(dir, IndexOptions::default()).unwrap());
    declare_fields(&w);

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer_thread = {
        let w = Arc::clone(&w);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            declare_fields(&w);
            let mut b = w.get_batch();
            let mut i = 0u32;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let body = format!("continuous doc{i}");
                write_doc(
                    &mut b,
                    &Doc {
                        pk: &format!("c{i}"),
                        body: &body,
                        norm: 1,
                    },
                );
                i += 1;
            }
            (b, i) // batch 存活到最后一次 commit（drop 即回滚）
        })
    };
    // 主线程周期性 commit
    for _ in 0..5 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        w.commit().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let (batch, written) = writer_thread.join().unwrap();
    w.commit().unwrap();
    drop(batch);

    let r = w.open_reader().unwrap();
    assert_eq!(
        r.snapshot().live_doc_count(),
        written,
        "边界后的文档最终全部提交"
    );
}

// ---- M5a：fastfield 数值 doc values（D6） ----

use scrutari::formats::fastfield::{FFType, FFValue};

#[test]
fn test_fastfield_values_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let dir = Box::new(FsDirectory::new(tmp.path()).unwrap());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    declare_fields(&w);
    w.declare_field("num", FieldFeatures::value(FFType::U64))
        .unwrap();

    let mut b = w.get_batch();
    for i in 0..10u64 {
        b.start_doc();
        b.add_tokens("pk", &analyze(&format!("k{i}"))).unwrap();
        b.add_value("num", FFValue::U64(i * 1000)).unwrap();
        b.end_doc();
    }
    // 未设置数值的 doc（稠密语义 = 零值）
    b.start_doc();
    b.add_tokens("pk", &analyze("k_novalue")).unwrap();
    b.end_doc();
    w.commit().unwrap();

    let reader = w.open_reader().unwrap();
    let snap = reader.snapshot();
    let fid = snap.field_id("num").expect("num field");
    let mut checked = 0;
    for seg in snap.segments() {
        let ff = seg.fastfield(fid).expect("ff column present");
        assert_eq!(ff.ff_type(), FFType::U64);
        for doc in 0..seg.doc_count() {
            let masked = seg.docs_mask().map(|m| m.contains(doc)).unwrap_or(false);
            if masked {
                continue;
            }
            // 按写入顺序：前 10 个 doc 有值，最后一个未设置
            let expected = if doc < 10 {
                FFValue::U64(doc as u64 * 1000)
            } else {
                FFValue::U64(0)
            };
            assert_eq!(ff.get(doc).unwrap(), expected, "doc {doc}");
            checked += 1;
        }
    }
    assert_eq!(checked, 11);
}

#[test]
fn test_fastfield_type_mismatch_rejected() {
    let tmp = TempDir::new().unwrap();
    let dir = Box::new(FsDirectory::new(tmp.path()).unwrap());
    let w = IndexWriter::open(dir, IndexOptions::default()).unwrap();
    declare_fields(&w);
    w.declare_field("num", FieldFeatures::value(FFType::U64))
        .unwrap();
    // 无 values 特征的字段拒绝 add_value
    let mut b = w.get_batch();
    b.start_doc();
    b.add_tokens("pk", &analyze("k1")).unwrap();
    assert!(b.add_value("pk", FFValue::U64(1)).is_err());
    // 类型不匹配拒绝
    assert!(b.add_value("num", FFValue::U32(1)).is_err());
    b.end_doc();
    w.commit().unwrap();
}
