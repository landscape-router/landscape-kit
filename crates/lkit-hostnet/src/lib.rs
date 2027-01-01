//! 宿主网络适配:把选中的网络接口从宿主网络管理器中摘除,并在回滚/卸载时恢复。
//!
//! [`HostNetworkAdapter`] 提供独立的配置文件编辑与恢复能力。
//! [`ownership`] 负责按接口交接、核验与恢复，调用方选择管理器并持久化事务快照。
//! 设计见 `docs/network/hostnet.md`。

pub mod adapter;
pub mod discovery;
pub mod error;
pub mod handoff;
pub mod ifupdown;
pub mod model;
pub mod ownership;

pub use adapter::HostNetworkAdapter;
pub use error::HostNetError;
pub use model::{
    EditOutcome, EditPlan, FileEdit, FileMetadata, FileSet, FileSources, Manifest, ManifestFile,
    ToolPaths, UnmanageOutcome, Validation,
};
