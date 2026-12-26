//! fastfield：稠密数值 doc values（设计决策 D6）。
//!
//! 列类型 u32/u64/i64/f64/bool；块长 1024：
//! - u32 族（U32/Bool）：单 u32 流，BitPacker4x 逐块自适应位宽。
//! - u64 族（U64/I64-zigzag/F64-bits）：**lo/hi 双 u32 流打包**（bitpacking
//!   crate 仅支持 u32；hi 全零时位宽 0 不占字节，值 < 2^32 时零开销）。
//! - 尾块（<1024 值）varint 编码。
//!
//! 文件 `{seg}.ff{field_id}` 布局：
//! `header(Fastfield)` + `[type u8][doc_count u32][n_blocks u32]
//! [(n_blocks+1)×u64 块首 offset][packed blocks][tail_count u32][tail varints]` + footer。

use crate::common::varint::{encode_var_u32, encode_var_u64, zigzag_decode, zigzag_encode};
use crate::directory::FileSlice;
use crate::error::{Result, ScrutariError};
use crate::formats::{validate_file, FileKind};
use bitpacking::{BitPacker, BitPacker4x};

/// fastfield 块长（BitPacker4x 输入须为 128 的倍数：1024 = 8×128）。
pub const FF_BLOCK: usize = 1024;

/// 数值列类型（设计文档 D6：u32/u64/i64/f64/bool）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FFType {
    U32,
    U64,
    I64,
    F64,
    Bool,
}

impl FFType {
    /// 磁盘/元数据判别值。
    pub fn as_u8(self) -> u8 {
        match self {
            FFType::U32 => 1,
            FFType::U64 => 2,
            FFType::I64 => 3,
            FFType::F64 => 4,
            FFType::Bool => 5,
        }
    }

    /// 由判别值还原；非法值 → None。
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(FFType::U32),
            2 => Some(FFType::U64),
            3 => Some(FFType::I64),
            4 => Some(FFType::F64),
            5 => Some(FFType::Bool),
            _ => None,
        }
    }

    /// 是否为 u64 族编码（lo/hi 双 u32 流）。
    fn is_u64_family(self) -> bool {
        matches!(self, FFType::U64 | FFType::I64 | FFType::F64)
    }

    /// 该类型的零值。
    pub fn zero(self) -> FFValue {
        match self {
            FFType::U32 => FFValue::U32(0),
            FFType::U64 => FFValue::U64(0),
            FFType::I64 => FFValue::I64(0),
            FFType::F64 => FFValue::F64(0.0),
            FFType::Bool => FFValue::Bool(false),
        }
    }
}

/// 数值列单元值。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FFValue {
    U32(u32),
    U64(u64),
    I64(i64),
    F64(f64),
    Bool(bool),
}

impl FFValue {
    /// as f64（排序/统计辅助；bool → 0/1）。
    pub fn as_f64(self) -> f64 {
        match self {
            FFValue::U32(v) => v as f64,
            FFValue::U64(v) => v as f64,
            FFValue::I64(v) => v as f64,
            FFValue::F64(v) => v,
            FFValue::Bool(v) => v as u8 as f64,
        }
    }

    /// 统一内部 u64 表示（U32/Bool 零扩展、I64 zigzag、F64 bits）。
    pub fn as_u64(self) -> u64 {
        match self {
            FFValue::U32(v) => v as u64,
            FFValue::U64(v) => v,
            FFValue::I64(v) => zigzag_encode(v),
            FFValue::F64(v) => v.to_bits(),
            FFValue::Bool(v) => v as u64,
        }
    }
}

/// bitpacking 单 chunk 长度（BitPacker4x 一个块 = 128 整数，compress/decompress/
/// num_bits 均要求恰 128 长度输入）。
const BP_CHUNK: usize = BitPacker4x::BLOCK_LEN;

