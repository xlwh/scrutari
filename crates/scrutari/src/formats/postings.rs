//! postings 文件格式 v1（`.doc` / `.pos` / `.pay`，设计决策 D3/D4）。
//!
//! 布局：
//! - `.doc`：按 term 分段；每 term 由 ≤128 docs 的块序列组成：
//!   `[u16 doc_count][u8 flags(bit0=块内存在 freq>1)][svbyte doc deltas][若 flags: svbyte freqs]`。
//!   delta base = 上一块末 doc（term 首块 base=0）。
//! - `.pos`：与 .doc 块 1:1 对齐：`[u16 doc_count][svbyte 位置 delta（per-doc restart）]`。
//! - `.pay`：1:1 对齐：`[u16 doc_count][svbyte: 每 occurrence (d_start,len)]`
//!   （d_start = start − prev_end，per-doc restart）。
//! - 每 term 块序列之后：skip 数组（单块 term 不写）：
//!   `[u32 num_blocks][entries: u32 last_doc, u64 doc_off, u64 pos_off, u32 max_freq]`。
//!   固定 stride（128 docs/块）+ 直接二分 seek（设计决策 D4）。
//! - 顺序推进终止条件：已解码 doc 数达到 `TermMeta.docs_count`（无需块计数元数据）。

use crate::common::bitpack;
use crate::common::checksum::crc32_extend;
use crate::common::varint::{
    decode_var_u32_slice, encode_var_u32, encode_var_u32_slice, skip_var_u32_slice,
};
use crate::directory::{FileSlice, IndexFileWriter};
use crate::error::{Result, ScrutariError};
use crate::formats::terms::TermMeta;
use crate::formats::{write_header, FileKind, FOOTER_MAGIC};

/// 每 doc 块的文档数上限。
pub const DOCS_PER_BLOCK: usize = 128;

/// skip 单条 entry 的字节数：last_doc(4) + doc_off(8) + pos_off(8) + pay_off(8)
/// + max_freq(4) + min_len(4)。
///
/// M10 block-max：`min_len` = 块内最小有效 doc 长度（norm 字节，0/缺失 → 1）。
/// 查询期块上界 `score_ub = boost·idf·core(max_freq, min_len)`——core 对
/// freq 单调增、对 len 单调减 → 严格上界；`ub ≤ θ` 即整块不可能有 doc
/// 严格超过 θ（θ 平局因 doc 升序 tie-break 也不可能进堆）→ 跳过。
pub const SKIP_ENTRY_LEN: usize = 36;

/// 块级剪枝结果（M7c 单 term top-k）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipPrune {
    /// 当前块 max_freq 仍可达 min_freq → 继续常规扫描（不得跳过其剩余 doc）。
    Continue,
    /// 已重定位到更优块（首 doc, freq）——调用方须消费该项。
    Repositioned(u32, u32),
    /// 剩余块均不可能达标 → 本段扫描可结束。
    Exhausted,
}

/// postings 流写入器（.doc/.pos/.pay 三流同步推进）。
pub struct PostingsWriter {
    doc_w: Box<dyn IndexFileWriter>,
    pos_w: Option<Box<dyn IndexFileWriter>>,
    pay_w: Option<Box<dyn IndexFileWriter>>,
    /// 各流 body 区增量 crc（footer 用）。
    doc_crc: u32,
    pos_crc: u32,
    pay_crc: u32,
    /// body 相对游标（header 之后从 0 计）。
    doc_cursor: u64,
    pos_cursor: u64,
    pay_cursor: u64,
    // per-term 状态
    term_doc_start: u64,
    term_pos_start: u64,
    term_pay_start: u64,
    block_base: u32,
    block_docs: Vec<u32>,
    block_freqs: Vec<u32>,
    block_pos: Vec<u32>,
    block_pay: Vec<(u32, u32)>,
    block_max_freq: u32,
    /// 当前块内最小有效 doc 长度（norm 字节语义，0/缺失计 1；u32::MAX =
    /// 块空/未喂入。M10 block-max：查询期块上界 core(max_freq, min_len)）。
    block_min_len: u32,
    /// (last_doc, doc_off, pos_off, pay_off, max_freq, min_len)。
    skip_entries: Vec<(u32, u64, u64, u64, u32, u32)>,
    has_pos: bool,
    has_off: bool,
    in_term: bool,
    doc_buf: Vec<u8>,
    pos_buf: Vec<u8>,
    pay_buf: Vec<u8>,
    vals_buf: Vec<u32>,
}

impl std::fmt::Debug for PostingsWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostingsWriter")
            .field("doc_cursor", &self.doc_cursor)
            .field("pos_cursor", &self.pos_cursor)
            .field("pay_cursor", &self.pay_cursor)
            .finish()
    }
}

impl PostingsWriter {
    /// 创建写入器；`pos_w`/`pay_w` 为 None 表示该字段无对应特征。
    ///
    /// 立即为各流写文件头；游标与 TermMeta 偏移均为 body 相对值。
    pub fn new(
        mut doc_w: Box<dyn IndexFileWriter>,
        mut pos_w: Option<Box<dyn IndexFileWriter>>,
        mut pay_w: Option<Box<dyn IndexFileWriter>>,
    ) -> Result<Self> {
        let mut hdr = Vec::with_capacity(crate::formats::HEADER_LEN);
        write_header(&mut hdr, FileKind::Docs, b"");
        doc_w.write(&hdr)?;
        if let Some(w) = pos_w.as_mut() {
            let mut h = Vec::with_capacity(crate::formats::HEADER_LEN);
            write_header(&mut h, FileKind::Positions, b"");
            w.write(&h)?;
        }
        if let Some(w) = pay_w.as_mut() {
            let mut h = Vec::with_capacity(crate::formats::HEADER_LEN);
            write_header(&mut h, FileKind::Pay, b"");
            w.write(&h)?;
        }
        Ok(PostingsWriter {
            doc_w,
            pos_w,
            pay_w,
            doc_crc: 0,
            pos_crc: 0,
            pay_crc: 0,
            doc_cursor: 0,
            pos_cursor: 0,
            pay_cursor: 0,
            term_doc_start: 0,
            term_pos_start: 0,
            term_pay_start: 0,
            block_base: 0,
            block_docs: Vec::with_capacity(DOCS_PER_BLOCK),
            block_freqs: Vec::with_capacity(DOCS_PER_BLOCK),
            block_pos: Vec::new(),
            block_pay: Vec::new(),
            block_max_freq: 0,
            block_min_len: u32::MAX,
            skip_entries: Vec::new(),
            has_pos: false,
            has_off: false,
            in_term: false,
            doc_buf: Vec::with_capacity(4 * 1024),
            pos_buf: Vec::with_capacity(2 * 1024),
            pay_buf: Vec::with_capacity(2 * 1024),
            vals_buf: Vec::new(),
        })
    }

