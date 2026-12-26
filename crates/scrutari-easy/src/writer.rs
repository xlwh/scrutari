//! EasyIndex：IndexWriter 的 schema 化封装（M6a）。
//!
//! 生命周期：`EasyIndex::open(dir, schema, options)` → `index.writer()` 取
//! `EasyWriter`（RAII 事务：commit 前 drop 即回滚本批）→ `commit()`。

use crate::document::{DocValue, Document};
use crate::schema::{AnalyzerKind, FieldType, Schema};
use scrutari::analysis::ngram::{NgramOptions, NgramStream};
use scrutari::analysis::raw::RawStream;
use scrutari::analysis::standard::StandardStream;
use scrutari::analysis::{Token, TokenStream};
use scrutari::common::zv::{encode_zvfloat32_be, encode_zvfloat_be, encode_zvlong_be};
use scrutari::error::{Result, ScrutariError};
use scrutari::formats::fastfield::FFValue;
use scrutari::index::{IndexOptions, IndexWriter, WriterBatch};

/// schema 化索引（高层 SDK 入口）。
#[derive(Debug)]
pub struct EasyIndex {
    writer: IndexWriter,
    schema: Schema,
}

/// 写事务（线程独占 batch；commit 前 drop = 回滚本批未提交文档）。
#[derive(Debug)]
pub struct EasyWriter<'a> {
    index: &'a EasyIndex,
    batch: WriterBatch,
}

impl EasyIndex {
    /// 打开（或创建）索引并声明 schema 字段（幂等；重启后特征一致性由
    /// 核心层校验）。
    pub fn open(
        dir: Box<dyn scrutari::directory::Directory>,
        schema: Schema,
        options: IndexOptions,
    ) -> Result<Self> {
        let writer = IndexWriter::open(dir, options)?;
        for f in schema.fields() {
            writer
                .declare_field(&f.name, f.kind.features())
                .map_err(|e| ScrutariError::InvalidArgument(format!("schema field: {e}")))?;
        }
        Ok(EasyIndex { writer, schema })
    }

    /// P13：以 mmap 目录打开（查询热路径推荐；fs 目录逐块 pread，mmap
    /// 零拷贝读）。写侧仍可用 `open` + `FsDirectory`。
    pub fn open_mmap(
        root: impl Into<std::path::PathBuf>,
        schema: Schema,
        options: IndexOptions,
    ) -> Result<Self> {
        let dir = scrutari::directory::MmapDirectory::new(root)?;
        Self::open(Box::new(dir), schema, options)
    }

    /// schema（只读）。
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// 最近提交的段统计（诊断用，透传核心）。
    pub fn index_meta(&self) -> scrutari::index::index_meta::IndexMeta {
        self.writer.index_meta()
    }

    /// 开启写事务。
    pub fn writer(&self) -> EasyWriter<'_> {
        EasyWriter {
            index: self,
            batch: self.writer.get_batch(),
        }
    }

    /// 打开只读视图（核心 reader 透传，供高级用法）。
    pub fn reader(&self) -> Result<scrutari::index::IndexReader> {
        self.writer.open_reader()
    }

    /// 打开高层搜索视图（M6b：search/stored/value/inspect）。
    pub fn searcher(&self) -> Result<crate::reader::EasyReader> {
        let reader = self.writer.open_reader()?;
        Ok(crate::reader::EasyReader::new(reader, self.schema.clone()))
    }

    /// P14：等待后台 auto-merge 完成（同步点；未启用后台策略立即返回）。
    pub fn wait_background_merge(&self) {
        self.writer.wait_background_merge();
    }

    /// 合并段（透传核心 consolidation；M5c）。
    pub fn consolidate(
        &self,
        policy: &dyn scrutari::index::merge::MergePolicy,
    ) -> Result<Option<u64>> {
        self.writer.consolidate(policy)
    }
}