/// 打包一个 u32 块（1024 值，整块统一位宽）：`[bits u8][8×128 chunk packed]`；
/// bits=0 → 空数据。位宽 = 各 128-chunk 位宽最大值。
fn pack_u32_block(vals: &[u32], out: &mut Vec<u8>) {
    debug_assert_eq!(vals.len(), FF_BLOCK);
    let packer = BitPacker4x::new();
    let mut bits = 0u8;
    for chunk in vals.as_chunks::<BP_CHUNK>().0 {
        bits = bits.max(packer.num_bits(chunk));
    }
    out.push(bits);
    if bits > 0 {
        let mut buf = [0u8; BP_CHUNK * 4];
        for chunk in vals.as_chunks::<BP_CHUNK>().0 {
            let n = packer.compress(chunk, &mut buf, bits);
            out.extend_from_slice(&buf[..n]);
        }
    }
}

/// 解包一个 u32 块（1024 值）；返回消耗的字节数。`out` 须预置长度 1024。
fn unpack_u32_block(input: &[u8], out: &mut [u32]) -> usize {
    debug_assert_eq!(out.len(), FF_BLOCK);
    let bits = input[0];
    if bits == 0 {
        out.fill(0);
        return 1;
    }
    let packed_len = bits as usize * FF_BLOCK / 8;
    let packer = BitPacker4x::new();
    let mut off = 1;
    let per_chunk = packed_len / (FF_BLOCK / BP_CHUNK);
    for chunk in out.as_chunks_mut::<BP_CHUNK>().0 {
        packer.decompress(&input[off..off + per_chunk], chunk, bits);
        off += per_chunk;
    }
    1 + packed_len
}

/// fastfield 列写入器（顺序 push，finish 编码落盘字节）。
#[derive(Debug)]
pub struct FastFieldWriter {
    ff_type: FFType,
    /// 统一 u64 表示（U32/Bool 零扩展、I64 zigzag、F64 bits）。
    vals: Vec<u64>,
}

impl FastFieldWriter {
    /// 创建指定类型的列写入器。
    pub fn new(ff_type: FFType) -> Self {
        FastFieldWriter {
            ff_type,
            vals: Vec::new(),
        }
    }

    /// 顺序追加一个值。
    pub fn add(&mut self, value: FFValue) {
        self.vals.push(value.as_u64());
    }

    /// 直接追加内部 u64 表示（合并直拷路径避免类型转换往返）。
    pub fn add_raw(&mut self, raw: u64) {
        self.vals.push(raw);
    }

    /// 编码完整文件字节（含头尾）。
    pub fn finish(self) -> Vec<u8> {
        let n = self.vals.len();
        let n_full = n / FF_BLOCK;
        let tail = n % FF_BLOCK;

        // 编码全部块并记录块首相对偏移
        let mut blocks: Vec<u8> = Vec::new();
        let mut offs: Vec<u64> = Vec::with_capacity(n_full + 1);
        offs.push(0);
        let mut lo: Vec<u32> = vec![0u32; FF_BLOCK];
        let mut hi: Vec<u32> = vec![0u32; FF_BLOCK];
        for b in 0..n_full {
            let chunk = &self.vals[b * FF_BLOCK..(b + 1) * FF_BLOCK];
            if self.ff_type.is_u64_family() {
                for (i, &v) in chunk.iter().enumerate() {
                    lo[i] = v as u32;
                    hi[i] = (v >> 32) as u32;
                }
                pack_u32_block(&lo, &mut blocks);
                pack_u32_block(&hi, &mut blocks);
            } else {
                for (i, &v) in chunk.iter().enumerate() {
                    lo[i] = v as u32;
                }
                pack_u32_block(&lo, &mut blocks);
            }
            offs.push(blocks.len() as u64);
        }

        // 组装 body：type + doc_count + n_blocks + 块首索引 + blocks + 尾块
        let mut body = Vec::with_capacity(13 + offs.len() * 8 + blocks.len() + tail * 2 + 16);
        body.push(self.ff_type.as_u8());
        body.extend_from_slice(&(n as u32).to_le_bytes());
        body.extend_from_slice(&(n_full as u32).to_le_bytes());
        for off in &offs {
            body.extend_from_slice(&off.to_le_bytes());
        }
        body.extend_from_slice(&blocks);
        body.extend_from_slice(&(tail as u32).to_le_bytes());
        for &raw in &self.vals[n_full * FF_BLOCK..] {
            match self.ff_type {
                FFType::U32 | FFType::Bool => encode_var_u32(&mut body, raw as u32),
                FFType::U64 | FFType::F64 | FFType::I64 => encode_var_u64(&mut body, raw),
            };
        }
        let mut out = Vec::with_capacity(crate::formats::HEADER_LEN + body.len() + 8);
        crate::formats::write_header(&mut out, FileKind::Fastfield, b"");
        let body_off = out.len();
        out.extend_from_slice(&body);
        crate::formats::write_footer(&mut out, body_off);
        out
    }
}