    /// 写 .doc 流（更新游标与 body crc）。
    fn write_doc_bytes(
        w: &mut Box<dyn IndexFileWriter>,
        crc: &mut u32,
        cursor: &mut u64,
        bytes: &[u8],
    ) -> Result<()> {
        w.write(bytes)?;
        *crc = crc32_extend(*crc, bytes);
        *cursor += bytes.len() as u64;
        Ok(())
    }

    /// 开始一个新 term 的 postings 写入。
    pub fn begin_term(&mut self, has_pos: bool, has_off: bool) {
        assert!(!self.in_term, "begin_term called inside a term");
        self.in_term = true;
        self.has_pos = has_pos;
        self.has_off = has_off;
        self.term_doc_start = self.doc_cursor;
        self.term_pos_start = if has_pos { self.pos_cursor } else { 0 };
        self.term_pay_start = if has_off { self.pay_cursor } else { 0 };
        self.block_base = 0;
        self.block_docs.clear();
        self.block_freqs.clear();
        self.block_pos.clear();
        self.block_pay.clear();
        self.block_max_freq = 0;
        self.block_min_len = u32::MAX;
        self.skip_entries.clear();
    }

    /// 追加一个 doc（doc 升序）。
    ///
    /// `len` = 该 doc 的有效长度（norm 字节，0/缺失 → 1；无 norms 字段传 1）。
    /// M10 block-max：块内最小 len 进 skip entry（查询期块上界用）。
    pub fn add_doc(
        &mut self,
        doc: u32,
        freq: u32,
        len: u32,
        positions: &[u32],
        offsets: &[(u32, u32)],
    ) -> Result<()> {
        assert!(self.in_term, "add_doc outside term");
        if self.has_pos {
            assert_eq!(positions.len(), freq as usize, "positions must match freq");
        }
        if self.has_off {
            assert_eq!(offsets.len(), freq as usize, "offsets must match freq");
        }
        self.block_docs.push(doc);
        self.block_freqs.push(freq);
        self.block_max_freq = self.block_max_freq.max(freq);
        self.block_min_len = self.block_min_len.min(len.max(1));
        if self.has_pos {
            self.block_pos.extend_from_slice(positions);
        }
        if self.has_off {
            self.block_pay.extend_from_slice(offsets);
        }
        if self.block_docs.len() == DOCS_PER_BLOCK {
            self.flush_block()?;
        }
        Ok(())
    }

    /// flush 当前块（写三流 + skip entry）。
    fn flush_block(&mut self) -> Result<()> {
        if self.block_docs.is_empty() {
            return Ok(());
        }
        let doc_off = self.doc_cursor;
        let pos_off = self.pos_cursor;
        let pay_off = self.pay_cursor;
        let count = self.block_docs.len();

        // .doc：[u16 count][u8 flags(bit0=has_freq, bit1=全块 bitpacking)][payload]
        // 全块（128 docs）：[u8 doc_bits][bp sorted-delta docs][若 freq: u8 freq_bits][bp freqs]
        // 尾块（<128）：varint doc deltas + varint freqs（D3 定案，见 docs/bench/m2-codec.md）
        let has_freq_array = self.block_freqs.iter().any(|&f| f > 1);
        let is_full = count == DOCS_PER_BLOCK;
        self.doc_buf.clear();
        self.doc_buf
            .extend_from_slice(&(count as u16).to_le_bytes());
        self.doc_buf
            .push(if has_freq_array { 1 } else { 0 } | if is_full { 2 } else { 0 });
        if is_full {
            let bits = bitpack::block_num_bits_sorted(self.block_base, &self.block_docs);
            self.doc_buf.push(bits);
            bitpack::pack_block_sorted(bits, self.block_base, &self.block_docs, &mut self.doc_buf);
            if has_freq_array {
                let fbits = bitpack::block_num_bits(&self.block_freqs);
                self.doc_buf.push(fbits);
                bitpack::pack_block(fbits, &self.block_freqs, &mut self.doc_buf);
            }
        } else {
            let mut prev = self.block_base;
            for &d in &self.block_docs {
                encode_var_u32(&mut self.doc_buf, d.wrapping_sub(prev));
                prev = d;
            }
            if has_freq_array {
                encode_var_u32_slice(&self.block_freqs, &mut self.doc_buf);
            }
        }
        Self::write_doc_bytes(
            &mut self.doc_w,
            &mut self.doc_crc,
            &mut self.doc_cursor,
            &self.doc_buf,
        )?;

        // .pos：[u16 count][varint deltas per-doc restart]
        if self.has_pos {
            self.pos_buf.clear();
            self.pos_buf
                .extend_from_slice(&(count as u16).to_le_bytes());
            self.vals_buf.clear();
            let mut prev: u32 = 0;
            let mut doc_i = 0usize;
            let mut consumed_in_doc: u32 = 0;
            for &p in &self.block_pos {
                if consumed_in_doc == 0 {
                    prev = 0; // per-doc restart
                }
                self.vals_buf.push(p.wrapping_sub(prev));
                prev = p;
                consumed_in_doc += 1;
                if consumed_in_doc == self.block_freqs[doc_i] {
                    consumed_in_doc = 0;
                    doc_i += 1;
                }
            }
            encode_var_u32_slice(&self.vals_buf, &mut self.pos_buf);
            let w = self.pos_w.as_mut().expect("pos stream required");
            Self::write_doc_bytes(w, &mut self.pos_crc, &mut self.pos_cursor, &self.pos_buf)?;
        }

        // .pay：[u16 count][varint: 每 occurrence (d_start, len)]
        if self.has_off {
            self.pay_buf.clear();
            self.pay_buf
                .extend_from_slice(&(count as u16).to_le_bytes());
            self.vals_buf.clear();
            let mut prev_end: u32 = 0;
            let mut doc_i = 0usize;
            let mut consumed_in_doc: u32 = 0;
            for &(start, end) in &self.block_pay {
                if consumed_in_doc == 0 {
                    prev_end = 0; // per-doc restart
                }
                self.vals_buf.push(start.wrapping_sub(prev_end));
                self.vals_buf.push(end - start);
                prev_end = end;
                consumed_in_doc += 1;
                if consumed_in_doc == self.block_freqs[doc_i] {
                    consumed_in_doc = 0;
                    doc_i += 1;
                }
            }
            encode_var_u32_slice(&self.vals_buf, &mut self.pay_buf);
            let w = self.pay_w.as_mut().expect("pay stream required");
            Self::write_doc_bytes(w, &mut self.pay_crc, &mut self.pay_cursor, &self.pay_buf)?;
        }

        self.skip_entries.push((
            *self.block_docs.last().expect("non-empty block"),
            doc_off,
            pos_off,
            pay_off,
            self.block_max_freq,
            self.block_min_len.max(1),
        ));
        self.block_base = *self.block_docs.last().expect("non-empty block");
        self.block_docs.clear();
        self.block_freqs.clear();
        self.block_pos.clear();
        self.block_pay.clear();
        self.block_max_freq = 0;
        self.block_min_len = u32::MAX;
        Ok(())
    }

