//! standard / text 分析器：对齐 iresearch text_token_stream（源码核对）。
//!
//! 语义：
//! 1. UAX#29 词边界切分，跳过"非词"段（无字母/数字字符的段，
//!    对齐 ICU UBRK_WORD_NONE 过滤；CJK 字符逐字成词，同 ICU 无词典模式）。
//! 2. 每个"词"段依次：NFC 归一 → case 转换 → accent=false 时
//!    `NFD → 去 NonspacingMark → NFC`（对齐 ICU transliterator
//!    "NFD; [:Nonspacing Mark:] Remove; NFC"）→ stopword 判断（处理后）→
//!    snowball 词干（可选）。
//! 3. offsets = 原输入 UTF-8 字节偏移；每个词 position 递增 1。
//!
//! 与 ICU 的已知差异记录在 docs/analysis-diff.md（locale 特例大小写等）。

use super::{Token, TokenStream};
use rust_stemmers::Stemmer;
use std::collections::HashSet;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

/// case 转换选项。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaseConvert {
    /// 小写（默认）。
    #[default]
    Lower,
    /// 原样。
    None,
    /// 大写。
    Upper,
}

/// standard/text 分析器配置（serde 字段对齐 iresearch text analyzer JSON）。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(default)]
pub struct StandardOptions {
    /// case 转换。
    pub case: CaseConvert,
    /// true = 保留变音符；false = 去除（NFD 去 NonspacingMark）。
    pub accent: bool,
    /// 是否启用 snowball 词干。
    pub stemming: bool,
    /// locale（用于选择词干语言；形如 "en"、"en_US"、"ru"）。
    pub locale: String,
    /// 停用词（与**处理后** term 逐字节比较，对齐 iresearch）。
    pub stopwords: Vec<String>,
}

fn default_locale() -> String {
    "C".into()
}

impl Default for StandardOptions {
    fn default() -> Self {
        StandardOptions {
            case: CaseConvert::Lower,
            accent: true,
            stemming: false,
            locale: default_locale(),
            stopwords: Vec::new(),
        }
    }
}

/// snowball 语言映射（locale language code → rust-stemmers Algorithm）。
fn stemmer_for_locale(lang: &str) -> Option<Stemmer> {
    use rust_stemmers::Algorithm;
    let algo = match lang.to_ascii_lowercase().as_str() {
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
        _ => return None,
    };
    Some(Stemmer::create(algo))
}

/// standard（text）分析流。
pub struct StandardStream {
    opts: StandardOptions,
    stemmer: Option<Stemmer>,
    stopwords: HashSet<Vec<u8>>,
    text: String,
    segments: Vec<(usize, usize)>,
    seg_idx: usize,
    position: u32,
    token: Token,
    word_buf: String,
}

impl StandardStream {
    /// 创建流； stemming=true 且 locale 无对应 snowball 语言时词干降级为 no-op
    ///（对齐 iresearch make_stemmer_ptr 失败 → 无词干）。
    pub fn new(opts: StandardOptions) -> Self {
        let lang = opts
            .locale
            .split(['_', '-', '@'])
            .next()
            .unwrap_or("c")
            .to_ascii_lowercase();
        let stemmer = if opts.stemming {
            stemmer_for_locale(&lang)
        } else {
            None
        };
        if opts.stemming && stemmer.is_none() {
            tracing::warn!(locale = %opts.locale, "no snowball stemmer for locale; stemming disabled");
        }
        let stopwords: HashSet<Vec<u8>> = opts
            .stopwords
            .iter()
            .map(|w| w.as_bytes().to_vec())
            .collect();
        StandardStream {
            opts,
            stemmer,
            stopwords,
            text: String::new(),
            segments: Vec::new(),
            seg_idx: 0,
            position: 0,
            token: Token::default(),
            word_buf: String::new(),
        }
    }

    /// 处理单段：NFC → case → accent → stopword 判断（返回 None 表示丢弃）。
    fn process_term(
        opts: &StandardOptions,
        stopwords: &HashSet<Vec<u8>>,
        seg: &str,
    ) -> Option<String> {
        let mut word: String = seg.nfc().collect();
        match opts.case {
            CaseConvert::Lower => word = word.to_lowercase(),
            CaseConvert::Upper => word = word.to_uppercase(),
            CaseConvert::None => {}
        }
        if !opts.accent {
            word = strip_nonspacing_marks(&word);
        }
        if stopwords.contains(word.as_bytes()) {
            return None;
        }
        Some(word)
    }
}

impl std::fmt::Debug for StandardStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StandardStream")
            .field("opts", &self.opts)
            .field("has_stemmer", &self.stemmer.is_some())
            .field("stopwords", &self.stopwords.len())
            .finish()
    }
}

/// NFD → 去 NonspacingMark → NFC（对齐 ICU "NFD; [:Nonspacing Mark:] Remove; NFC"）。
fn strip_nonspacing_marks(s: &str) -> String {
    use unicode_general_category::{get_general_category, GeneralCategory};
    s.nfd()
        .filter(|c| get_general_category(*c) != GeneralCategory::NonspacingMark)
        .collect::<String>()
        .nfc()
        .collect()
}

impl TokenStream for StandardStream {
    fn reset(&mut self, text: &[u8]) -> bool {
        self.text = String::from_utf8_lossy(text).into_owned();
        self.segments = self
            .text
            .split_word_bounds()
            .filter(|seg| seg.chars().any(char::is_alphanumeric))
            .map(|seg| {
                let start = seg.as_ptr() as usize - self.text.as_ptr() as usize;
                (start, start + seg.len())
            })
            .collect();
        self.seg_idx = 0;
        self.position = 0;
        true
    }