/// P11：`get()` 的块/尾块缓存（最近两块原始字节 + 尾块解析值）。
///
/// 原实现每次 get 分配三个 Vec（block bytes + 2×4KB lo/hi）+ 整块解 1024
/// 值 + read_at；缓存原始块字节后命中时零 IO，且只解目标 128 值 chunk
/// （BitPacker4x 以 128 为独立解压单元 → 解压量 1/8）。尾块 varint 一次
/// 解析全缓存（原每个尾 doc 重读+从头解析）。
#[derive(Debug)]
struct FfGetCache {
    /// 最近读取块原始字节：[(block_idx, bytes); 2]，`cur` 指向最新。
    blocks: [(usize, Vec<u8>); 2],
    cur: usize,
    /// 尾块解析值（懒加载）。
    tail: Option<Vec<u64>>,
}

/// fastfield 只读列。
#[derive(Debug)]
pub struct FastFieldReader {
    slice: FileSlice,
    ff_type: FFType,
    doc_count: u32,
    n_blocks: u32,
    /// 块首相对偏移（blocks 区内）。
    offsets: Vec<u64>,
    blocks_start: u64,
    tail_start: u64,
    tail_count: u32,
    /// 文件 body 末尾（尾块 varint 区结束；一次读入避免逐字节 read_at）。
    tail_end: u64,
    /// P11：get() 热块/尾块缓存（P14：读写锁读多写少——命中路径只持读锁，
    /// 多线程并发 doc_value 无写锁竞争；写锁只在首读块/尾块时短暂持有）。
    cache: std::sync::RwLock<FfGetCache>,
}

impl FastFieldReader {
    /// 打开列（slice = 完整文件，内部校验头尾与 crc）。
    pub fn open(slice: FileSlice, verify: bool) -> Result<Self> {
        let (body_start, body_end) = validate_file(&slice, FileKind::Fastfield, verify)?;
        let mut head = [0u8; 9];
        slice.read_at(body_start, &mut head)?;
        let ff_type = FFType::from_u8(head[0])
            .ok_or_else(|| ScrutariError::corrupted(slice.path(), "bad ff_type"))?;
        let doc_count = u32::from_le_bytes([head[1], head[2], head[3], head[4]]);
        let n_blocks = u32::from_le_bytes([head[5], head[6], head[7], head[8]]);
        let index_bytes = (n_blocks as usize + 1) * 8;
        let idx_at = body_start + 9;
        let mut idx_buf = vec![0u8; index_bytes];
        slice.read_at(idx_at, &mut idx_buf)?;
        let mut offsets = Vec::with_capacity(n_blocks as usize + 1);
        for chunk in idx_buf.as_chunks::<8>().0 {
            offsets.push(u64::from_le_bytes(*chunk));
        }
        let blocks_start = idx_at + index_bytes as u64;
        let tail_start = blocks_start + offsets[n_blocks as usize];
        let mut tail_head = [0u8; 4];
        slice.read_at(tail_start, &mut tail_head)?;
        let tail_count = u32::from_le_bytes(tail_head);
        Ok(FastFieldReader {
            slice,
            ff_type,
            doc_count,
            n_blocks,
            offsets,
            blocks_start,
            tail_start,
            tail_count,
            tail_end: body_end,
            cache: std::sync::RwLock::new(FfGetCache {
                blocks: [(usize::MAX, Vec::new()), (usize::MAX, Vec::new())],
                cur: 0,
                tail: None,
            }),
        })
    }

