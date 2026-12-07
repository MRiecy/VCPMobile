//! VCPMobileCLI 的协议切片、Android 运行时、工作区文件桥与原生桥接预留接口。
//!
//! 本模块拥有工具身份、Human Tool 请求解析/校验、结果投影合同、PRoot 运行时与 `/workspace` 管理；
//! 多轮 Agent loop 由 VCPToolBox 拥有，手机侧只承担单次 action 的幂等执行（runtime）。

#[allow(dead_code)]
mod ledger;
pub mod manifest;
pub mod native_bridge;
#[allow(dead_code)]
mod output;
#[allow(dead_code)]
pub mod profile;
#[allow(dead_code)]
pub mod protocol;
#[allow(dead_code)]
pub mod provision;
#[allow(dead_code)]
pub mod result;
pub mod runtime;
pub mod terminal;
pub mod workspace;

pub use manifest::get_vcp_mobile_cli_manifest;
pub use runtime::{
    execute_vcp_mobile_cli_action, get_vcp_mobile_cli_status, MobileCliRuntimeState,
};
pub use terminal::{
    close_vcp_mobile_cli_terminal, open_vcp_mobile_cli_terminal, read_vcp_mobile_cli_terminal,
    resize_vcp_mobile_cli_terminal, write_vcp_mobile_cli_terminal,
};
pub use workspace::{
    create_vcp_cli_workspace_dir, delete_vcp_cli_workspace_entry,
    import_file_to_vcp_cli_workspace, list_vcp_cli_workspace, read_vcp_cli_workspace_file,
    stage_vcp_cli_workspace_file_for_chat,
};
