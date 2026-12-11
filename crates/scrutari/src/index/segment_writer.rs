//! SegmentWriter：内存 invert 缓冲 → 单遍编码落盘（设计决策 D2）。

use crate::analysis::Token;
use crate::directory::Directory;
use crate::error::{Result, ScrutariError};
use crate::formats::meta::{FieldMeta, SegmentMeta};
use crate::formats::postings::PostingsWriter;
use crate::formats::stored::StoredFieldsWriter;
use crate::formats::terms::TermsFileWriter;
use crate::formats::{with_header_footer, write_footer, write_header, FileKind};
use crate::index::{FieldBuf, FieldFeatures};
use fst::MapBuilder;
use std::collections::HashMap;
use std::path::Path;

/// 单 doc 的 stored 字段帧缓冲。
#[derive(Debug, Default)]
struct StoredFrame {
    fields: Vec<(u16, Vec<u8>)>,
}

/// 段写入器。
///
/// 使用流程：`start_doc` → `add_tokens`/`set_norm`/`add_stored`（若干）→ `end_doc`
/// →（循环）→ `finish(dir)`。
#[derive(Debug)]
pub struct SegmentWriter {
    seg_name: String,
    /// 字段缓冲（按 field id 下标；合并路径直接注入 postings，pub(crate)）。
    pub(crate) fields: Vec<FieldBuf>,
    field_ids: HashMap<String, u32>,
    /// stored 帧按 doc 顺序。
    stored: Vec<StoredFrame>,
    /// 已完成文档数（= 下一个 doc id）。
    doc_count: u32,
    /// 当前 doc id（None = 不在 doc 中）。
    cur_doc: Option<u32>,
    /// 任何字段是否启用 pos/off（决定是否创建对应文件）。
    any_pos: bool,
    any_off: bool,
}

impl SegmentWriter {
    /// 创建写入器。
    pub fn new(seg_name: impl Into<String>) -> Self {
        SegmentWriter {
            seg_name: seg_name.into(),
            fields: Vec::new(),
            field_ids: HashMap::new(),
            stored: Vec::new(),
            doc_count: 0,
            cur_doc: None,
            any_pos: false,
            any_off: false,
        }
    }

    /// 段名。
    pub fn seg_name(&self) -> &str {
        &self.seg_name
    }

    /// 注册（或获取）字段；重复注册的特征不一致时报错。
    pub fn field_or_register(&mut self, name: &str, features: FieldFeatures) -> Result<u32> {
        if let Some(&id) = self.field_ids.get(name) {
            let have = self.fields[id as usize].features;
            if have != features {
                return Err(ScrutariError::InvalidArgument(format!(
                    "field '{name}' features mismatch: registered {have:?}, requested {features:?}"
                )));
            }
            return Ok(id);
        }
        let id = self.fields.len() as u32;
        self.fields.push(FieldBuf::new(features));
        self.field_ids.insert(name.to_string(), id);
        self.any_pos |= features.pos || features.offsets;
        self.any_off |= features.offsets;
        Ok(id)
    }

    /// 开始一个新文档。
    pub fn start_doc(&mut self) {
        assert!(self.cur_doc.is_none(), "nested start_doc");
        self.cur_doc = Some(self.doc_count);
        self.stored.push(StoredFrame::default());
    }

    /// 结束当前文档。
    pub fn end_doc(&mut self) {
        assert!(self.cur_doc.is_some(), "end_doc without start_doc");
        self.cur_doc = None;
        self.doc_count += 1;
    }

    fn require_doc(&self) -> u32 {
        self.cur_doc.expect("doc not started")
    }

    /// 为当前 doc 追加某字段的 token 序列。
    pub fn add_tokens(&mut self, field: u32, tokens: &[Token]) {
        let doc = self.require_doc();
        let fbuf = &mut self.fields[field as usize];
        for t in tokens {
            fbuf.add_token(doc, &t.term, t);
        }
    }

    /// 设置当前 doc 某字段的 norm（norms 特征字段每 doc 至多一次）。
    pub fn set_norm(&mut self, field: u32, value: u8) -> Result<()> {
        let doc = self.require_doc() as usize;
        let fbuf = &mut self.fields[field as usize];
        if fbuf.norms.len() != doc {
            return Err(ScrutariError::InvalidArgument(format!(
                "norm for field {field}: expected at doc index {}, got {} (missing previous docs?)",
                fbuf.norms.len(),
                doc
            )));
        }
        fbuf.norms.push(value);
        Ok(())
    }

