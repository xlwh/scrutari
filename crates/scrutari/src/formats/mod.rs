//! 段磁盘格式 v1（设计文档 §4）。
//!
//! 所有二进制文件统一头尾：
//! - header：`[u32 magic][u8 format_ver][u8 file_kind][u32 header_len][payload]`
//! - footer：`[u32 footer_magic][u32 crc32c(body)]`（body = header 结束到 footer 前）

pub mod fastfield;
pub mod meta;
pub mod postings;
pub mod stored;
pub mod terms;

use crate::directory::FileSlice;
use crate::error::{Result, ScrutariError};

/// 文件头 magic（"SRCS"）。
pub const MAGIC: u32 = 0x5352_4353;
/// footer magic。
pub const FOOTER_MAGIC: u32 = 0xAC93_BCAD;
/// 当前格式版本。
pub const FORMAT_VER: u8 = 1;

/// 文件种类标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FileKind {
    /// 段元数据 JSON（不走二进制头尾）。
    Meta = 0,
    /// term blocks。
    Terms = 1,
    /// FST term index。
    FstIndex = 2,
    /// postings doc/freq 流。
    Docs = 3,
    /// postings position 流。
    Positions = 4,
    /// postings offsets/payload 流。
    Pay = 5,
    /// stored fields。
    Stored = 6,
    /// norms。
    Norms = 7,
    /// docs mask。
    Mask = 8,
    /// per-doc tick 列。
    Ticks = 9,
    /// fastfield 稠密数值列（D6）。
    Fastfield = 10,
    /// per-field 存在性位图（M5b）。
    Existence = 11,
}

pub const HEADER_LEN: usize = 4 + 1 + 1 + 4;

/// 写入统一文件头。
pub fn write_header(out: &mut Vec<u8>, kind: FileKind, header_payload: &[u8]) {
    out.reserve(HEADER_LEN + header_payload.len());
    out.extend_from_slice(&MAGIC.to_le_bytes());
    out.push(FORMAT_VER);
    out.push(kind as u8);
    out.extend_from_slice(&(header_payload.len() as u32).to_le_bytes());
    out.extend_from_slice(header_payload);
}

/// 追加统一文件尾（crc32c 覆盖 header 之后、footer 之前的全部字节）。
pub fn write_footer(out: &mut Vec<u8>, body_offset: usize) {
    let crc = crate::common::checksum::crc32(&out[body_offset..]);
    out.extend_from_slice(&FOOTER_MAGIC.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
}

/// 校验文件头尾，返回 body 区间 `[body_start, body_end)`。
///
/// `verify` = true 时校验 crc32c（一次性全文件扫描）。
pub fn validate_file(
    slice: &FileSlice,
    expected_kind: FileKind,
    verify: bool,
) -> Result<(u64, u64)> {
    let len = slice.len() as usize;
    if len < HEADER_LEN + 8 {
        return Err(ScrutariError::corrupted(slice.path(), "file too short"));
    }
    let mut head = [0u8; HEADER_LEN];
    slice.read_at(0, &mut head)?;
    let magic = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
    if magic != MAGIC {
        return Err(ScrutariError::corrupted(slice.path(), "bad magic"));
    }
    if head[4] != FORMAT_VER {
        return Err(ScrutariError::corrupted(slice.path(), "bad format version"));
    }
    if head[5] != expected_kind as u8 {
        return Err(ScrutariError::corrupted(slice.path(), "bad file kind"));
    }
    let header_len = u32::from_le_bytes([head[6], head[7], head[8], head[9]]) as usize;
    let body_start = HEADER_LEN + header_len;
    if body_start + 8 > len {
        return Err(ScrutariError::corrupted(slice.path(), "bad header length"));
    }
    let body_end = len - 8;
    // footer 校验
    let mut foot = [0u8; 8];
    slice.read_at(body_end as u64, &mut foot)?;
    let fmag = u32::from_le_bytes([foot[0], foot[1], foot[2], foot[3]]);
    if fmag != FOOTER_MAGIC {
        return Err(ScrutariError::corrupted(slice.path(), "bad footer magic"));
    }
    if verify {
        // 分块校验，避免一次性大缓冲
        let mut crc: u32 = 0;
        const CHUNK: u64 = 1 << 20;
        let mut off = body_start as u64;
        while off < body_end as u64 {
            let n = CHUNK.min(body_end as u64 - off) as usize;
            let mut buf = vec![0u8; n];
            slice.read_at(off, &mut buf)?;
            crc = crate::common::checksum::crc32_extend(crc, &buf);
            off += n as u64;
        }
        let want = u32::from_le_bytes([foot[4], foot[5], foot[6], foot[7]]);
        if crc != want {
            return Err(ScrutariError::corrupted(slice.path(), "checksum mismatch"));
        }
    }
    Ok((body_start as u64, body_end as u64))
}

/// 打开文件并校验头尾，返回 body 零拷贝切片（仅 mmap/memory 后端）。
pub fn open_checked(slice: &FileSlice, expected_kind: FileKind, verify: bool) -> Result<&[u8]> {
    let (start, end) = validate_file(slice, expected_kind, verify)?;
    slice.zero_copy(start, (end - start) as usize)
}

/// 小工具：把 `Vec<u8>` 缓冲一次性写入目录文件。
pub fn write_bytes(
    dir: &dyn crate::directory::Directory,
    path: &std::path::Path,
    bytes: &[u8],
) -> Result<u64> {
    let mut w = dir.create_write(path)?;
    w.write(bytes)?;
    w.finish()
}

/// 组装完整文件字节（header + body + footer），测试与调试用。
pub fn with_header_footer(kind: FileKind, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + body.len() + 8);
    write_header(&mut out, kind, b"");
    let body_off = out.len();
    out.extend_from_slice(body);
    write_footer(&mut out, body_off);
    out
}