    fn next(&mut self) -> Option<&Token> {
        while self.seg_idx < self.segments.len() {
            let (start, end) = self.segments[self.seg_idx];
            self.seg_idx += 1;
            let seg = &self.text[start..end];
            let Some(word) = Self::process_term(&self.opts, &self.stopwords, seg) else {
                continue;
            };
            let term: Vec<u8> = match &self.stemmer {
                Some(stemmer) => {
                    self.word_buf.clear();
                    self.word_buf.push_str(&stemmer.stem(&word));
                    self.word_buf.as_bytes().to_vec()
                }
                None => word.into_bytes(),
            };
            self.token = Token {
                term,
                position: self.position,
                start: start as u32,
                end: end as u32,
                inc: 1,
            };
            self.position += 1;
            return Some(&self.token);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(opts: StandardOptions, text: &str) -> Vec<(String, u32, u32, u32)> {
        let mut s = StandardStream::new(opts);
        assert!(s.reset(text.as_bytes()));
        std::iter::from_fn(|| s.next().cloned())
            .map(|t| {
                (
                    String::from_utf8(t.term).unwrap(),
                    t.position,
                    t.start,
                    t.end,
                )
            })
            .collect()
    }

    fn base() -> StandardOptions {
        StandardOptions::default()
    }

    #[test]
    fn test_basic_english() {
        let got = tokens(base(), "The quick brown fox jumps over the lazy dog");
        let terms: Vec<String> = got.iter().map(|(t, ..)| t.clone()).collect();
        assert_eq!(
            terms,
            vec!["the", "quick", "brown", "fox", "jumps", "over", "the", "lazy", "dog"]
        );
        // positions 0..8，offsets 指向原文
        assert_eq!(got[0], ("the".into(), 0, 0, 3));
        assert_eq!(got[1], ("quick".into(), 1, 4, 9));
        assert_eq!(got.last().unwrap(), &("dog".into(), 8, 40, 43));
    }

    #[test]
    fn test_punctuation_and_numbers() {
        let got = tokens(base(), "Hello, world! 12.34...done");
        let terms: Vec<String> = got.iter().map(|(t, ..)| t.clone()).collect();
        assert_eq!(terms, vec!["hello", "world", "12.34", "done"]);
        // "12.34" 单词段（数字+点数字），offsets 覆盖原段
        assert_eq!(got[2], ("12.34".into(), 2, 14, 19));
    }

    #[test]
    fn test_case_convert_none_and_upper() {
        let mut o = base();
        o.case = CaseConvert::None;
        assert_eq!(tokens(o, "Hello")[0].0, "Hello");
        let mut o = base();
        o.case = CaseConvert::Upper;
        assert_eq!(tokens(o, "Hello")[0].0, "HELLO");
    }

    #[test]
    fn test_accent_stripping() {
        let mut o = base();
        o.accent = false;
        assert_eq!(tokens(o, "café")[0].0, "cafe");
        let mut o = base();
        o.accent = true;
        assert_eq!(tokens(o, "café")[0].0, "café");
    }

    #[test]
    fn test_stopwords_after_processing() {
        let mut o = base();
        o.stopwords = vec!["the".into(), "lazy".into()];
        let got = tokens(o, "The lazy dog");
        let terms: Vec<String> = got.iter().map(|(t, ..)| t.clone()).collect();
        assert_eq!(terms, vec!["dog"]);
        // 丢弃不占 position（对齐 iresearch：stopword 在发射前过滤）
        assert_eq!(got[0].1, 0);
    }

    #[test]
    fn test_stemming_english() {
        let mut o = base();
        o.stemming = true;
        o.locale = "en".into();
        let got = tokens(o, "jumps jumped jumping running quickly");
        let terms: Vec<String> = got.iter().map(|(t, ..)| t.clone()).collect();
        // rust-stemmers（snowball English）实际输出
        assert_eq!(terms, vec!["jump", "jump", "jump", "run", "quick"]);
    }

    #[test]
    fn test_nfc_normalization() {
        // NFC：组合形式与分解形式产生相同 term
        let composed = "caf\u{00e9}"; // é 预组合
        let decomposed = "cafe\u{0301}"; // e + U+0301
        let a = tokens(base(), composed)[0].0.clone();
        let b = tokens(base(), decomposed)[0].0.clone();
        assert_eq!(a, "café");
        assert_eq!(a, b);
    }

    #[test]
    fn test_offsets_multibyte() {
        // CJK 逐字成词（UAX#29，同 ICU 无词典模式），offsets 为字节
        let got = tokens(base(), "你好，世界");
        assert_eq!(
            got,
            vec![
                ("你".into(), 0, 0, 3),
                ("好".into(), 1, 3, 6),
                ("世".into(), 2, 9, 12),
                ("界".into(), 3, 12, 15),
            ]
        );
    }

    #[test]
    fn test_empty_and_reuse() {
        assert!(tokens(base(), "").is_empty());
        let mut s = StandardStream::new(base());
        assert!(s.reset(b"one two"));
        let mut a = Vec::new();
        while let Some(t) = s.next() {
            a.push(t.term.clone());
        }
        assert!(s.reset(b"three"));
        let mut b = Vec::new();
        while let Some(t) = s.next() {
            b.push(t.term.clone());
        }
        assert_eq!(a, vec![b"one".to_vec(), b"two".to_vec()]);
        assert_eq!(b, vec![b"three".to_vec()]);
    }
}
