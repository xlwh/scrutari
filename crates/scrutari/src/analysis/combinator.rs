//! 分析器组合器：stopwords / stemmer / pipeline。
//!
//! position 语义（对齐 iresearch increment 模型）：
//! - Token 同时携带 `position`（= Σ 前面 token 的 inc，含首个 token 的 inc−1 规则）与 `inc`。
//! - stopwords：丢弃 token 的 inc 消失 → 保留 token 的 position 重新累加
//!   （对齐 iresearch token_stopwords_stream：被丢弃词不占位）。
//! - pipeline：iresearch 自顶向下遍历算法忠实移植
//!   （pipeline_token_stream.cpp:next）：`pipeline_inc = Σ各级首次 inc − 新鲜 reset 级数`；
//!   中间级空产出 → 丢弃上级已消费 token 重试；rollback 修正分支
//!   （仅当子级维护持久 position 属性时触发）在本引擎中恒不触发
//!   （各流 reset 后 position 归零），故省略。

use super::{Token, TokenStream};
use rust_stemmers::Stemmer;
use std::collections::HashSet;

/// 停用词过滤流：丢弃 term 命中停用词表的 token。
pub struct StopwordsStream {
    inner: Box<dyn TokenStream>,
    words: HashSet<Vec<u8>>,
    /// 保留 token 的 inc 累计 − 1（position = pos_acc + 自身 inc）。
    pos_acc: i64,
    token: Token,
}

impl std::fmt::Debug for StopwordsStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StopwordsStream")
            .field("words", &self.words.len())
            .finish()
    }
}

impl StopwordsStream {
    /// 基于内层流与停用词表创建。
    pub fn new(stopwords: Vec<String>, inner: Box<dyn TokenStream>) -> Self {
        StopwordsStream {
            inner,
            words: stopwords.into_iter().map(|w| w.into_bytes()).collect(),
            pos_acc: -1,
            token: Token::default(),
        }
    }
}

impl TokenStream for StopwordsStream {
    fn reset(&mut self, text: &[u8]) -> bool {
        self.pos_acc = -1;
        self.inner.reset(text)
    }

    fn next(&mut self) -> Option<&Token> {
        loop {
            let t = self.inner.next()?;
            if !self.words.contains(&t.term) {
                self.pos_acc += t.inc as i64;
                self.token = Token {
                    term: t.term.clone(),
                    position: self.pos_acc as u32,
                    start: t.start,
                    end: t.end,
                    inc: t.inc,
                };
                return Some(&self.token);
            }
        }
    }
}

/// 词干提取流：对内层流每个 term 做 snowball 词干化（position/inc/offsets 直通）。
pub struct StemmerStream {
    inner: Box<dyn TokenStream>,
    stemmer: Stemmer,
    token: Token,
}

impl std::fmt::Debug for StemmerStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StemmerStream").finish()
    }
}

impl StemmerStream {
    /// 基于内层流与 snowball 语言创建。
    ///
    /// # Errors
    /// 语言不支持时返回 `InvalidArgument`。
    pub fn new(
        language: &str,
        inner: Box<dyn TokenStream>,
    ) -> Result<Self, crate::error::ScrutariError> {
        use rust_stemmers::Algorithm;
        let algo = match language.to_ascii_lowercase().as_str() {
            "ar" => Algorithm::Arabic,
            "da" => Algorithm::Danish,
            "nl" => Algorithm::Dutch,
            "en" => Algorithm::English,
            "fi" => Algorithm::Finnish,
            "fr" => Algorithm::French,
            "de" => Algorithm::German,
            "el" => Algorithm::Greek,
            "hu" => Algorithm::Hungarian,
            "it" => Algorithm::Italian,
            "no" => Algorithm::Norwegian,
            "pt" => Algorithm::Portuguese,
            "ro" => Algorithm::Romanian,
            "ru" => Algorithm::Russian,
            "es" => Algorithm::Spanish,
            "sv" => Algorithm::Swedish,
            "ta" => Algorithm::Tamil,
            "tr" => Algorithm::Turkish,
            _ => {
                return Err(crate::error::ScrutariError::InvalidArgument(format!(
                    "unsupported stemmer language: {language}"
                )))
            }
        };
        Ok(StemmerStream {
            inner,
            stemmer: Stemmer::create(algo),
            token: Token::default(),
        })
    }
}

impl TokenStream for StemmerStream {
    fn reset(&mut self, text: &[u8]) -> bool {
        self.inner.reset(text)
    }