    /// 结束当前 term：flush 尾块 + 写 skip 数组（>1 块时）；返回 TermMeta。
    ///
    /// `docs_count`/`freq_sum` 由调用方传入（PostingBuf 已知）。
    pub fn end_term(&mut self, docs_count: u32, freq_sum: u64) -> Result<TermMeta> {
        assert!(self.in_term, "end_term outside term");
        self.flush_block()?;
        let skip_start = if self.skip_entries.len() > 1 {
            let mut arr = Vec::with_capacity(4 + self.skip_entries.len() * SKIP_ENTRY_LEN);
            arr.extend_from_slice(&(self.skip_entries.len() as u32).to_le_bytes());
            for (last_doc, doc_off, pos_off, pay_off, max_freq, min_len) in &self.skip_entries {
                arr.extend_from_slice(&last_doc.to_le_bytes());
                arr.extend_from_slice(&doc_off.to_le_bytes());
                arr.extend_from_slice(&pos_off.to_le_bytes());
                arr.extend_from_slice(&pay_off.to_le_bytes());
                arr.extend_from_slice(&max_freq.to_le_bytes());
                arr.extend_from_slice(&min_len.to_le_bytes());
            }
            let at = self.doc_cursor;
            Self::write_doc_bytes(
                &mut self.doc_w,
                &mut self.doc_crc,
                &mut self.doc_cursor,
                &arr,
            )?;
            at
        } else {
            0
        };
        self.in_term = false;
        Ok(TermMeta {
            docs_count,
            freq_sum,
            doc_start: self.term_doc_start,
            pos_start: self.term_pos_start,
            pay_start: self.term_pay_start,
            skip_start,
        })
    }

    /// 结束全部流（写 footer 并 fsync 落盘）。
    pub fn finish(mut self) -> Result<()> {
        let mut foot = [0u8; 8];
        foot[0..4].copy_from_slice(&FOOTER_MAGIC.to_le_bytes());
        foot[4..8].copy_from_slice(&self.doc_crc.to_le_bytes());
        self.doc_w.write(&foot)?;
        self.doc_w.finish()?;
        if let Some(mut w) = self.pos_w {
            foot[4..8].copy_from_slice(&self.pos_crc.to_le_bytes());
            w.write(&foot)?;
            w.finish()?;
        }
        if let Some(mut w) = self.pay_w {
            foot[4..8].copy_from_slice(&self.pay_crc.to_le_bytes());
            w.write(&foot)?;
            w.finish()?;
        }
        Ok(())
    }
}

/// 定长字节窗口：在 FileSlice 上按需读取绝对区间（M2 用 read_at；mmap 零拷贝优化留 M7）。
#[derive(Debug)]
pub struct ByteWindow<'s> {
    slice: &'s FileSlice,
    /// 零拷贝后端（Mmap/Memory）：ensure 退化为边界检查，view 直接映射内存
    /// （M10：perf 实证 256KB 窗口重载的 memset+memcpy 为 and/or4/prefix
    /// 第一热点 ~30%——mmap 下逐块整窗拷贝纯属浪费）。
    raw: bool,
    buf: Vec<u8>,
    win_start: u64,
    win_len: usize,
    /// P10：单次窗口读取上限（按 term 规模估计；默认 WINDOW_SIZE）。
    /// 原实现固定读 256KB：merge 中大量 1~10 doc 的 term（pk/num/price）
    /// 每 term 都 pread+清零 256KB → 内存放大 1e4 倍（perf：_copy_to_iter
    /// 20.6% + memset 7.4%）。按 meta 估计流大小后读放大消除。
    cap: usize,
}

