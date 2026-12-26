//! term dictionary 文件格式 v1（`.trm` blocks + `.fst` 索引）。
//!
//! 设计（对齐设计文档 D5，替代 iresearch burst trie）：
//! - `.trm`：按字段分组、term 升序的分块存储（≤64 terms/块），
//!   块内公共前缀压缩；每 term 附 term_meta（vlong delta 链）。
//! - `.fst`：`fst::Map`（key = field_id u32 BE ‖ term，value = block_idx），
//!   支持精确查找、`ge` 范围流与 automaton（prefix/fuzzy/wildcard，M4）。
//! - `.trm` 尾部：`[u32 num_blocks][u64 block_offset × n]`（块偏移索引）。

use crate::common::varint::{decode_var_u64, encode_var_u64};
use crate::directory::FileSlice;
use crate::error::{Result, ScrutariError};
use crate::formats::{write_footer, write_header, FileKind};

/// 每块 term 数上限。
pub const TERMS_PER_BLOCK: usize = 64;

/// 单 term 的 postings 定位信息。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TermMeta {
    /// 该 term 的文档数。
    pub docs_count: u32,
    /// 总出现次数（Σfreq）。
    pub freq_sum: u64,
    /// .doc 流起始偏移。
    pub doc_start: u64,
    /// .pos 流起始偏移（无 pos 特征时为 0）。
    pub pos_start: u64,
    /// .pay 流起始偏移（无 offsets 特征时为 0）。
    pub pay_start: u64,
    /// skip 数组起始偏移（单块 term 为 0）。
    pub skip_start: u64,
}

impl TermMeta {
    /// 单块 term（无 skip 数组）。
    pub fn is_single_block_meta(&self) -> bool {
        self.skip_start == 0
    }
}

/// term blocks 文件写入器。
pub struct TermsFileWriter {
    buf: Vec<u8>,
    body_offset: usize,
    block_offsets: Vec<u64>,
    /// 当前块状态：None = 无未决块。
    pending: Option<PendingBlock>,
    /// 全文件 delta 锚点（跨字段连续链）。
    last_doc_start: u64,
    last_pos_start: u64,
    last_pay_start: u64,
    last_skip_start: u64,
    has_any: bool,
}

/// 未决块（前缀在 flush 时统一计算，entry 缓存全 term 字节）。
struct PendingBlock {
    field_id: u32,
    terms: Vec<Vec<u8>>,
    /// 每 term 的 6 个 varint meta blob。
    metas: Vec<Vec<u8>>,
}

impl Default for TermsFileWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl TermsFileWriter {
    /// 创建写入器。
    pub fn new() -> Self {
        let mut buf = Vec::with_capacity(64 * 1024);
        write_header(&mut buf, FileKind::Terms, b"");
        TermsFileWriter {
            body_offset: buf.len(),
            buf,
            block_offsets: Vec::new(),
            pending: None,
            last_doc_start: 0,
            last_pos_start: 0,
            last_pay_start: 0,
            last_skip_start: 0,
            has_any: false,
        }
    }

    /// 追加一个 term（须按 (field_id, term) 全序调用）。
    ///
    /// 返回该 term 所在块索引（FST value 用）。
    /// `doc_start`/`pos_start`/`pay_start` 为该 term 在 postings 流中的绝对偏移；
    /// `skip_start` 为 0 表示单块。
    pub fn add_term(&mut self, field_id: u32, term: &[u8], meta: &TermMeta) -> Result<usize> {
        if let Some(p) = &self.pending {
            if p.field_id != field_id || p.terms.len() >= TERMS_PER_BLOCK {
                self.flush_block()?;
            }
        }
        // 新块：delta 锚点归零（块内首 term 的 delta = 绝对值，读侧逐块重锚定）
        if self.pending.is_none() {
            self.last_doc_start = 0;
            self.last_pos_start = 0;
            self.last_pay_start = 0;
            self.last_skip_start = 0;
            self.pending = Some(PendingBlock {
                field_id,
                terms: Vec::new(),
                metas: Vec::new(),
            });
        }
        let p = self.pending.as_mut().expect("pending block");
        let d_doc = meta.doc_start - self.last_doc_start;
        let d_pos = meta.pos_start - self.last_pos_start;
        let d_pay = meta.pay_start - self.last_pay_start;
        // skip_start 非单调（多块后接单块 term → 0），用 zigzag 有符号 delta
        let d_skip = crate::common::varint::zigzag_encode(
            meta.skip_start as i64 - self.last_skip_start as i64,
        );
        let mut blob = Vec::with_capacity(48);
        encode_var_u64(&mut blob, meta.docs_count as u64);
        encode_var_u64(&mut blob, meta.freq_sum - meta.docs_count as u64);
        encode_var_u64(&mut blob, d_doc);
        encode_var_u64(&mut blob, d_pos);
        encode_var_u64(&mut blob, d_pay);
        encode_var_u64(&mut blob, d_skip);
        p.terms.push(term.to_vec());
        p.metas.push(blob);
        // 更新锚点
        self.last_doc_start = meta.doc_start;
        self.last_pos_start = meta.pos_start;
        self.last_pay_start = meta.pay_start;
        self.last_skip_start = meta.skip_start;
        self.has_any = true;
        Ok(self.block_offsets.len())
    }