    /// 尾块原始 varint 字节（一次读入）。
    fn read_tail_raw(&self) -> Result<Vec<u8>> {
        let start = self.tail_start + 4;
        if self.tail_end <= start {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; (self.tail_end - start) as usize];
        self.slice.read_at(start, &mut buf)?;
        Ok(buf)
    }

    /// 列类型。
    pub fn ff_type(&self) -> FFType {
        self.ff_type
    }

    /// 文档数（稠密列；越界读返回零值）。
    pub fn doc_count(&self) -> u32 {
        self.doc_count
    }

    /// 解码指定块到 `lo`/`hi`（u32 族仅用 lo）。返回块内值数。
    fn decode_block(&self, block: usize, lo: &mut [u32], hi: &mut [u32]) -> Result<()> {
        if self.ff_type.is_u64_family() {
            let head = self.block_head(block)?;
            let consumed_lo = unpack_u32_block(&head, lo);
            unpack_u32_block(&head[consumed_lo..], hi);
        } else {
            let head = self.block_head(block)?;
            unpack_u32_block(&head, lo);
            hi.fill(0);
        }
        Ok(())
    }

    /// 读取块的完整字节（bits + packed）。`offsets` 末项 = blocks 总长，
    /// 故任意块的结束 = blocks_start + offsets[block+1]。
    fn block_head(&self, block: usize) -> Result<Vec<u8>> {
        let start = self.blocks_start + self.offsets[block];
        let end = self.blocks_start + self.offsets[block + 1];
        let len = (end - start) as usize;
        let mut buf = vec![0u8; len];
        self.slice.read_at(start, &mut buf)?;
        Ok(buf)
    }

    /// P11：从块原始字节中只解目标值所在的 128 值 chunk，取内部 u64 表示。
    ///
    /// 块布局：u32 族 `[bits][8×chunk]`；u64 族 `lo 块 || hi 块`（各自带 bits）。
    /// BitPacker4x 的 chunk 为独立解压单元 → 只需读目标 chunk 的字节。
    fn raw_at_from_block(&self, block_bytes: &[u8], in_block: usize) -> Result<u64> {
        let chunk = in_block / BP_CHUNK;
        let idx = in_block % BP_CHUNK;
        let packer = BitPacker4x::new();
        let unpack_chunk = |stream: &[u8], bits: u8| -> Result<u32> {
            if bits == 0 {
                return Ok(0);
            }
            let per = (bits as usize * FF_BLOCK / 8) / (FF_BLOCK / BP_CHUNK);
            let off = 1 + chunk * per;
            let packed = stream
                .get(off..off + per)
                .ok_or_else(|| ScrutariError::corrupted_msg("ff chunk truncated"))?;
            let mut vals = [0u32; BP_CHUNK];
            packer.decompress(packed, &mut vals, bits);
            Ok(vals[idx])
        };
        let bits_lo = *block_bytes
            .first()
            .ok_or_else(|| ScrutariError::corrupted_msg("ff block truncated"))?;
        let lo = unpack_chunk(block_bytes, bits_lo)?;
        if self.ff_type.is_u64_family() {
            let lo_len = 1 + bits_lo as usize * FF_BLOCK / 8;
            let hi_stream = block_bytes
                .get(lo_len..)
                .ok_or_else(|| ScrutariError::corrupted_msg("ff hi stream truncated"))?;
            let bits_hi = *hi_stream
                .first()
                .ok_or_else(|| ScrutariError::corrupted_msg("ff hi block truncated"))?;
            let hi = unpack_chunk(hi_stream, bits_hi)?;
            Ok(((hi as u64) << 32) | lo as u64)
        } else {
            Ok(lo as u64)
        }
    }