    /// 为当前 doc 设置 fastfield 数值（字段须声明 values 特征且类型一致；
    /// 未设置的 doc = 零值，显式设置记录进存在性位图）。
    pub fn add_value(
        &mut self,
        field: u32,
        value: crate::formats::fastfield::FFValue,
    ) -> Result<()> {
        let doc = self.require_doc();
        let Some(ff) = self.fields[field as usize].features.values else {
            return Err(ScrutariError::InvalidArgument(format!(
                "field {field} has no fastfield feature"
            )));
        };
        let type_ok = matches!(
            (ff, value),
            (
                crate::formats::fastfield::FFType::U32,
                crate::formats::fastfield::FFValue::U32(_)
            ) | (
                crate::formats::fastfield::FFType::U64,
                crate::formats::fastfield::FFValue::U64(_)
            ) | (
                crate::formats::fastfield::FFType::I64,
                crate::formats::fastfield::FFValue::I64(_)
            ) | (
                crate::formats::fastfield::FFType::F64,
                crate::formats::fastfield::FFValue::F64(_)
            ) | (
                crate::formats::fastfield::FFType::Bool,
                crate::formats::fastfield::FFValue::Bool(_)
            )
        );
        if !type_ok {
            return Err(ScrutariError::InvalidArgument(format!(
                "value type mismatch for field {field} ({ff:?})"
            )));
        }
        let fbuf = &mut self.fields[field as usize];
        if (fbuf.values.len() as u32) < doc + 1 {
            fbuf.values.resize(doc as usize + 1, ff.zero());
        }
        fbuf.values[doc as usize] = value;
        fbuf.ff_exists.insert(doc);
        Ok(())
    }

    /// 为当前 doc 追加 stored 字段值。
    pub fn add_stored(&mut self, field_id: u16, value: &[u8]) {
        self.require_doc();
        let frame = self.stored.last_mut().expect("frame just pushed");
        frame.fields.push((field_id, value.to_vec()));
    }

    /// 已写入文档数。
    pub fn doc_count(&self) -> u32 {
        self.doc_count
    }

    /// 取指定字段的 term postings doc 列表（未提交内存态，IndexWriter 删除语义用）。
    pub fn field_buffer_docs(&self, field_id: u32, term: &[u8]) -> Option<Vec<u32>> {
        let fbuf = self.fields.get(field_id as usize)?;
        let pb = fbuf.terms.get(term)?;
        Some(pb.docs.clone())
    }

    /// 重命名段（flush 前由 IndexWriter 分配段名）。
    pub fn rename_segment(&mut self, name: &str) {
        self.seg_name = name.to_string();
    }

    /// 将本地字段注册表扩展到全局注册表长度（延迟声明字段的段内对齐；
    /// 本地按全局 id 顺序注册 → 本地下标 == 全局 id）。
    pub fn ensure_fields(&mut self, global: &[FieldMeta]) {
        while self.fields.len() < global.len() {
            let f = &global[self.fields.len()];
            let features = crate::index::FieldFeatures {
                freq: true,
                pos: f.pos,
                offsets: f.offsets,
                norms: f.norms,
                values: f
                    .ff_type
                    .and_then(crate::formats::fastfield::FFType::from_u8),
            };
            self.field_or_register(&f.name, features)
                .expect("ensure_fields: id alignment");
        }
    }

