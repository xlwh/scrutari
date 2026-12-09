//! 基础：schema → 写入 → term/布尔搜索 → stored/value 回读。
//!
//! 运行：`cargo run -p scrutari-easy --example 01_basic`
use scrutari::search::{Query, SearchOptions};
use scrutari_easy::{Document, EasyIndex, SchemaBuilder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = Box::new(scrutari::directory::MemoryDirectory::new());
    let schema = SchemaBuilder::new().keyword("pk")?.text("title")?.build();
    let index = EasyIndex::open(dir, schema, Default::default())?;

    {
        let mut w = index.writer();
        for (pk, title) in [
            ("k1", "the quick brown fox"),
            ("k2", "the lazy dog sleeps"),
            ("k3", "foxes in the box"),
        ] {
            w.add_document(&Document::new().text("pk", pk).text("title", title))?;
        }
        w.commit()?;
    }

    let s = index.searcher()?;
    let hits = s.search(
        &Query::Term {
            field: "title".into(),
            term: b"fox".to_vec(),
            boost: 1.0,
        },
        &SearchOptions::default(),
    )?;
    println!("fox hits = {}", hits.len());
    for h in &hits {
        for (name, v) in s.stored(h)? {
            println!("  {name} = {v:?}");
        }
    }

    // 布尔：fox OR dog，top-2，WAND 开启（结果与关闭一致）
    let or = Query::Or(vec![
        Query::Term {
            field: "title".into(),
            term: b"fox".to_vec(),
            boost: 1.0,
        },
        Query::Term {
            field: "title".into(),
            term: b"dog".to_vec(),
            boost: 1.0,
        },
    ]);
    let hits = s.search(
        &or,
        &SearchOptions {
            top_k: 2,
            scorer: scrutari::search::ScorerKind::Bm25,
            use_wand: true,
        },
    )?;
    println!("fox|dog top-2 = {} hits", hits.len());
    Ok(())
}
