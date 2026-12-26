//! 索引模块：字段特征、内存 invert 缓冲、段读写、索引级写入/读取（M3）。

pub mod index_meta;
pub mod index_reader;
pub mod index_writer;
pub mod merge;
pub mod segment_reader;
pub mod segment_writer;

pub use index_reader::{IndexReader, IndexState};
pub use index_writer::{IndexOptions, IndexWriter, WriterBatch};

use std::collections::HashMap;

/// P7：写路径字节 hasher（FxHash 变体，不用 SipHash）。
///
/// perf：`FieldBuf::terms` 的 SipHash(Vec<u8>) 占 EN 写路径 ~7%；
/// 词表键均为内部短字节串，无需抗碰撞密码学强度。
#[derive(Default, Clone, Copy)]
pub struct FxHashBuild;

/// FxHash 状态（8B 分块乘加）。
#[derive(Default)]
pub struct FxHasher {
    hash: u64,
}

const FX_K: u64 = 0x517cc1b727220a95;

impl FxHasher {
    #[inline]
    fn add(&mut self, v: u64) {
        self.hash = (self.hash.rotate_left(5) ^ v).wrapping_mul(FX_K);
    }
}

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let v = u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"));
            self.add(v);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let v = u32::from_le_bytes(bytes[..4].try_into().expect("4 bytes")) as u64;
            self.add(v);
            bytes = &bytes[4..];
        }
        for &b in bytes {
            self.add(b as u64);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(i as u64);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(i as u64);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        // 收尾混洗（Murmur3 fmix64）：`write` 的逐块乘加对低位扩散不足，
        // 短 key（如 k12345 / title-12345）低位高度聚簇，hashbrown 以低位选桶
        // 时严重碰撞（polyvox M0 1M 写入 10s→35s）。混洗后低位充分均匀。
        let mut x = self.hash;
        x ^= x >> 33;
        x = x.wrapping_mul(0xff51afd7ed558ccd);
        x ^= x >> 33;
        x = x.wrapping_mul(0xc4ceb9fe1a85ec53);
        x ^ (x >> 33)
    }
}

impl std::hash::BuildHasher for FxHashBuild {
    type Hasher = FxHasher;

    #[inline]
    fn build_hasher(&self) -> FxHasher {
        FxHasher::default()
    }
}

/// 单字段索引特征（对齐 iresearch IndexFeatures）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FieldFeatures {
    /// 记录词频（postings 总是带 freq，此位标记 freq 语义可用）。
    pub freq: bool,
    /// 记录位置。
    pub pos: bool,
    /// 记录 offsets（蕴含 pos）。
    pub offsets: bool,
    /// 记录 norms（1 字节/文档）。
    pub norms: bool,
    /// fastfield 稠密数值列类型（None = 无；M5a D6）。
    pub values: Option<crate::formats::fastfield::FFType>,
}

impl FieldFeatures {
    /// 文本字段全特征。
    pub fn text() -> Self {
        FieldFeatures {
            freq: true,
            pos: true,
            offsets: false,
            norms: true,
            values: None,
        }
    }

    /// 数值字段：仅 fastfield 列（无 postings/pos/norms）。
    pub fn value(t: crate::formats::fastfield::FFType) -> Self {
        FieldFeatures {
            freq: false,
            pos: false,
            offsets: false,
            norms: false,
            values: Some(t),
        }
    }
}

/// 内存中的单 term postings 缓冲（flat 存储，flush 单遍编码）。
#[derive(Debug)]
pub struct PostingBuf {
    /// 升序 doc id（仅在词出现的文档）。
    pub docs: Vec<u32>,
    /// 与 docs 平行的词频。
    pub freqs: Vec<u32>,
    /// 位置 flat 存储（跨 doc 连续）。
    pub pos_flat: Vec<u32>,
    /// 每 doc 的位置在 pos_flat 中的**起始**下标（结束 = 下一 doc 起始或 pos_flat.len()）。
    pub pos_bounds: Vec<u32>,
    /// offsets flat 存储（(start,end) 对）。
    pub off_flat: Vec<(u32, u32)>,
    /// 每 doc 的 offsets 在 off_flat 中的**起始**下标。
    pub off_bounds: Vec<u32>,
    /// 最后一个 doc id（`u32::MAX` 表示尚无）。
    last_doc: u32,
}

