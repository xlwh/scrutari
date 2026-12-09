//! 嵌套查询：父/子文档通过 join key（keyword 字段）关联，同段 join。
use scrutari::search::{Query, SearchOptions};
use scrutari_easy::{Document, EasyIndex, SchemaBuilder};

fn term(field: &str, t: &str) -> Query {
    Query::Term {
        field: field.into(),
        term: t.as_bytes().to_vec(),
        boost: 1.0,
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = Box::new(scrutari::directory::MemoryDirectory::new());
    let schema = SchemaBuilder::new()
        .keyword("pk")?
        .keyword("kind")?
        .keyword("gid")?
        .text("body")?
        .build();
    let index = EasyIndex::open(dir, schema, Default::default())?;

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
            };
        add(&mut w, "order1", "parent", "g1", "订单 A")?;
        add(&mut w, "order2", "parent", "g2", "订单 B")?;
        // 子文档与父同段（nested join 语义）
        add(&mut w, "item1", "child", "g1", "red fox plush")?;
        add(&mut w, "item2", "child", "g2", "blue cat mug")?;
        w.commit()?;
    }

    let s = index.searcher()?;
    // 有「red fox」子项的父订单
    let q = Query::ByNestedFilter {
        key_field: "gid".into(),
        group: Box::new(term("kind", "parent")),
        nested: Box::new(term("body", "fox")),
    };
    let hits = s.search(&q, &SearchOptions::default())?;
    println!("parents with fox child = {}", hits.len());
    for h in &hits {
        for (name, v) in s.stored(h)? {
            if name == "pk" {
                println!("  pk = {v:?}");
            }
        }
    }
    Ok(())
}