    /// flush 全部内容到目录；返回段元数据。
    pub fn finish(self, dir: &dyn Directory) -> Result<SegmentMeta> {
        assert!(self.cur_doc.is_none(), "finish with open doc");
        let seg = self.seg_name.clone();
        let mut files: Vec<String> = Vec::new();

        // ---- postings + terms + fst ----
        let doc_name = format!("{seg}.doc");
        let doc_path = Path::new(&doc_name);
        let doc_w = dir.create_write(doc_path)?;
        let pos_name = format!("{seg}.pos");
        let pay_name = format!("{seg}.pay");
        let mut pos_w = if self.any_pos {
            Some(dir.create_write(Path::new(&pos_name))?)
        } else {
            None
        };
        let mut pay_w = if self.any_off {
            Some(dir.create_write(Path::new(&pay_name))?)
        } else {
            None
        };
        let mut postings = PostingsWriter::new(doc_w, pos_w.take(), pay_w.take())?;

        let mut terms_writer = TermsFileWriter::new();
        let mut fst_builder = MapBuilder::memory();

        for (fid, fbuf) in self.fields.iter().enumerate() {
            let fid = fid as u32;
            let has_pos = fbuf.features.pos || fbuf.features.offsets;
            let has_off = fbuf.features.offsets;
            // term 升序
            let mut sorted: Vec<(&Vec<u8>, &crate::index::PostingBuf)> =
                fbuf.terms.iter().collect();
            sorted.sort_by(|a, b| a.0.cmp(b.0));
            for (term, pb) in sorted {
                postings.begin_term(has_pos, has_off);
                for (i, &doc) in pb.docs.iter().enumerate() {
                    let freq = pb.freqs[i];
                    // M10 block-max：该 doc 的有效长度（norm 字节，0/缺失 → 1；
                    // 无 norms 字段恒 1）→ skip entry 存块内 min_len
                    let len = fbuf
                        .norms
                        .get(doc as usize)
                        .map(|&b| if b == 0 { 1u32 } else { b as u32 })
                        .unwrap_or(1u32);
                    // pos_bounds[i] = doc i 的位置起始下标；结束 = 下一 doc 起始或 flat 长度
                    let pos_slice: &[u32] = if has_pos {
                        let start = pb.pos_bounds[i] as usize;
                        let end = pb
                            .pos_bounds
                            .get(i + 1)
                            .map(|&e| e as usize)
                            .unwrap_or(pb.pos_flat.len());
                        &pb.pos_flat[start..end]
                    } else {
                        &[]
                    };
                    let off_slice: &[(u32, u32)] = if has_off {
                        let start = pb.off_bounds[i] as usize;
                        let end = pb
                            .off_bounds
                            .get(i + 1)
                            .map(|&e| e as usize)
                            .unwrap_or(pb.off_flat.len());
                        &pb.off_flat[start..end]
                    } else {
                        &[]
                    };
                    postings.add_doc(doc, freq, len, pos_slice, off_slice)?;
                }
                let meta = postings.end_term(pb.docs.len() as u32, pb.freq_sum())?;
                let block_idx = terms_writer.add_term(fid, term, &meta)?;
                let mut key = Vec::with_capacity(4 + term.len());
                key.extend_from_slice(&fid.to_be_bytes());
                key.extend_from_slice(term);
                fst_builder
                    .insert(key, block_idx as u64)
                    .map_err(|e| ScrutariError::CorruptedMsg(format!("fst insert: {e}")))?;
            }
        }
        // finish postings writers（含 fsync）
        postings.finish()?;
        files.push(format!("{seg}.doc"));
        if self.any_pos {
            files.push(format!("{seg}.pos"));
        }
        if self.any_off {
            files.push(format!("{seg}.pay"));
        }

        // terms + fst 文件
        let trm = terms_writer.finish()?;
        write_bytes_file(dir, &format!("{seg}.trm"), &trm)?;
        files.push(format!("{seg}.trm"));
        let fst_bytes = fst_builder
            .into_inner()
            .map_err(|e| ScrutariError::CorruptedMsg(format!("fst build: {e}")))?;
        let fst_file = with_header_footer(FileKind::FstIndex, &fst_bytes);
        write_bytes_file(dir, &format!("{seg}.fst"), &fst_file)?;
        files.push(format!("{seg}.fst"));

        // ---- norms ----
        for (fid, fbuf) in self.fields.iter().enumerate() {
            if !fbuf.features.norms {
                continue;
            }
            let mut norms = fbuf.norms.clone();
            norms.resize(self.doc_count as usize, 0);
            let mut out = Vec::with_capacity(24 + norms.len());
            write_header(&mut out, FileKind::Norms, b"");
            let body_off = out.len();
            out.extend_from_slice(&norms);
            write_footer(&mut out, body_off);
            let name = format!("{seg}.n{fid}");
            write_bytes_file(dir, &name, &out)?;
            files.push(name);
        }

        // ---- fastfields（数值 doc values，D6）----
        for (fid, fbuf) in self.fields.iter().enumerate() {
            let Some(ff) = fbuf.features.values else {
                continue;
            };
            let mut fw = crate::formats::fastfield::FastFieldWriter::new(ff);
            // 稠密语义：未设置 doc = 零值
            let mut vals = fbuf.values.clone();
            vals.resize(self.doc_count as usize, ff.zero());
            for v in &vals {
                fw.add(*v);
            }
            let bytes = fw.finish();
            let name = format!("{seg}.ff{fid}");
            write_bytes_file(dir, &name, &bytes)?;
            files.push(name);

            // column_existence（M5b）：显式设置数值的 docs（含后续被删 doc，
            // 查询层过滤）；字段有 ff 特征即写（空位图也写，保持不变量）。
            let mut out = Vec::with_capacity(24 + fbuf.ff_exists.serialized_size());
            write_header(&mut out, FileKind::Existence, b"");
            let body_off = out.len();
            out.extend_from_slice(&crate::common::bitmap::mask_serialize(&fbuf.ff_exists));
            write_footer(&mut out, body_off);
            let ex_name = format!("{seg}.ex{fid}");
            write_bytes_file(dir, &ex_name, &out)?;
            files.push(ex_name);
        }

        // ---- stored ----
        if !self.stored.is_empty() {
            let mut sw = StoredFieldsWriter::new();
            for (doc, frame) in self.stored.iter().enumerate() {
                for (fid, value) in &frame.fields {
                    sw.add(doc as u32, *fid, value);
                }
            }
            let sf = sw.finish()?;
            write_bytes_file(dir, &format!("{seg}.sf"), &sf)?;
            files.push(format!("{seg}.sf"));
        }

        // ---- meta ----
        let meta = SegmentMeta {
            name: seg.clone(),
            doc_count: self.doc_count,
            live_doc_count: self.doc_count,
            version: 0,
            files,
            fields: self
                .fields
                .iter()
                .enumerate()
                .map(|(fid, f)| {
                    let name = self
                        .field_ids
                        .iter()
                        .find(|(_, &v)| v == fid as u32)
                        .map(|(k, _)| k.clone())
                        .unwrap_or_default();
                    FieldMeta {
                        docs_with_field: f.docs_with_field,
                        total_term_freq: f.total_term_freq,
                        ff_type: f.features.values.map(|t| t.as_u8()),
                        ..FieldMeta::new(
                            fid as u32,
                            name,
                            f.features.pos,
                            f.features.offsets,
                            f.features.norms,
                        )
                    }
                })
                .collect(),
        };
        let json = meta.to_json()?;
        write_bytes_file(dir, &format!("{seg}.meta.json"), &json)?;
        Ok(meta)
    }
}