impl Default for PostingBuf {
    fn default() -> Self {
        PostingBuf {
            docs: Vec::new(),
            freqs: Vec::new(),
            pos_flat: Vec::new(),
            pos_bounds: Vec::new(),
            off_flat: Vec::new(),
            off_bounds: Vec::new(),
            last_doc: u32::MAX,
        }
    }
}

impl PostingBuf {
    /// 新建空缓冲。
    pub fn new() -> Self {
        Self::default()
    }

    /// P10：按预估规模预分配（合并路径由各源 term 的 docs_count/freq_sum
    /// 求和得到；避免大 term（body "the": 1M docs × 位置/偏移）反复倍增拷贝，
    /// 同时无 pos/offsets 特征的字段不为空 Vec 分配）。
    pub fn with_capacity(docs: usize, freq_sum: usize, has_pos: bool, has_off: bool) -> Self {
        PostingBuf {
            docs: Vec::with_capacity(docs),
            freqs: Vec::with_capacity(docs),
            pos_flat: if has_pos {
                Vec::with_capacity(freq_sum)
            } else {
                Vec::new()
            },
            pos_bounds: if has_pos {
                Vec::with_capacity(docs)
            } else {
                Vec::new()
            },
            off_flat: if has_off {
                Vec::with_capacity(freq_sum)
            } else {
                Vec::new()
            },
            off_bounds: if has_off {
                Vec::with_capacity(docs)
            } else {
                Vec::new()
            },
            last_doc: u32::MAX,
        }
    }

    /// 为当前 doc 追加一次出现。
    ///
    /// `position`/`offsets` 按字段特征裁剪存储（None = 不记录）。
    pub fn add_occurrence(&mut self, doc: u32, position: Option<u32>, offsets: Option<(u32, u32)>) {
        if self.last_doc != doc {
            self.docs.push(doc);
            self.freqs.push(0);
            // P7：按特征惰性分配 bounds（无 pos/offsets 字段不再每 term 分配空 Vec）
            if position.is_some() {
                self.pos_bounds.push(self.pos_flat.len() as u32);
            }
            if offsets.is_some() {
                self.off_bounds.push(self.off_flat.len() as u32);
            }
            self.last_doc = doc;
        }
        *self.freqs.last_mut().expect("doc just pushed") += 1;
        if let Some(p) = position {
            self.pos_flat.push(p);
        }
        if let Some((s, e)) = offsets {
            self.off_flat.push((s, e));
        }
    }

    /// term 的总出现次数（Σfreq）。
    pub fn freq_sum(&self) -> u64 {
        self.freqs.iter().map(|&f| f as u64).sum()
    }

    /// 合并路径批量追加一个 doc 的 postings（freq/positions/offsets 直拷）。
    ///
    /// 约束：doc 严格升序（跨段新 id 单调递增；段内 postings 本就升序）。
    /// `positions`/`offsets` 按字段特征裁剪（调用方保证空 = 不记录）。
    pub fn merge_doc(&mut self, doc: u32, freq: u32, positions: &[u32], offsets: &[(u32, u32)]) {
        debug_assert!(
            self.last_doc == u32::MAX || doc > self.last_doc,
            "merge_doc requires strictly ascending docs"
        );
        if self.last_doc != doc {
            self.docs.push(doc);
            self.freqs.push(freq);
            if !positions.is_empty() {
                self.pos_bounds.push(self.pos_flat.len() as u32);
            }
            if !offsets.is_empty() {
                self.off_bounds.push(self.off_flat.len() as u32);
            }
            self.last_doc = doc;
        }
        self.pos_flat.extend_from_slice(positions);
        self.off_flat.extend_from_slice(offsets);
    }
}

