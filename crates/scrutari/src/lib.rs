//! Scrutari：对标 iresearch 语义的高性能 Rust 全文索引库。
//!
//! 设计文档：`docs/design/2026-12-09-scrutari-design.md`。

pub mod analysis;
pub mod common;
pub mod directory;
pub mod error;
pub mod formats;
pub mod index;
pub mod search;

pub use error::{Result, ScrutariError};
