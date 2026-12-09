//! 数值字段：Number/Double/Boolean、范围查询（自动 ff 快路径）、存在性。
use scrutari::common::zv::encode_zvlong_be;
use scrutari::search::{Query, SearchOptions};
use scrutari_easy::{Document, EasyIndex, FieldType, SchemaBuilder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = Box::new(scrutari::directory::MemoryDirectory::new());
    let schema = SchemaBuilder::new()
        .keyword("pk")?
        .field("num", FieldType::Number)?
        .field("price", FieldType::Double)?
        .field("ok", FieldType::Boolean)?
        .build();
    let index = EasyIndex::open(dir, schema, Default::default())?;

    {
        let mut w = index.writer();
        for i in 0..1000i64 {
            w.add_document(
                &Document::new()
                    .text("pk", format!("k{i}"))
                    .number("num", i * 7)
                    .double("price", i as f64 * 1.5)
                    .boolean("ok", i % 2 == 0),
            )?;
        }
        w.commit()?;
    }

    let s = index.searcher()?;
    // 范围查询：zvlong 字节界（[70, 140)）——有 fastfield 自动走快路径
    let hits = s.search(
        &Query::Range {
            field: "num".into(),
            low: Some(encode_zvlong_be(70).to_vec()),
            high: Some(encode_zvlong_be(140).to_vec()),
            include_low: true,
            include_high: false,
        },
        &SearchOptions::default(),
    )?;
    println!("num in [70,140): {} hits", hits.len());
    for h in &hits {
        if let Some(v) = s.value(h, "num")? {
            println!("  num = {v:?}");
        }
    }

    // 浮点范围
    let hits = s.search(
        &Query::GranularRange {
            field: "price".into(),
            low: Some(100.0),
            high: Some(150.0),
            include_low: true,
            include_high: true,
        },
        &SearchOptions::default(),
    )?;
    println!("price in [100,150]: {} hits", hits.len());

    // 存在性（FieldExists）+ 快照统计
    let hits = s.search(
        &Query::FieldExists {
            field: "num".into(),
        },
        &SearchOptions {
            top_k: 5,
            scorer: scrutari::search::scorer::ScorerKind::Bm25,
            use_wand: false,
        },
    )?;
    println!("field_exists top-5 = {}", hits.len());
    let ins = s.inspect();
    for seg in &ins.segments {
        println!(
            "segment {}: {} docs ({} bytes)",
            seg.name, seg.live_doc_count, seg.byte_size
        );
    }
    Ok(())
}