/// 窗口默认容量。
const WINDOW_SIZE: usize = 256 * 1024;

impl<'s> ByteWindow<'s> {
    /// 创建窗口。
    pub fn new(slice: &'s FileSlice) -> Self {
        use crate::directory::DataBackend;
        let raw = !matches!(slice.backend(), DataBackend::File(_));
        ByteWindow {
            slice,
            raw,
            buf: Vec::new(),
            win_start: 0,
            win_len: 0,
            cap: WINDOW_SIZE,
        }
    }

    /// P10：带读取上限的窗口（`cap` 按 term 流字节数估计，上限 WINDOW_SIZE）。
    pub fn with_cap(slice: &'s FileSlice, cap: usize) -> Self {
        let mut w = Self::new(slice);
        w.cap = cap.clamp(256, WINDOW_SIZE);
        w
    }

    /// 确保绝对区间 [off, off+len) 可读；成功后可用 [`view`](Self::view) 读取。
    pub fn ensure(&mut self, off: u64, len: usize) -> Result<()> {
        let avail = self.slice.len();
        if off + len as u64 > avail {
            return Err(ScrutariError::corrupted_msg(format!(
                "postings read out of bounds: {off}+{len} > {avail}"
            )));
        }
        if self.raw {
            return Ok(()); // 零拷贝：view 直读映射内存
        }
        if off >= self.win_start && (off + len as u64) <= (self.win_start + self.win_len as u64) {
            return Ok(());
        }
        let want = len.max(self.cap).min((avail - off) as usize);
        if self.buf.len() < want {
            self.buf.resize(want, 0); // 仅扩容时清零一次（避免每次重载 memset）
        }
        self.slice.read_at(off, &mut self.buf[..want])?;
        self.win_start = off;
        self.win_len = want;
        Ok(())
    }

    /// 读取已 ensure 的区间视图（零拷贝后端返回映射内存切片）。
    pub fn view(&self, off: u64, len: usize) -> &[u8] {
        if self.raw {
            return self
                .slice
                .zero_copy(off, len)
                .expect("ensure validated bounds");
        }
        let a = (off - self.win_start) as usize;
        &self.buf[a..a + len]
    }
}

/// postings 读取迭代器（单 term）。
#[derive(Debug)]
pub struct PostingsIter<'s> {
    doc_w: ByteWindow<'s>,
    pos_w: Option<ByteWindow<'s>>,
    pay_w: Option<ByteWindow<'s>>,
    meta: TermMeta,
    has_pos: bool,
    has_off: bool,
    /// 下一待解码块在 .doc 中的绝对偏移。
    doc_cur: u64,
    pos_cur: u64,
    pay_cur: u64,
    block_base: u32,
    docs: Vec<u32>,
    freqs: Vec<u32>,
    bi: usize,
    /// 当前块绝对位置（per-doc restart 还原后）。
    block_pos: Vec<u32>,
    block_pos_start: Vec<usize>,
    block_off: Vec<(u32, u32)>,
    block_off_start: Vec<usize>,
    /// 解码 scratch（M10：跨块复用，消除每块 6+ 次堆分配——perf 实证
    /// decode_next_block 为 and/phrase/term 第一热点且内联 Vec push 分配）。
    scratch: Vec<u32>,
    /// pos/pay varint 解码 scratch（occ_total 上界复用）。
    scratch_occ: Vec<u32>,
    /// 已解码的 doc 总数（跨块累计，顺序推进终止条件）。
    docs_decoded: usize,
    done: bool,
    /// 当前 doc 在块内的下标与 freq（P5 惰性 pos/pay：range 延迟到访问时计算）。
    cur_bi: usize,
    cur_freq: u32,
    /// 当前块 pos/pay 尚未解码（P5）：仅记录了块在流中的起始偏移。
    pos_pending: bool,
    pay_pending: bool,
    pos_block_off: u64,
    pay_block_off: u64,
    /// P12：skip 数组整块缓存（首次 seek/skip 读入；原每次二分 read_skip_entry
    /// 都借 doc 窗口 ensure，在 doc 块区与 skip 区之间来回 pread 抖动）。
    skip_arr: Option<Vec<u8>>,
}

impl<'s> PostingsIter<'s> {
    /// 创建迭代器。
    pub fn new(
        doc_slice: &'s FileSlice,
        pos_slice: Option<&'s FileSlice>,
        pay_slice: Option<&'s FileSlice>,
        meta: TermMeta,
        has_pos: bool,
        has_off: bool,
    ) -> Self {
        // P10：按 term 元数据估计三流字节数，作为窗口读取上限（消除小 term
        // 每次 pread/清零 256KB 的放大；大 term 仍用完整 256KB 窗口顺序读）
        let nblocks = (meta.docs_count as usize).div_ceil(DOCS_PER_BLOCK);
        let doc_cap = (meta.docs_count as usize) * 3 + nblocks * 64 + 256;
        let pos_cap = (meta.freq_sum as usize) * 2 + nblocks * 64 + 256;
        let pay_cap = (meta.freq_sum as usize) * 5 + nblocks * 64 + 256;
        PostingsIter {
            doc_w: ByteWindow::with_cap(doc_slice, doc_cap),
            pos_w: pos_slice.map(|s| ByteWindow::with_cap(s, pos_cap)),
            pay_w: pay_slice.map(|s| ByteWindow::with_cap(s, pay_cap)),
            meta,
            has_pos,
            has_off,
            doc_cur: meta.doc_start,
            pos_cur: meta.pos_start,
            pay_cur: meta.pay_start,
            block_base: 0,
            docs: Vec::new(),
            freqs: Vec::new(),
            bi: 0,
            block_pos: Vec::new(),
            block_pos_start: Vec::new(),
            block_off: Vec::new(),
            block_off_start: Vec::new(),
            scratch: Vec::new(),
            scratch_occ: Vec::new(),
            docs_decoded: 0,
            done: false,
            cur_bi: 0,
            cur_freq: 0,
            pos_pending: false,
            pay_pending: false,
            pos_block_off: 0,
            pay_block_off: 0,
            skip_arr: None,
        }
    }