impl EasyWriter<'_> {
    /// 按 schema 分派写入一个字段值。
    fn write_value(&mut self, name: &str, value: &DocValue) -> Result<()> {
        let Some(def) = self.index.schema.field(name) else {
            return Err(ScrutariError::InvalidArgument(format!(
                "field '{name}' not in schema"
            )));
        };
        match (&def.kind, value) {
            (FieldType::Text { analyzer, stored }, DocValue::Text(s)) => {
                let tokens = analyze(analyzer, s.as_bytes())?;
                self.batch.add_tokens(name, &tokens)?;
                if *stored {
                    self.batch.add_stored(name, s.as_bytes())?;
                }
            }
            (FieldType::Keyword, DocValue::Text(s)) => {
                let tokens = vec![Token {
                    term: s.as_bytes().to_vec(),
                    position: 0,
                    start: 0,
                    end: s.len() as u32,
                    inc: 1,
                }];
                self.batch.add_tokens(name, &tokens)?;
                self.batch.add_stored(name, s.as_bytes())?;
            }
            (FieldType::Number, DocValue::Int(v)) => {
                let tokens = vec![Token {
                    term: encode_zvlong_be(*v).to_vec(),
                    position: 0,
                    start: 0,
                    end: 8,
                    inc: 1,
                }];
                self.batch.add_tokens(name, &tokens)?;
                self.batch.add_value(name, FFValue::I64(*v))?;
            }
            (FieldType::Float, DocValue::Float(v)) => {
                let tokens = vec![Token {
                    term: encode_zvfloat32_be(*v).to_vec(),
                    position: 0,
                    start: 0,
                    end: 4,
                    inc: 1,
                }];
                self.batch.add_tokens(name, &tokens)?;
                self.batch.add_value(name, FFValue::F64(*v as f64))?;
            }
            (FieldType::Double, DocValue::Double(v)) => {
                let tokens = vec![Token {
                    term: encode_zvfloat_be(*v).to_vec(),
                    position: 0,
                    start: 0,
                    end: 8,
                    inc: 1,
                }];
                self.batch.add_tokens(name, &tokens)?;
                self.batch.add_value(name, FFValue::F64(*v))?;
            }
            (FieldType::Boolean, DocValue::Bool(v)) => {
                let tokens = vec![Token {
                    term: if *v { b"1".to_vec() } else { b"0".to_vec() },
                    position: 0,
                    start: 0,
                    end: 1,
                    inc: 1,
                }];
                self.batch.add_tokens(name, &tokens)?;
                self.batch.add_value(name, FFValue::Bool(*v))?;
            }
            (FieldType::StoredOnly, DocValue::Bytes(b)) => {
                self.batch.add_stored(name, b)?;
            }
            (kind, value) => {
                return Err(ScrutariError::InvalidArgument(format!(
                    "value type mismatch for field '{name}' ({kind:?} vs {value:?})"
                )));
            }
        }
        Ok(())
    }

    /// 写入一个文档（start/end 封装；空文档 = 空 doc）。
    pub fn add_document(&mut self, doc: &Document) -> Result<()> {
        self.batch.start_doc();
        for (name, value) in doc.values() {
            self.write_value(name, value)?;
        }
        self.batch.end_doc();
        Ok(())
    }

    /// 替换文档（iresearch replace 语义：先 remove 旧 pk，再写入新 doc；
    /// 同事务内 tick 保证新 doc 不被旧谓词遮蔽）。
    ///
    /// `pk_field` 必须为 Keyword 字段；`doc` 需包含该 pk 字段同值。
    pub fn replace(&mut self, pk_field: &str, pk_value: &str, doc: &Document) -> Result<()> {
        match self.index.schema.field(pk_field).map(|f| &f.kind) {
            Some(FieldType::Keyword) => {}
            _ => {
                return Err(ScrutariError::InvalidArgument(
                    "replace primary key field must be Keyword".into(),
                ));
            }
        }
        self.batch.remove(pk_field, pk_value.as_bytes());
        self.add_document(doc)
    }

    /// 发出删除谓词（按 pk Keyword 字段等值）。
    pub fn remove(&mut self, pk_field: &str, pk_value: &str) -> Result<()> {
        match self.index.schema.field(pk_field).map(|f| &f.kind) {
            Some(FieldType::Keyword) => {}
            _ => {
                return Err(ScrutariError::InvalidArgument(
                    "remove primary key field must be Keyword".into(),
                ));
            }
        }
        self.batch.remove(pk_field, pk_value.as_bytes());
        Ok(())
    }

    /// 提交（消耗事务；返回新 generation）。
    pub fn commit(self) -> Result<u64> {
        self.index.writer.commit()
    }
}