    /// 落盘当前块（flush 时统一计算公共前缀；块偏移相对 body 起）。
    fn flush_block(&mut self) -> Result<()> {
        let Some(p) = self.pending.take() else {
            return Ok(());
        };
        if p.terms.is_empty() {
            return Ok(());
        }
        // 块内公共前缀
        let mut prefix: Vec<u8> = p.terms[0].clone();
        for t in &p.terms[1..] {
            let keep = prefix.iter().zip(t).take_while(|(a, b)| a == b).count();
            prefix.truncate(keep);
            if prefix.is_empty() {
                break;
            }
        }
        self.block_offsets
            .push(self.buf.len() as u64 - self.body_offset as u64);
        self.buf.extend_from_slice(&p.field_id.to_le_bytes());
        self.buf
            .extend_from_slice(&(p.terms.len() as u16).to_le_bytes());
        self.buf
            .extend_from_slice(&(prefix.len() as u16).to_le_bytes());
        self.buf.extend_from_slice(&prefix);
        for (term, blob) in p.terms.iter().zip(&p.metas) {
            let suffix = &term[prefix.len()..];
            encode_var_u64(&mut self.buf, suffix.len() as u64);
            self.buf.extend_from_slice(suffix);
            self.buf.extend_from_slice(blob);
        }
        Ok(())
    }

    /// 结束并返回完整文件字节。
    pub fn finish(mut self) -> Result<Vec<u8>> {
        self.flush_block()?;
        // 块偏移索引（count-last：[offsets × n][u32 n]，读侧从尾部定位）
        for off in &self.block_offsets {
            self.buf.extend_from_slice(&off.to_le_bytes());
        }
        self.buf
            .extend_from_slice(&(self.block_offsets.len() as u32).to_le_bytes());
        write_footer(&mut self.buf, self.body_offset);
        Ok(self.buf)
    }
}

/// term blocks 读取器（FileSlice + 按块 read_at，无整文件拷贝）。
#[derive(Debug)]
pub struct TermsReader {
    slice: FileSlice,
    block_offsets: Vec<u64>,
}

/// 块扫描结果项。
#[derive(Debug, Clone)]
pub struct TermEntry {
    /// 完整 term 字节。
    pub term: Vec<u8>,
    /// postings 定位信息。
    pub meta: TermMeta,
}

/// P6：零分配遍历已读入的块字节（见 [`TermsReader::read_block_bytes`]）：
/// 逐 term 回调 `f(term, meta)`，term 复用 `term_buf`（前缀 + 后缀拼装）。
/// 返回 (field_id, term 数)。
pub fn visit_block(
    data: &[u8],
    term_buf: &mut Vec<u8>,
    mut f: impl FnMut(&[u8], TermMeta),
) -> Result<(u32, usize)> {
    if data.len() < 8 {
        return Err(ScrutariError::corrupted_msg("term block too short"));
    }
    let field_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let count = u16::from_le_bytes([data[4], data[5]]) as usize;
    let prefix_len = u16::from_le_bytes([data[6], data[7]]) as usize;
    let mut off = 8;
    let prefix = data
        .get(off..off + prefix_len)
        .ok_or_else(|| ScrutariError::corrupted_msg("term block prefix bounds"))?;
    off += prefix_len;
    let mut acc = DecodedAnchors::default();
    for _ in 0..count {
        let (suffix_len, used) = decode_var_u64(data, off);
        if used == 0 {
            return Err(ScrutariError::corrupted_msg("term suffix len"));
        }
        off += used;
        let suffix = data
            .get(off..off + suffix_len as usize)
            .ok_or_else(|| ScrutariError::corrupted_msg("term suffix bounds"))?;
        off += suffix_len as usize;
        term_buf.clear();
        term_buf.extend_from_slice(prefix);
        term_buf.extend_from_slice(suffix);
        let (docs_count, u1) = decode_var_u64(data, off);
        let (freq_minus, u2) = decode_var_u64(data, off + u1);
        let (d_doc, u3) = decode_var_u64(data, off + u1 + u2);
        let (d_pos, u4) = decode_var_u64(data, off + u1 + u2 + u3);
        let (d_pay, u5) = decode_var_u64(data, off + u1 + u2 + u3 + u4);
        let (d_skip_z, u6) = decode_var_u64(data, off + u1 + u2 + u3 + u4 + u5);
        if u6 == 0 {
            return Err(ScrutariError::corrupted_msg("term meta truncated"));
        }
        off += u1 + u2 + u3 + u4 + u5 + u6;
        acc.skip_start += crate::common::varint::zigzag_decode(d_skip_z);
        let meta = TermMeta {
            docs_count: docs_count as u32,
            freq_sum: freq_minus + docs_count,
            doc_start: acc.doc_start + d_doc,
            pos_start: acc.pos_start + d_pos,
            pay_start: acc.pay_start + d_pay,
            skip_start: acc.skip_start as u64,
        };
        acc.doc_start += d_doc;
        acc.pos_start += d_pos;
        acc.pay_start += d_pay;
        f(term_buf, meta);
    }
    Ok((field_id, count))
}