    /// 读取 doc 的值（越界 = 零值，稠密语义）。
    ///
    /// P11：块字节 2 槽缓存（命中零 IO）+ 只解 128 值 chunk + 尾块解析值缓存。
    pub fn get(&self, doc: u32) -> Result<FFValue> {
        if doc >= self.doc_count {
            return Ok(self.ff_type.zero());
        }
        let d = doc as usize;
        let n_full = self.n_blocks as usize;
        if d < n_full * FF_BLOCK {
            let b = d / FF_BLOCK;
            let i = d % FF_BLOCK;
            // P14 快路径：读锁命中（多线程并发读无写锁竞争；不更新 LRU 顺序）
            {
                let cache = self.cache.read().unwrap_or_else(|p| p.into_inner());
                for slot in 0..2 {
                    if cache.blocks[slot].0 == b {
                        let raw = self.raw_at_from_block(&cache.blocks[slot].1, i)?;
                        drop(cache);
                        return Ok(self.decode_raw(raw));
                    }
                }
            }
            // miss：写锁加载（double-check，避免并发重复解码覆盖）
            let mut cache = self.cache.write().unwrap_or_else(|p| p.into_inner());
            let slot = if cache.blocks[cache.cur].0 == b {
                cache.cur
            } else if cache.blocks[1 - cache.cur].0 == b {
                cache.cur = 1 - cache.cur;
                cache.cur
            } else {
                let start = self.blocks_start + self.offsets[b];
                let end = self.blocks_start + self.offsets[b + 1];
                let len = (end - start) as usize;
                let slot = 1 - cache.cur;
                let buf = &mut cache.blocks[slot].1;
                buf.clear();
                buf.resize(len, 0);
                self.slice.read_at(start, buf)?;
                cache.blocks[slot].0 = b;
                cache.cur = slot;
                slot
            };
            let raw = self.raw_at_from_block(&cache.blocks[slot].1, i)?;
            drop(cache);
            Ok(self.decode_raw(raw))
        } else {
            // 尾块 varint：首次 get 解析全部尾值并缓存
            let idx = d - n_full * FF_BLOCK;
            let raw = {
                let cache = self.cache.read().unwrap_or_else(|p| p.into_inner());
                cache.tail.as_ref().and_then(|v| v.get(idx).copied())
            };
            let raw = match raw {
                Some(v) => v,
                None => {
                    let mut cache = self.cache.write().unwrap_or_else(|p| p.into_inner());
                    if cache.tail.is_none() {
                        let buf = self.read_tail_raw()?;
                        let mut vals = Vec::with_capacity(self.tail_count as usize);
                        let mut at = 0usize;
                        for _ in 0..self.tail_count {
                            let mut raw = 0u64;
                            let mut shift = 0u32;
                            loop {
                                let b = *buf.get(at).ok_or_else(|| {
                                    ScrutariError::corrupted_msg("ff tail truncated")
                                })?;
                                at += 1;
                                raw |= ((b & 0x7F) as u64) << shift;
                                if b & 0x80 == 0 {
                                    break;
                                }
                                shift += 7;
                            }
                            vals.push(raw);
                        }
                        cache.tail = Some(vals);
                    }
                    let raw = *cache
                        .tail
                        .as_ref()
                        .and_then(|v| v.get(idx))
                        .ok_or_else(|| ScrutariError::corrupted_msg("ff tail truncated"))?;
                    drop(cache);
                    raw
                }
            };
            Ok(self.decode_raw(raw))
        }
    }

    /// 内部 u64 表示 → 类型值。
    fn decode_raw(&self, raw: u64) -> FFValue {
        match self.ff_type {
            FFType::U32 => FFValue::U32(raw as u32),
            FFType::U64 => FFValue::U64(raw),
            FFType::I64 => FFValue::I64(zigzag_decode(raw)),
            FFType::F64 => FFValue::F64(f64::from_bits(raw)),
            FFType::Bool => FFValue::Bool(raw != 0),
        }
    }