    /// 解码 .doc 下一块（并并行解码 pos/pay 块）。
    /// 返回 false 表示该 term 的 doc 已全部解码（终止条件：累计 docs 达 docs_count）。
    ///
    /// M10：全部解码缓冲跨块复用（scratch/take+swap），窗口视图均在下一次
    /// ensure 之前立即消费（无需 to_vec 拷贝）；perf 实证本函数为
    /// and/phrase/term 查询第一热点且内联 Vec 分配。
    fn decode_next_block(&mut self) -> Result<bool> {
        let docs_left = self.meta.docs_count as usize - self.docs_decoded;
        if docs_left == 0 {
            self.done = true;
            return Ok(false);
        }
        self.doc_w.ensure(self.doc_cur, 3)?;
        let (count, flags) = {
            let hdr = self.doc_w.view(self.doc_cur, 3);
            (u16::from_le_bytes([hdr[0], hdr[1]]) as usize, hdr[2])
        };
        let has_freq_array = flags & 1 != 0;
        let is_full = flags & 2 != 0; // D3：全块 bitpacking，尾块 varint
        debug_assert!(count > 0 && count <= DOCS_PER_BLOCK && count <= docs_left);
        let data_start = self.doc_cur + 3;

        // docs/freqs：take 复用（首次解码后不再分配）
        let mut docs = std::mem::take(&mut self.docs);
        docs.clear();
        let mut freqs = std::mem::take(&mut self.freqs);
        freqs.clear();
        freqs.resize(count, 1u32);
        let mut block_len: usize = 3;
        if is_full {
            // [u8 doc_bits][bp sorted-delta packed docs]
            self.doc_w.ensure(data_start, 1)?;
            let bits = self.doc_w.view(data_start, 1)[0];
            let packed_len = (DOCS_PER_BLOCK * bits as usize).div_ceil(8);
            let avail = (self.doc_w.slice_len() - data_start - 1) as usize;
            let want = packed_len.min(avail);
            self.doc_w.ensure(data_start + 1, want)?;
            let mut chunk = std::mem::take(&mut self.scratch);
            chunk.clear();
            chunk.resize(DOCS_PER_BLOCK, 0u32);
            {
                let data = self.doc_w.view(data_start + 1, want);
                bitpack::unpack_block_sorted(bits, self.block_base, data, &mut chunk);
            }
            block_len += 1 + packed_len;
            // swap：self.docs = 解码结果；scratch = 旧 docs 缓冲（复用）
            std::mem::swap(&mut chunk, &mut docs);
            self.scratch = chunk;
        } else {
            // 尾块：varint delta（base = block_base）
            let avail = (self.doc_w.slice_len() - data_start) as usize;
            let want = (count * 5 + 8).min(avail);
            self.doc_w.ensure(data_start, want)?;
            docs.resize(count, 0u32);
            let used;
            {
                let data = self.doc_w.view(data_start, want);
                used = decode_var_u32_slice(data, count, &mut docs);
            }
            debug_assert_ne!(used, usize::MAX, "varint tail decode failed");
            let mut prev = self.block_base;
            for d in docs.iter_mut() {
                *d = prev.wrapping_add(*d);
                prev = *d;
            }
            block_len += used;
        }
        if has_freq_array {
            let f_off = data_start + (block_len - 3) as u64;
            if is_full {
                self.doc_w.ensure(f_off, 1)?;
                let fbits = self.doc_w.view(f_off, 1)[0];
                let packed_len = (DOCS_PER_BLOCK * fbits as usize).div_ceil(8);
                let avail = (self.doc_w.slice_len() - f_off - 1) as usize;
                let want = packed_len.min(avail);
                self.doc_w.ensure(f_off + 1, want)?;
                freqs.resize(DOCS_PER_BLOCK, 1u32);
                {
                    let data = self.doc_w.view(f_off + 1, want);
                    bitpack::unpack_block(fbits, data, &mut freqs);
                }
                block_len += 1 + packed_len;
            } else {
                let avail = (self.doc_w.slice_len() - f_off) as usize;
                let want = (count * 5 + 8).min(avail);
                self.doc_w.ensure(f_off, want)?;
                {
                    let data = self.doc_w.view(f_off, want);
                    let used = decode_var_u32_slice(data, count, &mut freqs);
                    debug_assert_ne!(used, usize::MAX, "varint freq tail decode failed");
                    block_len += used;
                }
            }
        }
        // pos 块（与 doc 块 1:1）：P5 惰性解码——只扫描 varint 求块长跳过，
        // 实际解码推迟到 positions() 首次访问（打分/合取/并集路径从不读位置）。
        if self.has_pos {
            let occ_total: usize = freqs.iter().map(|&f| f as usize).sum();
            let pw = self.pos_w.as_mut().expect("pos window");
            pw.ensure(self.pos_cur, 2)?;
            let occ_avail = (pw.slice_len() - self.pos_cur - 2) as usize;
            let want = (occ_total * 5 + 8).min(occ_avail);
            pw.ensure(self.pos_cur + 2, want)?;
            let used;
            {
                let data = pw.view(self.pos_cur + 2, want);
                used = skip_var_u32_slice(data, occ_total);
            }
            debug_assert_ne!(used, usize::MAX, "pos skip failed");
            if used == usize::MAX {
                self.done = true;
                return Ok(false);
            }
            self.pos_block_off = self.pos_cur;
            self.pos_pending = true;
            self.pos_cur += (2 + used) as u64;
        }
        // pay 块（与 doc 块 1:1）：同 pos，惰性解码。
        if self.has_off {
            let occ_total: usize = freqs.iter().map(|&f| f as usize).sum();
            let pw = self.pay_w.as_mut().expect("pay window");
            pw.ensure(self.pay_cur, 2)?;
            let occ_avail = (pw.slice_len() - self.pay_cur - 2) as usize;
            let want = (occ_total * 2 * 5 + 8).min(occ_avail);
            pw.ensure(self.pay_cur + 2, want)?;
            let used;
            {
                let data = pw.view(self.pay_cur + 2, want);
                used = skip_var_u32_slice(data, occ_total * 2);
            }
            debug_assert_ne!(used, usize::MAX, "pay skip failed");
            if used == usize::MAX {
                self.done = true;
                return Ok(false);
            }
            self.pay_block_off = self.pay_cur;
            self.pay_pending = true;
            self.pay_cur += (2 + used) as u64;
        }
        self.docs = docs;
        self.freqs = freqs;
        self.bi = 0;
        self.docs_decoded += count;
        self.doc_cur += block_len as u64;
        self.block_base = *self.docs.last().expect("non-empty block");
        Ok(true)
    }

