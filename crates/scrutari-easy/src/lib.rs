//! scrutari-easy：scrutari 的高层 SDK（对标 iresearch extension/easy）。
//!
//! - [`schema`]：字段类型声明（Text/Keyword/Number/Float/Double/Boolean/StoredOnly）
//! - [`document`]：类型化文档 builder
//! - [`writer`]：EasyIndex/EasyWriter（schema 分派编码 + replace/remove/commit）

pub mod document;
pub mod reader;
pub mod schema;
pub mod writer;

pub use document::{DocValue, Document};
pub use reader::{EasyReader, FieldStats, Inspection, SegmentStats, StoredValue};
pub use schema::{AnalyzerKind, FieldDef, FieldType, Schema, SchemaBuilder};
pub use writer::{EasyIndex, EasyWriter};
