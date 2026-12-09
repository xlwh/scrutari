//! M2 集成测试：随机语料（proptest）写→读 roundtrip、多块 skip seek 一致性、reopen。

use proptest::prelude::*;
use scrutari::analysis::Token;
use scrutari::directory::{Directory, FsDirectory, MemoryDirectory};
use scrutari::formats::meta::SegmentMeta;
use scrutari::index::segment_reader::SegmentReader;
use scrutari::index::segment_writer::SegmentWriter;
use scrutari::index::FieldFeatures;
use std::collections::HashMap;
use tempfile::TempDir;

/// 单 doc 的 token 生成物（测试参照）。
#[derive(Debug, Clone)]
struct DocSpec {
    /// (term, position, (start,end)) 列表。
    tokens: Vec<(Vec<u8>, u32, (u32, u32))>,
}

/// 期望 postings：term → [(doc, freq, positions, offsets)]。
type Expected = HashMap<Vec<u8>, Vec<(u32, u32, Vec<u32>, Vec<(u32, u32)>)>>;

fn build_expected(docs: &[DocSpec]) -> Expected {
    let mut map: Expected = HashMap::new();
    for (doc, d) in docs.iter().enumerate() {
        for (term, pos, off) in &d.tokens {
            let e = map.entry(term.clone()).or_default();
            if e.last().map(|x| x.0) != Some(doc as u32) {
                e.push((doc as u32, 0, Vec::new(), Vec::new()));
            }
            let last = e.last_mut().unwrap();
            last.1 += 1;
            last.2.push(*pos);
            last.3.push(*off);
        }
    }
    map
}

fn write_segment(dir: &dyn Directory, docs: &[DocSpec], seg: &str) -> SegmentMeta {
    let mut w = SegmentWriter::new(seg);
    let f = w
        .field_or_register(
            "body",
            FieldFeatures {
                freq: true,
                pos: true,
                offsets: true,
                norms: true,

                values: None,
            },
        )
        .unwrap();
    for (i, d) in docs.iter().enumerate() {
        w.start_doc();
        let tokens: Vec<Token> = d
            .tokens
            .iter()
            .map(|(term, pos, (s, e))| Token {
                term: term.clone(),
                position: *pos,
                start: *s,
                end: *e,
                inc: 1,
            })
            .collect();
        w.add_tokens(f, &tokens);
        w.set_norm(f, (i % 251) as u8).unwrap();
        w.add_stored(f as u16, &format!("stored-{i}").into_bytes());
        w.end_doc();
    }
    w.finish(dir).unwrap()
}

fn verify_reader(r: &mut SegmentReader, expected: &Expected) {
    let fid = r.field_id("body").unwrap();
    // 全部 term 精确断言
    let mut it = r.terms_iter(fid).unwrap();
    let mut seen = 0usize;
    while let Some(e) = it.next_entry().unwrap() {
        let exp = expected
            .get(&e.term)
            .unwrap_or_else(|| panic!("unexpected term {:?}", e.term));
        assert_eq!(
            e.meta.docs_count as usize,
            exp.len(),
            "docs_count for {:?}",
            e.term
        );
        let freq_sum: u32 = exp.iter().map(|x| x.1).sum();
        assert_eq!(
            e.meta.freq_sum, freq_sum as u64,
            "freq_sum for {:?}",
            e.term
        );

        let mut p = r.postings(fid, &e.meta).unwrap();
        for (doc, freq, positions, offsets) in exp {
            let (d, fq) = p.advance().unwrap_or_else(|| panic!("missing doc {doc}"));
            assert_eq!((d, fq), (*doc, *freq), "postings for {:?}", e.term);
            assert_eq!(p.positions().unwrap(), positions.as_slice());
            assert_eq!(p.offsets().unwrap(), offsets.as_slice());
        }
        assert!(p.advance().is_none(), "extra docs for {:?}", e.term);
        seen += 1;
    }
    assert_eq!(seen, expected.len(), "term count mismatch");
}