impl TermsReader {
    /// 从文件切片打开（校验头尾后解析块索引）。
    pub fn open(slice: &FileSlice, verify: bool) -> Result<Self> {
        let (body_start, body_end) = crate::formats::validate_file(slice, FileKind::Terms, verify)?;
        if body_end - body_start < 4 {
            return Err(ScrutariError::corrupted_msg("terms body too short"));
        }
        let n = {
            let mut b4 = [0u8; 4];
            slice.read_at(body_end - 4, &mut b4)?;
            u32::from_le_bytes(b4) as usize
        };
        let index_len = 4 + n * 8;
        let body_len = (body_end - body_start) as usize;
        if body_len < index_len {
            return Err(ScrutariError::corrupted_msg("terms block index truncated"));
        }
        let idx_off = body_end - index_len as u64;
        let mut buf = vec![0u8; index_len];
        slice.read_at(idx_off, &mut buf)?;
        let mut offs = Vec::with_capacity(n);
        for i in 0..n {
            let b = &buf[i * 8..i * 8 + 8];
            offs.push(u64::from_le_bytes(b.try_into().expect("8 bytes")));
        }
        // body（块索引之前的 blocks 区）
        let body = slice.slice(body_start, idx_off)?;
        Ok(TermsReader {
            slice: body,
            block_offsets: offs,
        })
    }

    /// 读取并解码一个块（全部 term）。
    pub fn block(&self, block_idx: usize) -> Result<(u32, Vec<TermEntry>)> {
        let mut data = Vec::new();
        self.read_block_bytes(block_idx, &mut data)?;
        Self::decode_block(&data)
    }

    /// P6：把块原始字节读入复用缓冲（零分配；配合 [`visit_block`] 零 per-term 分配）。
    pub fn read_block_bytes(&self, block_idx: usize, buf: &mut Vec<u8>) -> Result<()> {
        let off = *self.block_offsets.get(block_idx).ok_or_else(|| {
            ScrutariError::CorruptedMsg(format!("term block {block_idx} out of range"))
        })?;
        let end = self
            .block_offsets
            .get(block_idx + 1)
            .copied()
            .unwrap_or(self.slice.len());
        buf.clear();
        buf.resize((end - off) as usize, 0);
        self.slice.read_at(off, buf)?;
        Ok(())
    }

    /// 块总数。
    pub fn num_blocks(&self) -> usize {
        self.block_offsets.len()
    }