fn write_bytes_file(dir: &dyn Directory, name: &str, bytes: &[u8]) -> Result<u64> {
    let mut w = dir.create_write(Path::new(name))?;
    w.write(bytes)?;
    w.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::raw::RawStream;
    use crate::analysis::{Token, TokenStream};
    use crate::directory::{Directory, MemoryDirectory};

    fn tokens_of(text: &[u8]) -> Vec<Token> {
        let mut s = RawStream::new();
        assert!(s.reset(text));
        std::iter::from_fn(|| s.next().cloned()).collect()
    }

    #[test]
    fn test_writer_rejects_mismatched_features() {
        let mut w = SegmentWriter::new("s");
        w.field_or_register("f", FieldFeatures::default()).unwrap();
        assert!(w.field_or_register("f", FieldFeatures::text()).is_err());
    }

    #[test]
    fn test_writer_finish_meta() {
        let dir = MemoryDirectory::new();
        let mut w = SegmentWriter::new("seg1");
        let f = w.field_or_register("title", FieldFeatures::text()).unwrap();
        w.start_doc();
        w.add_tokens(f, &tokens_of(b"hello world"));
        w.set_norm(f, 200).unwrap();
        w.add_stored(f as u16, b"hello world");
        w.end_doc();
        w.start_doc();
        w.add_tokens(f, &tokens_of(b"hello again"));
        w.set_norm(f, 100).unwrap();
        w.add_stored(f as u16, b"hello again");
        w.end_doc();
        let meta = w.finish(&dir).unwrap();
        assert_eq!(meta.doc_count, 2);
        assert_eq!(meta.live_doc_count, 2);
        assert!(meta.files.iter().any(|f| f == "seg1.doc"));
        assert!(meta.files.iter().any(|f| f == "seg1.pos"));
        assert!(meta.files.iter().any(|f| f == "seg1.trm"));
        assert!(meta.files.iter().any(|f| f == "seg1.fst"));
        assert!(meta.files.iter().any(|f| f == "seg1.n0"));
        assert!(meta.files.iter().any(|f| f == "seg1.sf"));
        for f in &meta.files {
            assert!(dir.exists(Path::new(f)).unwrap(), "missing file {f}");
        }
    }
}