    fn next(&mut self) -> Option<&Token> {
        let t = self.inner.next()?;
        let word = String::from_utf8_lossy(&t.term).into_owned();
        let stemmed = self.stemmer.stem(&word).into_owned();
        self.token = Token {
            term: stemmed.into_bytes(),
            position: t.position,
            start: t.start,
            end: t.end,
            inc: t.inc,
        };
        Some(&self.token)
    }
}

/// 上级 token 的交接快照（owned，跨级传递）。
#[derive(Debug, Clone)]
struct Hand {
    term: Vec<u8>,
    start: u32,
    end: u32,
    inc: u32,
}

/// stage i 当前处理的上级 token 信息（offset 重锚定依据）。
#[derive(Debug)]
struct FedInfo {
    start: u32,
    end: u32,
    len: usize,
}

/// 多级 pipeline 流（iresearch pipeline_token_stream 忠实移植）。
pub struct PipelineStream {
    stages: Vec<Box<dyn TokenStream>>,
    /// fed[i]：stage i 当前处理的上级 token（i==0 为整段输入）。
    fed: Vec<Option<FedInfo>>,
    /// 当前游标：0 = top（首级），n-1 = bottom（末级，产出最终 term）。
    current: usize,
    /// 已发射输出的 inc 之和 − 1（position = pos_acc + 自身 inc）。
    pos_acc: i64,
    out: Token,
}

impl std::fmt::Debug for PipelineStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipelineStream")
            .field("stages", &self.stages.len())
            .finish()
    }
}

impl PipelineStream {
    /// 创建 pipeline；至少一级。
    ///
    /// # Errors
    /// 空级列表时返回 `InvalidArgument`。
    pub fn new(stages: Vec<Box<dyn TokenStream>>) -> Result<Self, crate::error::ScrutariError> {
        if stages.is_empty() {
            return Err(crate::error::ScrutariError::InvalidArgument(
                "pipeline requires at least one stage".into(),
            ));
        }
        Ok(PipelineStream {
            stages,
            fed: Vec::new(),
            current: 0,
            pos_acc: -1,
            out: Token::default(),
        })
    }
}

impl TokenStream for PipelineStream {
    fn reset(&mut self, text: &[u8]) -> bool {
        if !self.stages[0].reset(text) {
            return false;
        }
        self.fed = Vec::with_capacity(self.stages.len());
        self.fed.push(Some(FedInfo {
            start: 0,
            end: text.len() as u32,
            len: text.len(),
        }));
        for _ in 1..self.stages.len() {
            self.fed.push(None);
        }
        self.current = 0;
        self.pos_acc = -1;
        true
    }