    /// 顺序块访问（range 扫描等批量路径）：解块 `block` 的内部 u64 表示到
    /// `out`，返回块内有效值数。`block == n_blocks` 为尾块（varint 区）。
    /// u64 族 = (hi<<32)|lo。
    pub fn block_values(&self, block: usize, out: &mut [u64; FF_BLOCK]) -> Result<usize> {
        let n_blocks = self.n_blocks as usize;
        if block < n_blocks {
            let mut lo = vec![0u32; FF_BLOCK];
            let mut hi = vec![0u32; FF_BLOCK];
            self.decode_block(block, &mut lo, &mut hi)?;
            for (i, o) in out.iter_mut().enumerate() {
                *o = if self.ff_type.is_u64_family() {
                    ((hi[i] as u64) << 32) | lo[i] as u64
                } else {
                    lo[i] as u64
                };
            }
            Ok(FF_BLOCK)
        } else if block == n_blocks && self.tail_count > 0 {
            // 尾块：一次读入 tail 区后按 varint 解析
            let buf = self.read_tail_raw()?;
            let mut at = 0usize;
            let mut count = 0usize;
            while count < self.tail_count as usize && count < FF_BLOCK {
                let mut raw = 0u64;
                let mut shift = 0u32;
                loop {
                    let b = *buf
                        .get(at)
                        .ok_or_else(|| ScrutariError::corrupted_msg("ff tail truncated"))?;
                    at += 1;
                    raw |= ((b & 0x7F) as u64) << shift;
                    if b & 0x80 == 0 {
                        break;
                    }
                    shift += 7;
                }
                out[count] = raw;
                count += 1;
            }
            Ok(count)
        } else {
            Ok(0)
        }
    }
}

/// 顺序扫描全部值（合并/校验用；块顺序解包 + 尾块）。
pub fn iter_values(r: &FastFieldReader) -> Result<Vec<FFValue>> {
    let mut out = Vec::with_capacity(r.doc_count as usize);
    let n_full = r.n_blocks as usize;
    let mut lo = vec![0u32; FF_BLOCK];
    let mut hi = vec![0u32; FF_BLOCK];
    for b in 0..n_full {
        r.decode_block(b, &mut lo, &mut hi)?;
        for i in 0..FF_BLOCK {
            let raw = if r.ff_type.is_u64_family() {
                ((hi[i] as u64) << 32) | lo[i] as u64
            } else {
                lo[i] as u64
            };
            out.push(r.decode_raw(raw));
        }
    }
    if r.tail_count > 0 {
        let buf = r.read_tail_raw()?;
        let mut at = 0usize;
        for _ in 0..r.tail_count {
            let mut raw = 0u64;
            let mut shift = 0u32;
            loop {
                let b = *buf
                    .get(at)
                    .ok_or_else(|| ScrutariError::corrupted_msg("ff tail truncated"))?;
                at += 1;
                raw |= ((b & 0x7F) as u64) << shift;
                if b & 0x80 == 0 {
                    break;
                }
                shift += 7;
            }
            out.push(r.decode_raw(raw));
        }
    }
    Ok(out)
}

