//! stored fields 文件格式 v1（`{seg}.sf`，设计决策 D7）。
//!
//! 布局：32 docs 一块；每块 `[u32 raw_len][u32 comp_len][zstd(raw)]`；
//! 块内 raw = `[u32 doc_count][per doc: u32 doc_id, u16 nfields,
//! per field: u16 field_id, u32 len, bytes]`；
//! 文件尾（footer 前）块偏移索引：`[u32 num_blocks][u64 offset × n]`。
//! 块按 doc 顺序连续（block = (doc_id) / DOCS_PER_STORED_BLOCK）。

use crate::directory::FileSlice;
use crate::error::{Result, ScrutariError};
use crate::formats::{write_footer, write_header, FileKind};

/// 每存储块的文档数。
pub const DOCS_PER_STORED_BLOCK: usize = 32;

/// zstd 压缩级别。
const ZSTD_LEVEL: i32 = 1;

/// 单 doc 的 stored 帧内字段列表：(field_id, value)。
pub type StoredFieldValues = Vec<(u16, Vec<u8>)>;

/// stored fields 缓冲与写入器。
#[derive(Debug)]
pub struct StoredFieldsWriter {
    buf: Vec<u8>,
    body_offset: usize,
    block_offsets: Vec<u64>,
    /// 当前未决块：doc 帧列表。
    cur_docs: Vec<(u32, StoredFieldValues)>,
    /// 最后写入的 doc id（块划分依据）。
    last_doc: Option<u32>,
}

impl Default for StoredFieldsWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl StoredFieldsWriter {
    /// 创建写入器。
    pub fn new() -> Self {
        let mut buf = Vec::with_capacity(32 * 1024);
        write_header(&mut buf, FileKind::Stored, b"");
        StoredFieldsWriter {
            body_offset: buf.len(),
            buf,
            block_offsets: Vec::new(),
            cur_docs: Vec::new(),
            last_doc: None,
        }
    }

    /// 为 doc 追加一个 stored 字段值（同一 doc 的多次调用合并）。
    pub fn add(&mut self, doc: u32, field_id: u16, value: &[u8]) {
        if let Some(last) = self.last_doc {
            if doc != last {
                self.flush_block_if_full();
            }
        }
        self.last_doc = Some(doc);
        match self.cur_docs.last_mut() {
            Some((d, fields)) if *d == doc => fields.push((field_id, value.to_vec())),
            _ => self.cur_docs.push((doc, vec![(field_id, value.to_vec())])),
        }
        self.flush_block_if_full();
    }

    fn flush_block_if_full(&mut self) {
        if self.cur_docs.len() >= DOCS_PER_STORED_BLOCK {
            let _ = self.flush_block();
        }
    }

    /// flush 当前块（zstd 压缩）。
    fn flush_block(&mut self) -> Result<()> {
        if self.cur_docs.is_empty() {
            return Ok(());
        }
        // raw 帧组装
        let mut raw = Vec::new();
        raw.extend_from_slice(&(self.cur_docs.len() as u32).to_le_bytes());
        for (doc, fields) in &self.cur_docs {
            raw.extend_from_slice(&doc.to_le_bytes());
            raw.extend_from_slice(&(fields.len() as u16).to_le_bytes());
            for (fid, value) in fields {
                raw.extend_from_slice(&fid.to_le_bytes());
                raw.extend_from_slice(&(value.len() as u32).to_le_bytes());
                raw.extend_from_slice(value);
            }
        }
        let comp = zstd::bulk::compress(&raw, ZSTD_LEVEL)
            .map_err(|e| ScrutariError::CorruptedMsg(format!("zstd compress: {e}")))?;
        self.block_offsets
            .push(self.buf.len() as u64 - self.body_offset as u64);
        self.buf
            .extend_from_slice(&(raw.len() as u32).to_le_bytes());
        self.buf
            .extend_from_slice(&(comp.len() as u32).to_le_bytes());
        self.buf.extend_from_slice(&comp);
        self.cur_docs.clear();
        Ok(())
    }

    /// 结束并返回完整文件字节。
    pub fn finish(mut self) -> Result<Vec<u8>> {
        self.flush_block()?;
        // 块偏移索引（count-last：[offsets × n][u32 n]）
        for off in &self.block_offsets {
            self.buf.extend_from_slice(&off.to_le_bytes());
        }
        self.buf
            .extend_from_slice(&(self.block_offsets.len() as u32).to_le_bytes());
        write_footer(&mut self.buf, self.body_offset);
        Ok(self.buf)
    }
}

/// 单 doc 的 stored 字段集合。
#[derive(Debug, Clone, Default)]
pub struct StoredDoc {
    /// doc id。
    pub doc: u32,
    /// (field_id, value) 列表。
    pub fields: Vec<(u16, Vec<u8>)>,
}

impl StoredDoc {
    /// 取指定字段的值。
    pub fn get(&self, field_id: u16) -> Option<&[u8]> {
        self.fields
            .iter()
            .find(|(f, _)| *f == field_id)
            .map(|(_, v)| v.as_slice())
    }
}