    fn next(&mut self) -> Option<&Token> {
        let n = self.stages.len();
        loop {
            // 1. 从 current 起向上找产出 token 的级（中间级空产出重试时落此循环）。
            let mut hand: Option<Hand> = None;
            while hand.is_none() {
                match self.stages[self.current].next() {
                    Some(t) => {
                        let fed = self.fed[self.current].as_ref()?;
                        hand = Some(Hand {
                            term: t.term.clone(),
                            start: if t.start == 0 {
                                fed.start
                            } else {
                                fed.start + t.start
                            },
                            end: if t.end as usize == fed.len {
                                fed.end
                            } else {
                                fed.start + t.end
                            },
                            inc: t.inc,
                        });
                    }
                    None => {
                        if self.current == 0 {
                            return None; // 到达 top 仍无产出 → 流结束
                        }
                        self.current -= 1;
                    }
                }
            }
            let mut hand = hand.unwrap();
            let mut pipeline_inc = hand.inc;

            // 2. 向下（bottom 方向）逐级新鲜 reset 并取首个 token。
            let mut exhausted_mid = false;
            while self.current + 1 < n {
                self.current += 1;
                if !self.stages[self.current].reset(&hand.term) {
                    return None;
                }
                self.fed[self.current] = Some(FedInfo {
                    start: hand.start,
                    end: hand.end,
                    len: hand.term.len(),
                });
                match self.stages[self.current].next() {
                    Some(t) => {
                        pipeline_inc += t.inc;
                        pipeline_inc = pipeline_inc.saturating_sub(1); // 补偿 reset 导致的 max→0 步进
                        let fed = self.fed[self.current].as_ref()?;
                        hand = Hand {
                            term: t.term.clone(),
                            start: if t.start == 0 {
                                fed.start
                            } else {
                                fed.start + t.start
                            },
                            end: if t.end as usize == fed.len {
                                fed.end
                            } else {
                                fed.start + t.end
                            },
                            inc: t.inc,
                        };
                    }
                    None => {
                        // 中间级对该上级 token 无产出 → 丢弃并回退重试（gap 消失）。
                        exhausted_mid = true;
                        break;
                    }
                }
            }
            if exhausted_mid {
                self.current -= 1;
                continue;
            }

            // 3. bottom 已产出 → 发射（position 由 inc 累计）。
            debug_assert_eq!(self.current, n - 1);
            self.pos_acc += pipeline_inc as i64;
            self.out = Token {
                term: hand.term,
                position: self.pos_acc as u32,
                start: hand.start,
                end: hand.end,
                inc: pipeline_inc,
            };
            return Some(&self.out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::delimiter::DelimiterStream;
    use crate::analysis::standard::{CaseConvert, StandardOptions, StandardStream};

    fn standard() -> Box<dyn TokenStream> {
        Box::new(StandardStream::new(StandardOptions {
            case: CaseConvert::Lower,
            ..Default::default()
        }))
    }

    fn terms_of(s: &mut dyn TokenStream, text: &str) -> Vec<(String, u32, u32, u32)> {
        assert!(s.reset(text.as_bytes()));
        std::iter::from_fn(|| s.next().cloned())
            .map(|t| {
                (
                    String::from_utf8_lossy(&t.term).into_owned(),
                    t.position,
                    t.start,
                    t.end,
                )
            })
            .collect()
    }

    #[test]
    fn test_stopwords_drops_tokens() {
        let inner = Box::new(StandardStream::new(StandardOptions::default()));
        let mut s = StopwordsStream::new(vec!["the".into(), "a".into()], inner);
        let got = terms_of(&mut s, "The quick brown the fox");
        let terms: Vec<String> = got.iter().map(|(t, ..)| t.clone()).collect();
        assert_eq!(terms, vec!["quick", "brown", "fox"]);
        // 被丢弃词不占 position（保留 token 的 inc 重新累加）
        assert_eq!(got[2], ("fox".into(), 2, 20, 23));
    }

    #[test]
    fn test_stemmer_stream() {
        let inner = Box::new(StandardStream::new(StandardOptions::default()));
        let mut s = StemmerStream::new("en", inner).unwrap();
        let got = terms_of(&mut s, "jumps running");
        assert_eq!(
            got,
            vec![("jump".into(), 0, 0, 5), ("run".into(), 1, 6, 13)]
        );
        assert!(
            StemmerStream::new("xx", Box::new(crate::analysis::raw::RawStream::new())).is_err()
        );
    }

    #[test]
    fn test_pipeline_delimiter_standard() {
        // delimiter → standard：输出 position 自然连续（对齐 iresearch 增量公式）
        let mut s = PipelineStream::new(vec![
            Box::new(DelimiterStream::new(b"|".to_vec())),
            standard(),
        ])
        .unwrap();
        let got = terms_of(&mut s, "The Quick|brown fox");
        assert_eq!(
            got,
            vec![
                ("the".into(), 0, 0, 3),
                ("quick".into(), 1, 4, 9),
                ("brown".into(), 2, 10, 15),
                ("fox".into(), 3, 16, 19),
            ]
        );
    }

    #[test]
    fn test_pipeline_three_stages() {
        // delimiter → standard(lower) → stemmer
        let stem = StemmerStream::new("en", standard()).unwrap();
        let mut s = PipelineStream::new(vec![
            Box::new(DelimiterStream::new(b",".to_vec())),
            Box::new(stem),
        ])
        .unwrap();
        let got = terms_of(&mut s, "Jumps,Big Runs");
        let terms: Vec<String> = got.iter().map(|(t, ..)| t.clone()).collect();
        assert_eq!(terms, vec!["jump", "big", "run"]);
    }

    #[test]
    fn test_pipeline_single_stage_passthrough() {
        let mut s = PipelineStream::new(vec![standard()]).unwrap();
        let got = terms_of(&mut s, "Hello World");
        assert_eq!(
            got,
            vec![("hello".into(), 0, 0, 5), ("world".into(), 1, 6, 11)]
        );
    }

    #[test]
    fn test_pipeline_stopword_gap_in_middle() {
        // delimiter → standard → stopwords：中间级空产出（停用词段）→ 上级 token 丢弃
        let inner = Box::new(StandardStream::new(StandardOptions::default()));
        let stop = StopwordsStream::new(vec!["x".into()], inner);
        let mut s = PipelineStream::new(vec![
            Box::new(DelimiterStream::new(b"|".to_vec())),
            Box::new(stop),
        ])
        .unwrap();
        let got = terms_of(&mut s, "x|dog");
        assert_eq!(got, vec![("dog".into(), 0, 2, 5)]);
    }
}