/// 内存目录测试切片（写入后读回）。
#[cfg(test)]
fn mem_slice(name: &str, bytes: Vec<u8>) -> FileSlice {
    use crate::directory::Directory as _;
    let dir = crate::directory::MemoryDirectory::new();
    crate::formats::write_bytes(&dir, std::path::Path::new(name), &bytes).unwrap();
    dir.open_read(std::path::Path::new(name)).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(t: FFType, vals: &[FFValue]) {
        let mut w = FastFieldWriter::new(t);
        for &v in vals {
            w.add(v);
        }
        let bytes = w.finish();
        let r = FastFieldReader::open(mem_slice("test.ff", bytes), false).unwrap();
        assert_eq!(r.doc_count() as usize, vals.len());
        assert_eq!(r.ff_type(), t);
        let got = iter_values(&r).unwrap();
        assert_eq!(got.len(), vals.len());
        for (i, (g, e)) in got.iter().zip(vals).enumerate() {
            assert_eq!(g, e, "type {t:?} idx {i}");
            assert_eq!(r.get(i as u32).unwrap(), *e, "type {t:?} doc {i}");
        }
    }

    #[test]
    fn test_fastfield_roundtrip_all_types() {
        roundtrip(
            FFType::U32,
            &[FFValue::U32(0), FFValue::U32(7), FFValue::U32(1 << 31)],
        );
        roundtrip(
            FFType::U64,
            &[
                FFValue::U64(0),
                FFValue::U64(u64::MAX),
                FFValue::U64(1 << 40),
            ],
        );
        roundtrip(
            FFType::I64,
            &[
                FFValue::I64(-5),
                FFValue::I64(0),
                FFValue::I64(i64::MAX),
                FFValue::I64(i64::MIN),
            ],
        );
        roundtrip(
            FFType::F64,
            &[
                FFValue::F64(-1.5),
                FFValue::F64(0.0),
                FFValue::F64(2.5),
                FFValue::F64(f64::MIN),
            ],
        );
        roundtrip(FFType::Bool, &[FFValue::Bool(true), FFValue::Bool(false)]);
    }

    #[test]
    fn test_fastfield_multi_blocks_and_tail() {
        // 2 全块 + 5 尾值
        let mut w = FastFieldWriter::new(FFType::U32);
        let vals: Vec<FFValue> = (0..FF_BLOCK * 2 + 5)
            .map(|i| FFValue::U32((i * 37 % 1_000_003) as u32))
            .collect();
        for v in &vals {
            w.add(*v);
        }
        let r = FastFieldReader::open(mem_slice("test.ff", w.finish()), false).unwrap();
        assert_eq!(r.n_blocks, 2);
        assert_eq!(r.tail_count, 5);
        for (i, e) in vals.iter().enumerate() {
            assert_eq!(r.get(i as u32).unwrap(), *e, "doc {i}");
        }
    }

    #[test]
    fn test_fastfield_empty_and_out_of_range() {
        let r = FastFieldReader::open(
            mem_slice("test.ff", FastFieldWriter::new(FFType::F64).finish()),
            false,
        )
        .unwrap();
        assert_eq!(r.doc_count, 0);
        assert_eq!(r.get(0).unwrap(), FFValue::F64(0.0));
    }

    #[test]
    fn test_fastfield_dense_zero_default() {
        let mut w = FastFieldWriter::new(FFType::U64);
        for _ in 0..3 {
            w.add(FFValue::U64(0));
        }
        w.add(FFValue::U64(42));
        let r = FastFieldReader::open(mem_slice("test.ff", w.finish()), false).unwrap();
        assert_eq!(r.get(3).unwrap(), FFValue::U64(42));
        assert_eq!(r.get(99).unwrap(), FFValue::U64(0)); // 越界 → 零值
    }

    #[test]
    fn test_fastfield_extremes_multi_block() {
        // 全块极端值（u32 全 1：bits=32）+ 尾块负 i64
        let mut w = FastFieldWriter::new(FFType::I64);
        let mut vals = Vec::new();
        for i in 0..FF_BLOCK * 2 + 3 {
            let v = match i % 4 {
                0 => i64::MIN + i as i64,
                1 => i64::MAX - i as i64,
                2 => -(i as i64),
                _ => i as i64,
            };
            vals.push(FFValue::I64(v));
            w.add(FFValue::I64(v));
        }
        let r = FastFieldReader::open(mem_slice("test.ff", w.finish()), false).unwrap();
        for (i, e) in vals.iter().enumerate() {
            assert_eq!(r.get(i as u32).unwrap(), *e, "doc {i}");
        }
    }
}
