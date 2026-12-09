//! 分析器注册表：name + serde JSON options → TokenStream（对齐 iresearch
//! analyzer 注册机制；配置格式为本项目自定义 JSON 约定）。
//!
//! 约定：
//! - 分析器引用形如 `{"name": "text", "options": {...}}`（options 可省略）。
//! - 组合器（stopwords/stem）通过 `inner` 引用内层分析器，缺省为 raw。
//! - pipeline 通过 `steps` 引用各级分析器。

use super::combinator::{PipelineStream, StemmerStream, StopwordsStream};
use super::delimiter::DelimiterStream;
use super::ngram::NgramStream;
use super::raw::RawStream;
use super::standard::StandardStream;
use super::TokenStream;
use crate::error::{Result, ScrutariError};
use serde_json::Value;

/// 分析器注册表（静态实现集合，无插件热加载——对齐 iresearch 静态注册子集）。
#[derive(Debug, Clone, Copy, Default)]
pub struct AnalyzerRegistry;

impl AnalyzerRegistry {
    /// 按名称与 JSON options 创建分析流。
    ///
    /// 支持名称：raw / text(=standard) / ngram / delimiter / stopwords / stem /
    /// pipeline / jieba(feature `chinese`）。
    pub fn create(name: &str, options: &Value) -> Result<Box<dyn TokenStream>> {
        match name {
            "raw" => Ok(Box::new(RawStream::new())),
            "text" | "standard" => {
                let opts: super::standard::StandardOptions =
                    serde_json::from_value(options.clone()).map_err(|e| {
                        ScrutariError::InvalidArgument(format!("text options: {e}"))
                    })?;
                Ok(Box::new(StandardStream::new(opts)))
            }
            "ngram" => {
                let opts: super::ngram::NgramOptions = serde_json::from_value(options.clone())
                    .map_err(|e| ScrutariError::InvalidArgument(format!("ngram options: {e}")))?;
                Ok(Box::new(NgramStream::new(opts)?))
            }
            "delimiter" => {
                let delim = options
                    .get("delimiter")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ScrutariError::InvalidArgument(
                            "delimiter requires string 'delimiter'".into(),
                        )
                    })?
                    .as_bytes()
                    .to_vec();
                Ok(Box::new(DelimiterStream::new(delim)))
            }
            "stopwords" => {
                let words: Vec<String> = options
                    .get("stopwords")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let inner = match options.get("inner") {
                    Some(v) => Self::create_ref(v)?,
                    None => Box::new(RawStream::new()) as Box<dyn TokenStream>,
                };
                Ok(Box::new(StopwordsStream::new(words, inner)))
            }
            "stem" => {
                let lang = options
                    .get("language")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ScrutariError::InvalidArgument("stem requires string 'language'".into())
                    })?;
                let inner = match options.get("inner") {
                    Some(v) => Self::create_ref(v)?,
                    None => Box::new(RawStream::new()) as Box<dyn TokenStream>,
                };
                Ok(Box::new(StemmerStream::new(lang, inner)?))
            }
            "pipeline" => {
                let steps = options
                    .get("steps")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        ScrutariError::InvalidArgument("pipeline requires array 'steps'".into())
                    })?;
                let mut stages = Vec::with_capacity(steps.len());
                for s in steps {
                    stages.push(Self::create_ref(s)?);
                }
                Ok(Box::new(PipelineStream::new(stages)?))
            }
            #[cfg(feature = "chinese")]
            "jieba" => Ok(Box::new(super::jieba::JiebaStream::new())),
            other => Err(ScrutariError::Unsupported(format!("analyzer: {other}"))),
        }
    }

    /// 从分析器引用（`{"name","options"}`）创建。
    pub fn create_ref(v: &Value) -> Result<Box<dyn TokenStream>> {
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| ScrutariError::InvalidArgument("analyzer ref requires 'name'".into()))?;
        let empty = serde_json::json!({});
        Self::create(name, v.get("options").unwrap_or(&empty))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(s: &mut dyn TokenStream, text: &str) -> Vec<String> {
        assert!(s.reset(text.as_bytes()));
        std::iter::from_fn(|| s.next().cloned())
            .map(|t| String::from_utf8_lossy(&t.term).into_owned())
            .collect()
    }

    #[test]
    fn test_registry_text() {
        let mut s = AnalyzerRegistry::create(
            "text",
            &serde_json::json!({"case": "lower", "stemming": true, "locale": "en"}),
        )
        .unwrap();
        assert_eq!(terms(&mut *s, "Jumps Over"), vec!["jump", "over"]);
    }

    #[test]
    fn test_registry_ngram() {
        let mut s = AnalyzerRegistry::create(
            "ngram",
            &serde_json::json!({"min_gram": 2, "max_gram": 2, "binary": true}),
        )
        .unwrap();
        assert_eq!(terms(&mut *s, "abcd"), vec!["ab", "bc", "cd"]);
    }

    #[test]
    fn test_registry_delimiter() {
        let mut s =
            AnalyzerRegistry::create("delimiter", &serde_json::json!({"delimiter": ","})).unwrap();
        assert_eq!(terms(&mut *s, "a,b"), vec!["a", "b"]);
    }

    #[test]
    fn test_registry_pipeline() {
        let mut s = AnalyzerRegistry::create(
            "pipeline",
            &serde_json::json!({"steps": [
                {"name": "delimiter", "options": {"delimiter": "|"}},
                {"name": "stem", "options": {"language": "en"}}
            ]}),
        )
        .unwrap();
        // snowball 词干保留原大小写（"Jumps"→"Jump"）
        assert_eq!(terms(&mut *s, "Jumps|Runs"), vec!["Jump", "Run"]);
    }

    #[test]
    fn test_registry_unknown() {
        assert!(matches!(
            AnalyzerRegistry::create("nope", &serde_json::json!({})),
            Err(ScrutariError::Unsupported(_))
        ));
    }
}