/// 单字段内存 invert 缓冲。
#[derive(Debug)]
pub struct FieldBuf {
    /// term → postings。flush 时排序。
    /// P7：FxHash（替代 SipHash）+ 命中路径零分配（见 [`FieldBuf::add_token`]）。
    pub terms: HashMap<Vec<u8>, PostingBuf, FxHashBuild>,
    /// norms（每 doc 1 字节）。
    pub norms: Vec<u8>,
    /// 特征。
    pub features: FieldFeatures,
    /// fastfield 稠密数值缓冲（按 doc 顺序；未设置 doc = 零值）。
    pub values: Vec<crate::formats::fastfield::FFValue>,
    /// 显式设置过数值的 doc（column_existence，M5b）。
    pub ff_exists: roaring::RoaringBitmap,
    /// 有 token 的文档数（BM25 idf）。
    pub docs_with_field: u32,
    /// 总出现次数（BM25 avg_len）。
    pub total_term_freq: u64,
    /// 最后一个计入 docs_with_field 的 doc（去重）。
    last_counted_doc: u32,
}

impl Default for FieldBuf {
    fn default() -> Self {
        FieldBuf {
            terms: HashMap::with_hasher(FxHashBuild),
            norms: Vec::new(),
            features: FieldFeatures::default(),
            values: Vec::new(),
            ff_exists: roaring::RoaringBitmap::new(),
            docs_with_field: 0,
            total_term_freq: 0,
            last_counted_doc: u32::MAX,
        }
    }
}

impl FieldBuf {
    /// 新建带特征的字段缓冲。
    pub fn new(features: FieldFeatures) -> Self {
        FieldBuf {
            terms: HashMap::with_hasher(FxHashBuild),
            norms: Vec::new(),
            features,
            values: Vec::new(),
            ff_exists: roaring::RoaringBitmap::new(),
            docs_with_field: 0,
            total_term_freq: 0,
            last_counted_doc: u32::MAX,
        }
    }

    /// 追加一次出现。
    pub fn add_token(&mut self, doc: u32, term: &[u8], token: &crate::analysis::Token) {
        let with_pos = self.features.pos || self.features.offsets;
        let need_off = self.features.offsets;
        if self.last_counted_doc != doc {
            self.docs_with_field += 1;
            self.last_counted_doc = doc;
        }
        self.total_term_freq += 1;
        // P7：先按 &[u8] 查（Borrow<[u8]>），命中零分配；仅新 term 才 to_vec。
        // 原实现 entry(term.to_vec()) 每 token 一次堆分配（perf：malloc ~22%）。
        let buf = match self.terms.get_mut(term) {
            Some(b) => b,
            None => self.terms.entry(term.to_vec()).or_default(),
        };
        let position = if with_pos { Some(token.position) } else { None };
        let offsets = if need_off {
            Some((token.start, token.end))
        } else {
            None
        };
        buf.add_occurrence(doc, position, offsets);
    }
}

#[cfg(test)]
mod fxhash_tests {
    use super::*;
    use std::hash::BuildHasher;

    #[test]
    fn fxhash_low_bits_distribute_for_sequential_keys() {
        // 回归：短数字后缀 key 低位曾严重聚簇（15 万 key 仅落入约 2.8 万桶），
        // hashbrown 以低位选桶 → polyvox M0 1M 写入 10s 劣化到 35s。
        let mut buckets = std::collections::HashSet::new();
        for i in 0..50_000u32 {
            for key in [format!("k{i}"), format!("title-{i}"), i.to_string()] {
                let h = FxHashBuild.hash_one(key.as_bytes());
                buckets.insert(h & 0x7ffff);
            }
        }
        assert!(
            buckets.len() > 110_000,
            "FxHash low-bit collision: distinct buckets = {}",
            buckets.len()
        );
    }
}
