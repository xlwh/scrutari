//! 分析器模块：Token / TokenStream 抽象 + 内置分析器 + 注册表。
//!
//! 与 iresearch 的关键差异（设计决策 D1）：强类型 `Token` 一次传递，
//! 取代 attribute_provider 的 type_id 虚查表；Token 携带**绝对 position**
//!（iresearch 用相对 increment，由消费方累加，两者语义等价）。

pub mod combinator;
pub mod delimiter;
pub mod ngram;
pub mod raw;
pub mod registry;
pub mod standard;

#[cfg(feature = "chinese")]
pub mod jieba;

/// 单个 token：term（UTF-8 或任意字节）、位置、原文字节偏移、增量。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Token {
    /// term 字节（通常为 UTF-8）。
    pub term: Vec<u8>,
    /// 绝对位置 = 之前所有 token 的 `inc` 之和（同一"词"的多 token 共享同一位置）。
    pub position: u32,
    /// 原始输入中该 token 的起始字节偏移。
    pub start: u32,
    /// 原始输入中该 token 的结束字节偏移（不含）。
    pub end: u32,
    /// 相对前一个 token 的位置增量（首个 token 为 1）。
    /// 组合器（stopwords 丢弃 / pipeline 逐级累加）按 iresearch 语义依赖此字段。
    pub inc: u32,
}

/// 流式分词器抽象。
///
/// 生命周期：`reset(text)` → 若干 `next()` →（下一个文档再次 `reset`）。
/// 实现须可重入复用（对齐 iresearch analyzer 复用语义）。
pub trait TokenStream: Send {
    /// 重置输入；返回 false 表示无法处理该输入。
    fn reset(&mut self, text: &[u8]) -> bool;

    /// 产出下一个 token；None 表示流结束。
    fn next(&mut self) -> Option<&Token>;
}