    /// 前进到下一个 doc。
    ///
    /// 解码错误被视为流耗尽（索引由本引擎写出，格式可信；损坏文件由 checksum 兜底）。
    pub fn advance(&mut self) -> Option<(u32, u32)> {
        if self.bi >= self.docs.len() {
            match self.decode_next_block() {
                Ok(true) => {}
                _ => return None,
            }
        }
        let bi = self.bi;
        let doc = self.docs[bi];
        let freq = self.freqs[bi];
        self.cur_bi = bi;
        self.cur_freq = freq;
        self.bi += 1;
        Some((doc, freq))
    }

    /// seek 到首个 ≥ target 的 doc（skip 数组二分）。
    ///
    /// 返回 `(doc, freq)`；target 超过 term 最后 doc 时返回 None。
    ///
    /// M10 块内快路径：target 落在**当前已解码块的未消费区间**内时直接扫描
    /// （免 skip 二分 + 免块重解码）——Conjunction follower 对同一 follower
    /// 的连续 seek 大多落在同一块（perf 实证 decode_next_block 为 and/
    /// phrase 第一热点）。仅对前向单调 target 启用（`target > 已消费末位`），
    /// 保证与全路径语义完全一致；其余情形回落原路径。
    pub fn seek(&mut self, target: u32) -> Result<Option<(u32, u32)>> {
        if !self.done && !self.docs.is_empty() {
            let last = *self.docs.last().expect("non-empty block");
            let consumed_ok = self.bi == 0 || target > self.docs[self.bi - 1];
            if target <= last && consumed_ok {
                let from = self.bi;
                // 线性扫描（实证优于二分：conj follower seek 为短程前向，
                // 下一命中通常 1-3 步内；二分 7 步分支预测差，A/B +8%）
                if let Some(idx) = self.docs[from..].iter().position(|&d| d >= target) {
                    self.bi = from + idx;
                    let bi = self.bi;
                    let doc = self.docs[bi];
                    let freq = self.freqs[bi];
                    self.cur_bi = bi;
                    self.cur_freq = freq;
                    self.bi += 1;
                    return Ok(Some((doc, freq)));
                }
            }
        }
        if self.meta.skip_start == 0 {
            // 单块：重置后直接解码首块
            self.bi = 0;
            self.docs.clear();
            self.done = false;
            self.docs_decoded = 0;
            self.block_base = 0;
            self.doc_cur = self.meta.doc_start;
            self.pos_cur = self.meta.pos_start;
            self.pay_cur = self.meta.pay_start;
            self.decode_next_block()?;
            return Ok(self.scan_block(target));
        }
        // 读取 skip 数组（P12：整块缓存，首次读入后零窗口切换）
        let num_blocks = self.ensure_skip_arr()?;
        // 二分：首个 last_doc >= target 的块
        let mut lo = 0usize;
        let mut hi = num_blocks;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let e = self.read_skip_entry(0, mid);
            if e.0 >= target {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        if lo == num_blocks {
            self.done = true;
            return Ok(None);
        }
        let entry = self.read_skip_entry(0, lo);
        let base = if lo == 0 {
            0
        } else {
            self.read_skip_entry(0, lo - 1).0
        };
        self.block_base = base;
        self.doc_cur = entry.1;
        self.pos_cur = entry.2;
        self.pay_cur = entry.3;
        self.bi = 0;
        self.docs.clear();
        self.done = false;
        self.docs_decoded = lo * DOCS_PER_BLOCK;
        self.decode_next_block()?;
        Ok(self.scan_block(target))
    }

    /// 在当前已解码块中定位首个 ≥ target 的 doc（二分：docs 升序）。
    fn scan_block(&mut self, target: u32) -> Option<(u32, u32)> {
        let idx = self.docs.partition_point(|&d| d < target);
        if idx >= self.docs.len() {
            return None;
        }
        self.bi = idx;
        let bi = idx;
        let doc = self.docs[bi];
        let freq = self.freqs[bi];
        self.cur_bi = bi;
        self.cur_freq = freq;
        self.bi += 1;
        Some((doc, freq))
    }

    /// skip 块级剪枝（M7c 单 term top-k θ 剪枝）。
    ///
    /// - **当前块** max_freq ≥ min_freq → `Continue`（其剩余 doc 仍可能达标，
    ///   不得跳过——这是剪枝正确性的关键）；
    /// - 否则线性扫（max_freq 非单调）首个「首 doc > cur_doc 且
    ///   max_freq ≥ min_freq」的块并 seek 到其首 doc → `Repositioned`；
    /// - 无此类块 → `Exhausted`（本段剩余不可能达标）。
    ///
    /// 单块 term（无 skip）：max_freq 上界 = freq_sum。
    /// θ 块剪枝（M10 block-max score 版）：跳到首个**块分数上界可能 > θ** 的块。
    ///
    /// `ub_of(max_freq, min_len)` 由调用方注入（打分器语义闭包——postings 层
    /// 不依赖 search；调用方按 ScorerKind 组装 boost·idf·core(f, len)，core
    /// 对 f 单调增、对 len 单调减 → ub ≥ 块内任何 doc 实际分数（严格））。
    /// `ub ≤ θ` 的整块不可能进堆：分数 == θ 的平局 doc 因 doc 升序
    /// tie-break（剩余 doc 恒大于已入堆 doc）同样不可能。
    ///
    /// 相比 M7c 的 freq 阈值版（min_freq_for_theta 数学逆推 + 严格阈值）：
    /// ①可证正确（无 x/ceil/floor 推导，无"freq == ceil(x) 被 ceil+1 错跳"
    /// 的过剪缺陷）；②更精确（高频但 norm 差的块也能跳）；③skip 只存
    /// (max_freq, min_len) 原始量，与打分器/avg 解耦。
    ///
    /// 返回：Continue（当前块剩余仍有可达）/ Repositioned(块首命中) /
    /// Exhausted（剩余全部块 ub ≤ θ）。
    pub fn skip_to_min_score(
        &mut self,
        cur_doc: u32,
        theta: f32,
        ub_of: &dyn Fn(u32, u32) -> f32,
    ) -> Result<SkipPrune> {
        if self.done {
            return Ok(SkipPrune::Exhausted);
        }
        if self.meta.skip_start == 0 {
            // 单块（≤128 docs）：无逐块元数据——保守 Continue（整块代价小）
            return Ok(SkipPrune::Continue);
        }
        let num_blocks = self.ensure_skip_arr()?;
        // 当前块下标 = 已解码 doc 总数 − 当前块内 doc 数，再除块长
        let cur_block = (self.docs_decoded - self.docs.len()) / DOCS_PER_BLOCK;
        if cur_block < num_blocks {
            let e = self.read_skip_entry(0, cur_block);
            if ub_of(e.4, e.5) > theta {
                return Ok(SkipPrune::Continue);
            }
        }
        let mut prev_last = 0u32;
        for idx in 0..num_blocks {
            let e = self.read_skip_entry(0, idx);
            let first = if idx == 0 { 0 } else { prev_last + 1 };
            prev_last = e.0;
            if first <= cur_doc {
                continue; // 已消费（含当前块：其 ub 已查过）
            }
            if ub_of(e.4, e.5) > theta {
                self.seek(first)?;
                return Ok(match self.scan_cur() {
                    Some((d, f)) => SkipPrune::Repositioned(d, f),
                    None => SkipPrune::Exhausted,
                });
            }
        }
        Ok(SkipPrune::Exhausted)
    }

    /// 当前定位项（seek 后可取；未定位返回 None）。
    fn scan_cur(&self) -> Option<(u32, u32)> {
        if self.bi == 0 || self.docs.is_empty() {
            return None;
        }
        let i = self.bi - 1;
        self.docs.get(i).map(|&d| (d, self.freqs[i]))
    }

    /// P12：把整张 skip 数组一次读入 `skip_arr`（缓存），返回块数。
    ///
    /// 原实现每次 `read_skip_entry` 都在 doc 窗口上 `ensure(at, 36)`：seek 的
    /// 二分循环反复把窗口在 doc 块区与文件尾部 skip 区之间来回切（fs 下每切
    /// 一次 = 一次 pread）。缓存后每个迭代器最多一次 skip 区读取。
    fn ensure_skip_arr(&mut self) -> Result<usize> {
        if self.skip_arr.is_none() {
            let n_off = self.meta.skip_start;
            self.doc_w.ensure(n_off, 4)?;
            let num = {
                let hdr = self.doc_w.view(n_off, 4);
                u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize
            };
            let total = 4 + num * SKIP_ENTRY_LEN;
            self.doc_w.ensure(n_off, total)?;
            self.skip_arr = Some(self.doc_w.view(n_off, total).to_vec());
        }
        let arr = self.skip_arr.as_deref().unwrap_or(&[]);
        Ok(u32::from_le_bytes([
            *arr.first().unwrap_or(&0),
            *arr.get(1).unwrap_or(&0),
            *arr.get(2).unwrap_or(&0),
            *arr.get(3).unwrap_or(&0),
        ]) as usize)
    }

    fn read_skip_entry(&mut self, _skip_off: u64, idx: usize) -> (u32, u64, u64, u64, u32, u32) {
        if let Err(_e) = self.ensure_skip_arr() {
            // 与旧实现一致：越界/损坏由调用侧 expect 兜底
        }
        let at = 4 + idx * SKIP_ENTRY_LEN;
        let v = self
            .skip_arr
            .as_deref()
            .and_then(|a| a.get(at..at + SKIP_ENTRY_LEN))
            .expect("skip entry in bounds");
        (
            u32::from_le_bytes([v[0], v[1], v[2], v[3]]),
            u64::from_le_bytes(v[4..12].try_into().expect("8 bytes")),
            u64::from_le_bytes(v[12..20].try_into().expect("8 bytes")),
            u64::from_le_bytes(v[20..28].try_into().expect("8 bytes")),
            u32::from_le_bytes([v[28], v[29], v[30], v[31]]),
            u32::from_le_bytes([v[32], v[33], v[34], v[35]]),
        )
    }

    /// 按需解码当前块的 pos 块（P5：首次 positions() 访问时调用）。
    ///
    /// P12：varint 直接解进 `block_pos`（复用缓冲），随后原地按 doc 分段做
    /// delta 前缀和；省掉 scratch_occ 中转与逐 occurrence push。
    fn decode_pos_block(&mut self) -> bool {
        if !self.pos_pending {
            return true;
        }
        let occ_total: usize = self.freqs.iter().map(|&f| f as usize).sum();
        let off = self.pos_block_off;
        let pw = self.pos_w.as_mut().expect("pos window");
        if pw.ensure(off, 2).is_err() {
            return false;
        }
        let occ_avail = (pw.slice_len() - off - 2) as usize;
        let want = (occ_total * 5 + 8).min(occ_avail);
        if pw.ensure(off + 2, want).is_err() {
            return false;
        }
        let mut pos = std::mem::take(&mut self.block_pos);
        pos.clear();
        pos.resize(occ_total, 0u32);
        let used;
        {
            let data = pw.view(off + 2, want);
            used = decode_var_u32_slice(data, occ_total, &mut pos);
        }
        if used == usize::MAX {
            self.block_pos = pos;
            return false;
        }
        self.block_pos_start.clear();
        let mut d = 0usize;
        for &f in &self.freqs {
            self.block_pos_start.push(d);
            let mut prev: u32 = 0; // per-doc restart（与写侧一致）
            let end = d + f as usize;
            for slot in pos[d..end].iter_mut() {
                let p = prev.wrapping_add(*slot);
                *slot = p;
                prev = p;
            }
            d = end;
        }
        self.block_pos = pos;
        self.pos_pending = false;
        true
    }

    /// 按需解码当前块的 pay 块（P5：首次 offsets() 访问时调用）。
    fn decode_pay_block(&mut self) -> bool {
        if !self.pay_pending {
            return true;
        }
        let occ_total: usize = self.freqs.iter().map(|&f| f as usize).sum();
        let off = self.pay_block_off;
        let pw = self.pay_w.as_mut().expect("pay window");
        if pw.ensure(off, 2).is_err() {
            return false;
        }
        let occ_avail = (pw.slice_len() - off - 2) as usize;
        let want = (occ_total * 2 * 5 + 8).min(occ_avail);
        if pw.ensure(off + 2, want).is_err() {
            return false;
        }
        let mut vals = std::mem::take(&mut self.scratch_occ);
        vals.clear();
        vals.resize(occ_total * 2, 0u32);
        let used;
        {
            let data = pw.view(off + 2, want);
            used = decode_var_u32_slice(data, occ_total * 2, &mut vals);
        }
        if used == usize::MAX {
            self.scratch_occ = vals;
            return false;
        }
        self.block_off.clear();
        self.block_off_start.clear();
        let mut v = 0usize;
        for &f in &self.freqs {
            self.block_off_start.push(self.block_off.len());
            let mut prev_end: u32 = 0; // per-doc restart（与写侧一致）
            for _ in 0..f {
                let start = prev_end.wrapping_add(vals[v]);
                let end = start + vals[v + 1];
                v += 2;
                self.block_off.push((start, end));
                prev_end = end;
            }
        }
        self.scratch_occ = vals;
        self.pay_pending = false;
        true
    }

    /// 当前 doc 的位置序列（须在 advance/seek 之后调用；P5 按需解码当前块）。
    pub fn positions(&mut self) -> Option<&[u32]> {
        if !self.has_pos {
            return None;
        }
        if self.pos_pending && !self.decode_pos_block() {
            return None;
        }
        let s = self.block_pos_start[self.cur_bi];
        Some(&self.block_pos[s..s + self.cur_freq as usize])
    }

    /// 当前 doc 的 offsets 序列（P5 按需解码当前块）。
    pub fn offsets(&mut self) -> Option<&[(u32, u32)]> {
        if !self.has_off {
            return None;
        }
        if self.pay_pending && !self.decode_pay_block() {
            return None;
        }
        let s = self.block_off_start[self.cur_bi];
        Some(&self.block_off[s..s + self.cur_freq as usize])
    }

    /// 同时取当前 doc 的 positions 与 offsets（merge 用：两切片分属不同字段，
    /// 可同时保持借用）。
    pub fn positions_and_offsets(&mut self) -> (Option<&[u32]>, Option<&[(u32, u32)]>) {
        if self.has_pos && self.pos_pending {
            self.decode_pos_block();
        }
        if self.has_off && self.pay_pending {
            self.decode_pay_block();
        }
        let p = if self.has_pos {
            let s = self.block_pos_start[self.cur_bi];
            Some(&self.block_pos[s..s + self.cur_freq as usize])
        } else {
            None
        };
        let o = if self.has_off {
            let s = self.block_off_start[self.cur_bi];
            Some(&self.block_off[s..s + self.cur_freq as usize])
        } else {
            None
        };
        (p, o)
    }

    /// term 元信息。
    pub fn meta(&self) -> &TermMeta {
        &self.meta
    }

    /// P9：当前已解码块的末 doc（无块返回 u32::MAX）。
    pub fn cur_block_last(&self) -> u32 {
        self.docs.last().copied().unwrap_or(u32::MAX)
    }

    /// P9：当前已解码块的块号（无块返回 usize::MAX）。
    pub fn cur_block_id(&self) -> usize {
        if self.docs.is_empty() {
            usize::MAX
        } else {
            (self.docs_decoded - self.docs.len()) / DOCS_PER_BLOCK
        }
    }

    /// P9：当前块的 `(max_freq, min_len)`（取自 skip 数组；单块 term 返回
    /// None，调用方用全局上界）。并集 block-max WAND 的块上界来源。
    pub fn cur_block_meta(&mut self) -> Option<(u32, u32)> {
        if self.meta.skip_start == 0 || self.docs.is_empty() {
            return None;
        }
        let blk = (self.docs_decoded - self.docs.len()) / DOCS_PER_BLOCK;
        let e = self.read_skip_entry(self.meta.skip_start, blk);
        Some((e.4, e.5))
    }
}

impl ByteWindow<'_> {
    /// 底层切片总长（钳制读取用）。
    pub fn slice_len(&self) -> u64 {
        self.slice.len()
    }
}