/// 按 AnalyzerKind 产生 token 序列。
fn analyze(kind: &AnalyzerKind, data: &[u8]) -> Result<Vec<Token>> {
    macro_rules! collect {
        ($stream:expr) => {{
            let mut s = $stream;
            if !s.reset(data) {
                return Err(ScrutariError::InvalidArgument(
                    "analyzer reset failed".into(),
                ));
            }
            std::iter::from_fn(|| s.next().cloned()).collect()
        }};
    }
    let tokens = match kind {
        AnalyzerKind::Standard => collect!(StandardStream::new(
            scrutari::analysis::standard::StandardOptions::default()
        )),
        AnalyzerKind::Raw => collect!(RawStream::new()),
        AnalyzerKind::Ngram { min, max } => collect!(NgramStream::new(NgramOptions {
            min_gram: *min,
            max_gram: *max,
            preserve_original: false,
            binary: false,
            start_marker: String::new(),
            end_marker: String::new(),
        })
        .map_err(|e| ScrutariError::InvalidArgument(format!("ngram: {e}")))?),
        #[cfg(feature = "chinese")]
        AnalyzerKind::Jieba => collect!(scrutari::analysis::jieba::JiebaStream::new()),
        #[cfg(not(feature = "chinese"))]
        AnalyzerKind::Jieba => {
            return Err(ScrutariError::Unsupported(
                "jieba analyzer requires the 'chinese' feature".into(),
            ));
        }
    };
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::SchemaBuilder;
    use scrutari::directory::MemoryDirectory;

    fn schema() -> Schema {
        SchemaBuilder::new()
            .keyword("pk")
            .unwrap()
            .text("title")
            .unwrap()
            .field("num", FieldType::Number)
            .unwrap()
            .field("flag", FieldType::Boolean)
            .unwrap()
            .field("extra", FieldType::StoredOnly)
            .unwrap()
            .build()
    }

    #[test]
    fn test_easy_write_and_commit() {
        let idx = EasyIndex::open(
            Box::new(MemoryDirectory::new()),
            schema(),
            IndexOptions::default(),
        )
        .unwrap();
        {
            let mut w = idx.writer();
            w.add_document(
                &Document::new()
                    .text("pk", "k1")
                    .text("title", "quick brown fox")
                    .number("num", 42)
                    .boolean("flag", true)
                    .stored("extra", b"meta"),
            )
            .unwrap();
            w.add_document(
                &Document::new()
                    .text("pk", "k2")
                    .text("title", "lazy dog")
                    .number("num", -7)
                    .boolean("flag", false),
            )
            .unwrap();
            w.commit().unwrap();
        }

        let r = idx.reader().unwrap();
        let snap = r.snapshot();
        assert_eq!(snap.live_doc_count(), 2);

        // term 查询：fox → k1；num 范围查询（zvlong 字节）→ k1(42)
        let q_fox = scrutari::search::Query::Term {
            field: "title".into(),
            term: b"fox".to_vec(),
            boost: 1.0,
        };
        let p = scrutari::search::prepare(&q_fox).unwrap();
        let hits = scrutari::search::search(&snap, &p, &scrutari::search::SearchOptions::default())
            .unwrap();
        assert_eq!(hits.len(), 1);
        let seg = &snap.segments()[hits[0].segment];
        let pk_fid = snap.field_id("pk").unwrap();
        let sd = seg.stored(hits[0].doc).unwrap().unwrap();
        assert_eq!(sd.get(pk_fid as u16).unwrap(), b"k1");

        // fastfield：num 值
        let num_fid = snap.field_id("num").unwrap();
        let ff = seg.fastfield(num_fid).unwrap();
        assert_eq!(ff.get(hits[0].doc).unwrap(), FFValue::I64(42));
        // bool fastfield
        let flag_fid = snap.field_id("flag").unwrap();
        let ffx = seg.fastfield(flag_fid).unwrap();
        assert_eq!(ffx.get(hits[0].doc).unwrap(), FFValue::Bool(true));
    }

    #[test]
    fn test_easy_replace_and_remove() {
        let idx = EasyIndex::open(
            Box::new(MemoryDirectory::new()),
            schema(),
            IndexOptions::default(),
        )
        .unwrap();
        {
            let mut w = idx.writer();
            w.add_document(&Document::new().text("pk", "k1").text("title", "old title"))
                .unwrap();
            w.commit().unwrap();
        }
        {
            // replace：同事务 remove+add
            let mut w = idx.writer();
            w.replace(
                "pk",
                "k1",
                &Document::new().text("pk", "k1").text("title", "new title"),
            )
            .unwrap();
            w.commit().unwrap();
        }
        let r = idx.reader().unwrap();
        let snap = r.snapshot();
        let q = scrutari::search::Query::Term {
            field: "title".into(),
            term: b"new".to_vec(),
            boost: 1.0,
        };
        let p = scrutari::search::prepare(&q).unwrap();
        let hits = scrutari::search::search(&snap, &p, &scrutari::search::SearchOptions::default())
            .unwrap();
        assert_eq!(hits.len(), 1, "replace 后旧 doc 被遮蔽");
        let q_old = scrutari::search::Query::Term {
            field: "title".into(),
            term: b"old".to_vec(),
            boost: 1.0,
        };
        let p_old = scrutari::search::prepare(&q_old).unwrap();
        let hits_old =
            scrutari::search::search(&snap, &p_old, &scrutari::search::SearchOptions::default())
                .unwrap();
        assert!(hits_old.is_empty(), "旧 title 不可见");

        // 非法：pk 字段非 Keyword
        let mut w = idx.writer();
        assert!(w.replace("title", "x", &Document::new()).is_err());
    }

    #[test]
    fn test_easy_value_type_mismatch_rejected() {
        let idx = EasyIndex::open(
            Box::new(MemoryDirectory::new()),
            schema(),
            IndexOptions::default(),
        )
        .unwrap();
        let mut w = idx.writer();
        w.batch.start_doc();
        // num（Number）给 bool 值 → 拒绝
        assert!(w.write_value("num", &DocValue::Bool(true)).is_err());
        // extra（StoredOnly）给 text 值 → 拒绝
        assert!(w.write_value("extra", &DocValue::Text("x".into())).is_err());
        // schema 外字段 → 拒绝
        assert!(w.write_value("nope", &DocValue::Text("x".into())).is_err());
        w.batch.end_doc();
    }

    /// 回归（M-compare 暴露）：含 freq=false 字段（Number/Boolean/
    /// StoredOnly）的索引，跨实例 reopen 不得因 declare_field 比对硬编码
    /// freq=true 而报 features mismatch。
    #[test]
    fn test_easy_reopen_with_value_fields() {
        let tmp = tempfile::tempdir().unwrap();
        {
            let idx = EasyIndex::open(
                Box::new(scrutari::directory::FsDirectory::new(tmp.path()).unwrap()),
                schema(),
                IndexOptions::default(),
            )
            .unwrap();
            let mut w = idx.writer();
            w.add_document(
                &Document::new()
                    .text("pk", "k1")
                    .text("title", "hello world")
                    .number("num", 7)
                    .boolean("flag", true)
                    .stored("extra", b"x"),
            )
            .unwrap();
            w.commit().unwrap();
            drop(idx);
        }
        // 跨实例 reopen（同 schema，含 freq=false 字段）必须成功
        let idx = EasyIndex::open(
            Box::new(scrutari::directory::FsDirectory::new(tmp.path()).unwrap()),
            schema(),
            IndexOptions::default(),
        )
        .unwrap();
        let r = idx.reader().unwrap();
        assert_eq!(r.snapshot().live_doc_count(), 1);
        // reopen 后可继续写入
        let mut w = idx.writer();
        w.add_document(
            &Document::new()
                .text("pk", "k2")
                .text("title", "second doc")
                .number("num", 8),
        )
        .unwrap();
        w.commit().unwrap();
        let r = idx.reader().unwrap();
        assert_eq!(r.snapshot().live_doc_count(), 2);
    }

    /// P13：`open_mmap` 便捷构造（写 fs → 读 mmap）往返。
    #[test]
    fn test_easy_open_mmap_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        {
            let idx = EasyIndex::open(
                Box::new(scrutari::directory::FsDirectory::new(tmp.path()).unwrap()),
                schema(),
                IndexOptions::default(),
            )
            .unwrap();
            let mut w = idx.writer();
            w.add_document(
                &Document::new()
                    .text("pk", "k1")
                    .text("title", "hello world"),
            )
            .unwrap();
            w.commit().unwrap();
        }
        let idx = EasyIndex::open_mmap(tmp.path(), schema(), IndexOptions::default()).unwrap();
        let s = idx.searcher().unwrap();
        let hits = s
            .search(
                &scrutari::search::Query::Term {
                    field: "title".into(),
                    term: b"hello".to_vec(),
                    boost: 1.0,
                },
                &scrutari::search::SearchOptions::default(),
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
    }
}

