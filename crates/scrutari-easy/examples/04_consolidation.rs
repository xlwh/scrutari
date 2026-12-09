//! 删除/替换 + 合并治理（MergePolicy）+ 快照 MVCC 隔离。
use scrutari::index::merge::DocsPolicy;
use scrutari::search::{Query, SearchOptions};
use scrutari_easy::{Document, EasyIndex, SchemaBuilder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let dir = Box::new(scrutari::directory::FsDirectory::new(tmp.path())?);
    let schema = SchemaBuilder::new().keyword("pk")?.text("title")?.build();
    let index = EasyIndex::open(dir, schema, scrutari::index::IndexOptions::default())?;

    {
        let mut w = index.writer();
        for i in 0..200 {
            w.add_document(
                &Document::new()
                    .text("pk", format!("k{i}"))
                    .text("title", format!("document number {i} about foxes")),
            )?;
        }
        w.commit()?;
    }
    // 旧快照（不受后续写/合并影响）
    let old = index.searcher()?;
    let old_count = old.live_doc_count();

    {
        let mut w = index.writer();
        w.remove("pk", "k5")?; // 删除
        w.replace(
            "pk",
            "k6",
            &Document::new() // 替换
                .text("pk", "k6")
                .text("title", "k6 replaced title"),
        )?;
        w.commit()?;
    }
    // 多轮小段 → 合并
    for r in 0..3 {
        let mut w = index.writer();
        for j in 0..50 {
            w.add_document(
                &Document::new()
                    .text("pk", format!("r{r}_{j}"))
                    .text("title", "batch foxes"),
            )?;
        }
        w.commit()?;
        index.consolidate(&DocsPolicy { below_docs: 1000 })?;
    }

    let s = index.searcher()?;
    println!(
        "old snapshot docs = {old_count}, now = {}",
        s.live_doc_count()
    );
    let hits = s.search(
        &Query::Term {
            field: "title".into(),
            term: b"foxes".to_vec(),
            boost: 1.0,
        },
        &SearchOptions::default(),
    )?;
    println!("foxes hits = {}", hits.len());
    let ins = s.inspect();
    println!("segments after consolidation = {}", ins.segments.len());
    Ok(())
}
