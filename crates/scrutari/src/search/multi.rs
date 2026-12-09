//! 多词与位置查询迭代器：multi-term 并集 / range / phrase（M4b）。

use crate::error::Result;
use crate::formats::terms::TermMeta;
use crate::index::segment_reader::SegmentReader;
use crate::search::iterator::{Disjunction, DocId, DocIterator, EmptyIterator, TermLeaf};

/// 依据 term 集合构建并集叶子（score 闭包按各 term 自身统计）。
pub fn multi_term_union<'a>(
    seg: &'a SegmentReader,
    entries: Vec<(Vec<u8>, TermMeta)>,
    scorer_for: impl Fn(u32, &TermMeta) -> Box<dyn Fn(u32, DocId) -> f32 + Send + 'a>,
    field_id: u32,
) -> Result<Box<dyn DocIterator + Send + 'a>> {
    let mut subs: Vec<Box<dyn DocIterator + Send + 'a>> = Vec::with_capacity(entries.len());
    for (_term, meta) in entries {
        let sc = scorer_for(field_id, &meta);
        subs.push(Box::new(TermLeaf::new(seg, field_id, meta, sc, true)));
    }
    if subs.is_empty() {
        return Ok(Box::new(EmptyIterator::new()));
    }
    if subs.len() == 1 {
        return Ok(subs.pop().expect("one sub"));
    }
    Ok(Box::new(Disjunction::new(subs)))
}

/// range 迭代器：fst range [low, high]（字节序）+ live 过滤 + union。
pub fn term_range_union<'a>(
    seg: &'a SegmentReader,
    field_id: u32,
    low: Option<&[u8]>,
    high: Option<&[u8]>,
    include_low: bool,
    include_high: bool,
    scorer_for: impl Fn(u32, &TermMeta) -> Box<dyn Fn(u32, DocId) -> f32 + Send + 'a>,
) -> Result<Box<dyn DocIterator + Send + 'a>> {
    use fst::{IntoStreamer, Streamer};
    let prefix = field_id.to_be_bytes().to_vec();
    let mut builder = seg.fst_range_ge(prefix.clone());
    if let Some(l) = low {
        let mut key = prefix.clone();
        key.extend_from_slice(l);
        builder = if include_low {
            builder.ge(key)
        } else {
            builder.gt(key)
        };
    }
    if let Some(h) = high {
        let mut key = prefix.clone();
        key.extend_from_slice(h);
        builder = if include_high {
            builder.le(key)
        } else {
            builder.lt(key)
        };
    }
    let mut entries: Vec<(Vec<u8>, TermMeta)> = Vec::new();
    let mut stream = builder.into_stream();
    while let Some((key, block_idx)) = stream.next() {
        if !key.starts_with(&prefix) {
            break;
        }
        let term = key[prefix.len()..].to_vec();
        let (_, list) = seg.terms_block(block_idx as usize)?;
        if let Some(e) = list.into_iter().find(|e| e.term == term) {
            entries.push((term, e.meta));
        }
    }
    multi_term_union(seg, entries, scorer_for, field_id)
}

/// phrase 迭代器：lead term 位置推进 + 后续词位置对齐（连续位置匹配）。
///
/// phrase 频次 = 匹配的起始位置数（对齐 iresearch 合成 frequency 语义）。
pub struct PhraseIterator<'a> {
    lead: TermLeaf<'a>,
    followers: Vec<Box<dyn DocIterator + Send + 'a>>,
    phrase_freq: u32,
    cur: Option<DocId>,
    scorer: Box<dyn Fn(u32, DocId) -> f32 + Send + 'a>,
}

impl<'a> PhraseIterator<'a> {
    /// 创建短语迭代器；`followers.len()` = 词数 − 1。
    pub fn new(
        lead: TermLeaf<'a>,
        followers: Vec<Box<dyn DocIterator + Send + 'a>>,
        scorer: Box<dyn Fn(u32, DocId) -> f32 + Send + 'a>,
    ) -> Self {
        PhraseIterator {
            lead,
            followers,
            phrase_freq: 0,
            cur: None,
            scorer,
        }
    }

    /// 当前 doc 的 phrase 频次。
    pub fn phrase_freq(&self) -> u32 {
        self.phrase_freq
    }

    /// 检查当前 lead doc 是否短语命中；命中返回 (doc, phrase_freq)。
    fn check_current(&mut self) -> Option<(DocId, u32)> {
        let doc = self.lead.doc();
        if doc == u32::MAX {
            return None;
        }
        // followers 先各自 seek 到 lead doc（未启动态 positions 为空）
        for f in self.followers.iter_mut() {
            if f.seek(doc) != Some(doc) {
                return None;
            }
        }
        let lead_positions: Vec<u32> = self.lead.positions().unwrap_or(&[]).to_vec();
        let mut matched_starts = 0u32;
        for &p in &lead_positions {
            let mut all = true;
            for (i, f) in self.followers.iter_mut().enumerate() {
                let want = p + i as u32 + 1;
                let positions = f.positions().unwrap_or(&[]).to_vec();
                if !positions.contains(&want) {
                    all = false;
                    break;
                }
            }
            if all {
                matched_starts += 1;
            }
        }
        if matched_starts == 0 {
            return None;
        }
        Some((doc, matched_starts))
    }
}

impl<'a> DocIterator for PhraseIterator<'a> {
    fn advance(&mut self) -> Option<DocId> {
        loop {
            let doc = self.lead.advance()?;
            self.cur = Some(doc);
            if let Some((doc, freq)) = self.check_current() {
                self.phrase_freq = freq;
                self.cur = Some(doc);
                return Some(doc);
            }
        }
    }

    fn seek(&mut self, target: DocId) -> Option<DocId> {
        // 先使 lead 落位，再走标准匹配循环
        if self.lead.seek(target).is_none() {
            self.cur = None;
            return None;
        }
        let doc = self.lead.doc();
        self.cur = Some(doc);
        if let Some((doc, freq)) = self.check_current() {
            self.phrase_freq = freq;
            self.cur = Some(doc);
            return Some(doc);
        }
        self.advance()
    }

    fn doc(&self) -> DocId {
        self.cur.unwrap_or(u32::MAX)
    }

    fn freq(&self) -> u32 {
        self.phrase_freq
    }

    fn positions(&mut self) -> Option<&[u32]> {
        self.lead.positions()
    }

    fn score(&self) -> f32 {
        match self.cur {
            Some(doc) => (self.scorer)(self.phrase_freq, doc),
            None => 0.0,
        }
    }

    fn size_hint(&self) -> u64 {
        self.lead.size_hint()
    }
}