#[cfg(test)]
mod reader_tests {
    use super::*;
    use crate::reader::StoredValue;
    use crate::schema::SchemaBuilder;
    use scrutari::directory::MemoryDirectory;

    fn idx() -> EasyIndex {
        let sc = SchemaBuilder::new()
            .keyword("pk")
            .unwrap()
            .text("title")
            .unwrap()
            .field("num", FieldType::Number)
            .unwrap()
            .field("flag", FieldType::Boolean)
            .unwrap()
            .field("extra", FieldType::StoredOnly)
            .unwrap()
            .build();
        EasyIndex::open(
            Box::new(MemoryDirectory::new()),
            sc,
            IndexOptions::default(),
        )
        .unwrap()
    }

    fn docs() -> Vec<Document> {
        vec![
            Document::new()
                .text("pk", "k1")
                .text("title", "quick brown fox")
                .number("num", 42)
                .boolean("flag", true)
                .stored("extra", b"e1"),
            Document::new()
                .text("pk", "k2")
                .text("title", "lazy dog sleeps")
                .number("num", -7)
                .boolean("flag", false)
                .stored("extra", b"e2"),
        ]
    }

    #[test]
    fn test_easy_reader_search_stored_value_inspect() {
        let index = idx();
        {
            let mut w = index.writer();
            for d in docs() {
                w.add_document(&d).unwrap();
            }
            w.commit().unwrap();
        }
        let s = index.searcher().unwrap();
        assert_eq!(s.live_doc_count(), 2);

        // term 搜索
        let q = scrutari::search::Query::Term {
            field: "title".into(),
            term: b"fox".to_vec(),
            boost: 1.0,
        };
        let hits = s
            .search(&q, &scrutari::search::SearchOptions::default())
            .unwrap();
        assert_eq!(hits.len(), 1);
        // stored 回读
        let stored = s.stored(&hits[0]).unwrap();
        let pk = stored.iter().find(|(n, _)| n == "pk").unwrap();
        assert_eq!(pk.1, StoredValue::Text("k1".into()));
        let extra = stored.iter().find(|(n, _)| n == "extra").unwrap();
        assert_eq!(extra.1, StoredValue::Bytes(b"e1".to_vec()));
        // 数值回读
        assert_eq!(s.value(&hits[0], "num").unwrap(), Some(FFValue::I64(42)));
        assert_eq!(
            s.value(&hits[0], "flag").unwrap(),
            Some(FFValue::Bool(true))
        );
        assert_eq!(s.value(&hits[0], "title").unwrap(), None);

        // inspect：段统计 + 字段统计
        let ins = s.inspect();
        assert_eq!(ins.segments.len(), 1);
        assert_eq!(ins.segments[0].doc_count, 2);
        assert!(ins.segments[0].byte_size > 0);
        let title = ins.fields.iter().find(|f| f.name == "title").unwrap();
        assert_eq!(title.docs_with_field, 2);
        let num = ins.fields.iter().find(|f| f.name == "num").unwrap();
        assert_eq!(num.docs_with_field, 2, "数值字段每个 doc 都有 zv term");
    }
}