fn prop_roundtrip(docs: &[DocSpec]) {
    let dir = MemoryDirectory::new();
    let meta = write_segment(&dir, docs, "seg");
    assert_eq!(meta.doc_count as usize, docs.len());
    let expected = build_expected(docs);

    // MemoryDirectory reopen + 验证
    let mut r = SegmentReader::open(&dir, meta.clone(), true).unwrap();
    verify_reader(&mut r, &expected);
    // norms / stored
    let fid = r.field_id("body").unwrap();
    for (i, _) in docs.iter().enumerate() {
        assert_eq!(r.norm(fid, i as u32).unwrap(), Some((i % 251) as u8));
        let sd = r.stored(i as u32).unwrap().unwrap();
        assert_eq!(
            sd.get(fid as u16).unwrap(),
            format!("stored-{i}").as_bytes()
        );
    }
    drop(r);

    // FsDirectory reopen 一致性
    let tmp = TempDir::new().unwrap();
    let fs = FsDirectory::new(tmp.path()).unwrap();
    let meta2 = write_segment(&fs, docs, "seg");
    let mut r2 = SegmentReader::open(&fs, meta2, true).unwrap();
    verify_reader(&mut r2, &expected);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn prop_segment_roundtrip(
        ndocs in 1usize..40,
        seed in any::<u64>(),
    ) {
        // 用确定性 PRNG 从 seed 生成小字母表词表（强制 term 重叠）
        let mut state = seed;
        let mut next = move || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 33) as u32
        };
        let mut docs = Vec::with_capacity(ndocs);
        for i in 0..ndocs {
            let mut tokens = Vec::new();
            let nterms = (next() as usize) % 8;
            for _ in 0..nterms {
                let len = 1 + (next() as usize) % 4;
                let mut term = Vec::with_capacity(len);
                for _ in 0..len {
                    term.push(b'a' + (next() % 5) as u8);
                }
                let pos = next() % 64;
                let s = next() % 128;
                let e = s + 1 + next() % 32;
                tokens.push((term, pos, (s, e)));
            }
            if i % 3 == 0 && !tokens.is_empty() {
                // 同 doc 重复词（freq > 1）
                tokens.push(tokens[0].clone());
            }
            docs.push(DocSpec { tokens });
        }
        prop_segment_roundtrip_impl(docs);
    }
}

// proptest 宏要求测试函数为 prop_*；辅助转发
fn prop_segment_roundtrip_impl(docs: Vec<DocSpec>) {
    prop_roundtrip(&docs);
}

#[test]
fn test_multi_block_skip_seek() {
    // 400 docs：密集词（每 doc）+ 稀疏词（每 7 个 doc）→ 多块 + skip 数组
    let mut docs = Vec::new();
    for i in 0..400 {
        let mut tokens = vec![(
            b"common".to_vec(),
            (i % 13) as u32,
            (i as u32 * 3, i as u32 * 3 + 6),
        )];
        if i % 7 == 0 {
            tokens.push((b"sparse".to_vec(), 1, (10, 16)));
        }
        docs.push(DocSpec { tokens });
    }
    let dir = MemoryDirectory::new();
    let meta = write_segment(&dir, &docs, "mb");
    let r = SegmentReader::open(&dir, meta, true).unwrap();
    let fid = r.field_id("body").unwrap();

    for term in [b"common".as_slice(), b"sparse".as_slice()] {
        let tm = r.term_info(fid, term).unwrap().unwrap();
        let mut seq = r.postings(fid, &tm).unwrap();
        // 顺序全扫收集
        let mut all = Vec::new();
        while let Some((d, f)) = seq.advance() {
            let pos = seq.positions().unwrap().to_vec();
            let off = seq.offsets().unwrap().to_vec();
            all.push((d, f, pos, off));
        }
        // seek(target) 必须等于顺序扫首个 ≥ target
        for target in [
            0u32, 1, 5, 6, 7, 127, 128, 129, 130, 255, 256, 257, 300, 399, 400,
        ] {
            let mut it = r.postings(fid, &tm).unwrap();
            let got = it.seek(target).unwrap();
            let want = all.iter().find(|(d, ..)| *d >= target);
            assert_eq!(
                got.map(|(d, _)| d),
                want.map(|(d, ..)| *d),
                "seek({target}) doc for {term:?}"
            );
            if let (Some(_), Some(w)) = (got, want) {
                assert_eq!(
                    it.positions().unwrap(),
                    w.2.as_slice(),
                    "seek({target}) positions"
                );
                assert_eq!(
                    it.offsets().unwrap(),
                    w.3.as_slice(),
                    "seek({target}) offsets"
                );
            }
        }
    }
}

#[test]
fn test_reopen_fs_directory_consistency() {
    let tmp = TempDir::new().unwrap();
    let fs = FsDirectory::new(tmp.path()).unwrap();
    let docs = vec![
        DocSpec {
            tokens: vec![
                (b"alpha".to_vec(), 0, (0, 5)),
                (b"beta".to_vec(), 1, (6, 10)),
            ],
        },
        DocSpec {
            tokens: vec![(b"alpha".to_vec(), 0, (0, 5))],
        },
    ];
    let meta = write_segment(&fs, &docs, "persist");
    let expected = build_expected(&docs);
    let mut r = SegmentReader::open(&fs, meta, true).unwrap();
    verify_reader(&mut r, &expected);
    assert_eq!(r.doc_count(), 2);
    // 目录文件齐全
    for f in [
        "persist.doc",
        "persist.pos",
        "persist.pay",
        "persist.trm",
        "persist.fst",
        "persist.n0",
        "persist.sf",
    ] {
        assert!(fs.exists(std::path::Path::new(f)).unwrap(), "missing {f}");
    }
}