    /// 解码一个块（块内首 term 的 delta 即绝对值锚点）。
    fn decode_block(data: &[u8]) -> Result<(u32, Vec<TermEntry>)> {
        if data.len() < 8 {
            return Err(ScrutariError::corrupted_msg("term block too short"));
        }
        let field_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let count = u16::from_le_bytes([data[4], data[5]]) as usize;
        let prefix_len = u16::from_le_bytes([data[6], data[7]]) as usize;
        let mut off = 8;
        let prefix = data
            .get(off..off + prefix_len)
            .ok_or_else(|| ScrutariError::corrupted_msg("term block prefix bounds"))?
            .to_vec();
        off += prefix_len;
        let mut entries = Vec::with_capacity(count);
        // delta 锚点：由调用方提供文件级锚点时回填绝对值；
        // 简化设计：TermMeta 的绝对值由上层 TermsFileCursor 逐块跟踪。
        let mut acc = DecodedAnchors::default();
        for _ in 0..count {
            let (suffix_len, used) = decode_var_u64(data, off);
            if used == 0 {
                return Err(ScrutariError::corrupted_msg("term suffix len"));
            }
            off += used;
            let suffix = data
                .get(off..off + suffix_len as usize)
                .ok_or_else(|| ScrutariError::corrupted_msg("term suffix bounds"))?;
            off += suffix_len as usize;
            let mut term = Vec::with_capacity(prefix.len() + suffix.len());
            term.extend_from_slice(&prefix);
            term.extend_from_slice(suffix);
            let (docs_count, u1) = decode_var_u64(data, off);
            let (freq_minus, u2) = decode_var_u64(data, off + u1);
            let (d_doc, u3) = decode_var_u64(data, off + u1 + u2);
            let (d_pos, u4) = decode_var_u64(data, off + u1 + u2 + u3);
            let (d_pay, u5) = decode_var_u64(data, off + u1 + u2 + u3 + u4);
            let (d_skip_z, u6) = decode_var_u64(data, off + u1 + u2 + u3 + u4 + u5);
            if u6 == 0 {
                return Err(ScrutariError::corrupted_msg("term meta truncated"));
            }
            off += u1 + u2 + u3 + u4 + u5 + u6;
            acc.skip_start += crate::common::varint::zigzag_decode(d_skip_z);
            entries.push(TermEntry {
                term,
                meta: TermMeta {
                    docs_count: docs_count as u32,
                    freq_sum: freq_minus + docs_count,
                    doc_start: acc.doc_start + d_doc,
                    pos_start: acc.pos_start + d_pos,
                    pay_start: acc.pay_start + d_pay,
                    skip_start: acc.skip_start as u64,
                },
            });
            acc.doc_start += d_doc;
            acc.pos_start += d_pos;
            acc.pay_start += d_pay;
        }
        Ok((field_id, entries))
    }
}

/// 跨块 delta 锚点累计（读侧：块内首 term 的 delta 即绝对值）。
#[derive(Debug, Default, Clone, Copy)]
struct DecodedAnchors {
    doc_start: u64,
    pos_start: u64,
    pay_start: u64,
    /// skip_start 走 zigzag 有符号累计。
    skip_start: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directory::Directory as _;

    fn meta(docs: u32, freq_sum: u64, doc_start: u64, pos: u64, pay: u64, skip: u64) -> TermMeta {
        TermMeta {
            docs_count: docs,
            freq_sum,
            doc_start,
            pos_start: pos,
            pay_start: pay,
            skip_start: skip,
        }
    }

    #[test]
    fn test_terms_roundtrip() {
        let mut w = TermsFileWriter::new();
        let m1 = meta(3, 5, 0, 10, 20, 0);
        let m2 = meta(1, 1, 30, 40, 50, 60);
        let b0 = w.add_term(0, b"apple", &m1).unwrap();
        let b1 = w.add_term(0, b"banana", &m2).unwrap();
        let b2 = w.add_term(1, b"apple", &m1).unwrap();
        // finish 返回完整文件（含头尾）
        let file = w.finish().unwrap();

        let dir = crate::directory::MemoryDirectory::new();
        crate::formats::write_bytes(&dir, std::path::Path::new("t.trm"), &file).unwrap();
        let slice = dir.open_read(std::path::Path::new("t.trm")).unwrap();
        let r = TermsReader::open(&slice, true).unwrap();
        assert_eq!(r.num_blocks(), 2); // [apple, banana] + [apple(field1)]
        assert_eq!((b0, b1, b2), (0, 0, 1));

        let (fid, entries) = r.block(0).unwrap();
        assert_eq!(fid, 0);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].term, b"apple");
        assert_eq!(entries[0].meta, m1);
        assert_eq!(entries[1].term, b"banana");
        assert_eq!(entries[1].meta, m2);

        let (fid, entries) = r.block(1).unwrap();
        assert_eq!(fid, 1);
        assert_eq!(entries[0].meta, m1); // 第二块重新锚定（delta 绝对化正确）
        assert_eq!(entries[0].term, b"apple");
        let _ = fid;
    }

    #[test]
    fn test_terms_fs_directory_roundtrip() {
        // File 后端（read_at 路径）也须可用
        use tempfile::TempDir;
        let tmp = TempDir::new().unwrap();
        let dir = crate::directory::FsDirectory::new(tmp.path()).unwrap();
        let mut w = TermsFileWriter::new();
        let m = meta(1, 1, 0, 0, 0, 0);
        w.add_term(7, b"zebra", &m).unwrap();
        let bytes = w.finish().unwrap();
        crate::formats::write_bytes(&dir, std::path::Path::new("t2.trm"), &bytes).unwrap();
        let slice = dir.open_read(std::path::Path::new("t2.trm")).unwrap();
        let r = TermsReader::open(&slice, true).unwrap();
        let (fid, entries) = r.block(0).unwrap();
        assert_eq!(fid, 7);
        assert_eq!(entries[0].term, b"zebra");
        assert_eq!(entries[0].meta, m);
    }
}