/// stored fields 读取器（FileSlice + 按块 read_at + zstd 解压）。
#[derive(Debug)]
pub struct StoredFieldsReader {
    slice: FileSlice,
    block_offsets: Vec<u64>,
    /// 已解码块缓存：LRU 大小 1（顺序访问友好）。
    cached_block: Option<(usize, Vec<StoredDoc>)>,
}

impl StoredFieldsReader {
    /// 从文件切片打开（校验头尾后解析块索引）。
    pub fn open(slice: &FileSlice, verify: bool) -> Result<Self> {
        let (body_start, body_end) =
            crate::formats::validate_file(slice, FileKind::Stored, verify)?;
        if body_end - body_start < 4 {
            return Err(ScrutariError::corrupted_msg("stored body too short"));
        }
        let n = {
            let mut b4 = [0u8; 4];
            slice.read_at(body_end - 4, &mut b4)?;
            u32::from_le_bytes(b4) as usize
        };
        let index_len = 4 + n * 8;
        let body_len = (body_end - body_start) as usize;
        if body_len < index_len {
            return Err(ScrutariError::corrupted_msg("stored block index truncated"));
        }
        let idx_off = body_end - index_len as u64;
        let mut buf = vec![0u8; index_len];
        slice.read_at(idx_off, &mut buf)?;
        let mut offs = Vec::with_capacity(n);
        for i in 0..n {
            let b = &buf[i * 8..i * 8 + 8];
            offs.push(u64::from_le_bytes(b.try_into().expect("8 bytes")));
        }
        let body = slice.slice(body_start, idx_off)?;
        Ok(StoredFieldsReader {
            slice: body,
            block_offsets: offs,
            cached_block: None,
        })
    }

    /// doc 所属块号（doc 0 起连续写入）。
    fn block_of(doc: u32) -> usize {
        doc as usize / DOCS_PER_STORED_BLOCK
    }

    /// 读取一个 doc 的 stored 字段。
    pub fn get(&mut self, doc: u32) -> Result<Option<StoredDoc>> {
        let blk = Self::block_of(doc);
        if blk >= self.block_offsets.len() {
            return Ok(None);
        }
        self.load_block(blk)?;
        // 只克隆命中的 doc（原实现每次 get 都深拷贝整块 32 个 StoredDoc，
        // 合并/取 stored 场景放大为 32x 分配）
        Ok(self
            .cached_block
            .as_ref()
            .expect("block loaded")
            .1
            .iter()
            .find(|d| d.doc == doc)
            .cloned())
    }

    fn load_block(&mut self, blk: usize) -> Result<()> {
        if let Some((b, _)) = &self.cached_block {
            if *b == blk {
                return Ok(());
            }
        }
        let off = self.block_offsets[blk];
        let end = self
            .block_offsets
            .get(blk + 1)
            .copied()
            .unwrap_or(self.slice.len());
        let mut data = vec![0u8; (end - off) as usize];
        self.slice.read_at(off, &mut data)?;
        let raw_len = u32::from_le_bytes(data[0..4].try_into().expect("4 bytes")) as usize;
        let comp_len = u32::from_le_bytes(data[4..8].try_into().expect("4 bytes")) as usize;
        let comp = &data[8..8 + comp_len];
        let raw = zstd::bulk::decompress(comp, raw_len)
            .map_err(|e| ScrutariError::CorruptedMsg(format!("zstd decompress: {e}")))?;
        let docs: Vec<StoredDoc> = Self::decode_frames(&raw)?
            .into_iter()
            .map(|(doc, fields)| StoredDoc { doc, fields })
            .collect();
        self.cached_block = Some((blk, docs));
        Ok(())
    }

    fn decode_frames(raw: &[u8]) -> Result<Vec<(u32, StoredFieldValues)>> {
        if raw.len() < 4 {
            return Err(ScrutariError::corrupted_msg("stored frame too short"));
        }
        let n = u32::from_le_bytes(raw[0..4].try_into().expect("4 bytes")) as usize;
        let mut off = 4;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let doc = u32::from_le_bytes(raw[off..off + 4].try_into().expect("4 bytes"));
            off += 4;
            let nfields =
                u16::from_le_bytes(raw[off..off + 2].try_into().expect("2 bytes")) as usize;
            off += 2;
            let mut fields = Vec::with_capacity(nfields);
            for _ in 0..nfields {
                let fid = u16::from_le_bytes(raw[off..off + 2].try_into().expect("2 bytes"));
                off += 2;
                if off + 4 > raw.len() {
                    return Err(ScrutariError::corrupted_msg("stored len bounds"));
                }
                let len =
                    u32::from_le_bytes(raw[off..off + 4].try_into().expect("4 bytes")) as usize;
                off += 4;
                let value = raw
                    .get(off..off + len)
                    .ok_or_else(|| ScrutariError::corrupted_msg("stored value bounds"))?
                    .to_vec();
                off += len;
                fields.push((fid, value));
            }
            out.push((doc, fields));
        }
        Ok(out)
    }
}
