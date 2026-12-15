//! 给外部 AI 的分析说明模板与分析结果格式（Task 7 实现）。

/// 随格式版本固定的 `ANALYZE.md` 模板，逐字节写入过程包。
pub const TEMPLATE: &str = include_str!("analyze.md");
