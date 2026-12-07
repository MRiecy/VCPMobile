use serde::{Deserialize, Serialize};

pub const VCP_MOBILE_CLI_TOOL_NAME: &str = "VCPMobileCLI";

const MANIFEST_DESCRIPTION: &str =
    "手机端私有 Alpine Linux 沙箱中的非交互 Bash 执行器：持久 /workspace 工作区、后台 Job 与游标分页输出，覆盖文件、脚本、数据处理与网络/SSH 类任务。";

const INVOCATION_DESCRIPTION: &str = r#"VCPMobileCLI — 在手机 Alpine 沙箱执行非交互 bash 命令与管理后台 Job。

action: run | poll | cancel | list（未知 action 拒绝）

- run：command(必填) + description / cwd(默认 /workspace) / timeout_ms(默认30min,范围1s–12h) / run_in_background(默认false)
  长任务必须 run_in_background=true；前台最多等8s返回 job_id，state=running 时用 poll 跟踪
- poll：job_id(必填) + cursor / max_output_bytes(默认64KiB) / wait_ms(≤8s)
- cancel：job_id(必填)
- list：无参 → 当前 Job 摘要（找回 job_id）

输出：job.state / stdout / stderr / exit_code；exit_code≠0 或 state=failed 时先读 stderr

调用格式：
<<<[TOOL_REQUEST]>>>
tool_name:「始」VCPMobileCLI「末」,
action:「始」run「末」,
command:「始」...「末」
<<<[END_TOOL_REQUEST]>>>"#;

const INVOCATION_EXAMPLE: &str = r#"同步执行:
<<<[TOOL_REQUEST]>>>
tool_name:「始」VCPMobileCLI「末」,
action:「始」run「末」,
command:「始」find . -maxdepth 3 -type f | sort「末」,
description:「始」列出工作区文件「末」
<<<[END_TOOL_REQUEST]>>>

后台执行:
<<<[TOOL_REQUEST]>>>
tool_name:「始」VCPMobileCLI「末」,
action:「始」run「末」,
command:「始」python3 train.py「末」,
description:「始」运行本地训练任务「末」,
timeout_ms:「始」21600000「末」,
run_in_background:「始」true「末」
<<<[END_TOOL_REQUEST]>>>

查询任务:
<<<[TOOL_REQUEST]>>>
tool_name:「始」VCPMobileCLI「末」,
action:「始」poll「末」,
job_id:「始」job_01J...「末」,
cursor:「始」c_42...「末」,
max_output_bytes:「始」65536「末」,
wait_ms:「始」8000「末」
<<<[END_TOOL_REQUEST]>>>

取消任务:
<<<[TOOL_REQUEST]>>>
tool_name:「始」VCPMobileCLI「末」,
action:「始」cancel「末」,
job_id:「始」job_01J...「末」
<<<[END_TOOL_REQUEST]>>>"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VcpMobileCliManifest {
    pub manifest_version: String,
    pub name: String,
    pub version: String,
    pub display_name: String,
    pub description: String,
    pub author: String,
    pub plugin_type: String,
    pub entry_point: VcpMobileCliEntryPoint,
    pub communication: VcpMobileCliCommunication,
    pub capabilities: VcpMobileCliCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcpMobileCliEntryPoint {
    #[serde(rename = "type")]
    pub kind: String,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcpMobileCliCommunication {
    pub protocol: String,
    pub timeout: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VcpMobileCliCapabilities {
    pub invocation_commands: Vec<VcpMobileCliInvocationCommand>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VcpMobileCliInvocationCommand {
    pub command_identifier: String,
    pub description: String,
    pub example: String,
}

/// 唯一规范 manifest 构造器。本地导出与未来 Distributed adapter 必须调用这里。
pub fn vcp_mobile_cli_manifest() -> VcpMobileCliManifest {
    VcpMobileCliManifest {
        manifest_version: "1.0.0".to_string(),
        name: VCP_MOBILE_CLI_TOOL_NAME.to_string(),
        version: "1.0.0".to_string(),
        display_name: "VCP Mobile CLI".to_string(),
        description: MANIFEST_DESCRIPTION.to_string(),
        author: "VCPMobile".to_string(),
        plugin_type: "synchronous".to_string(),
        entry_point: VcpMobileCliEntryPoint {
            kind: "mobile".to_string(),
            command: "native".to_string(),
        },
        communication: VcpMobileCliCommunication {
            protocol: "mobile".to_string(),
            timeout: 30_000,
        },
        capabilities: VcpMobileCliCapabilities {
            invocation_commands: vec![VcpMobileCliInvocationCommand {
                command_identifier: VCP_MOBILE_CLI_TOOL_NAME.to_string(),
                description: INVOCATION_DESCRIPTION.to_string(),
                example: INVOCATION_EXAMPLE.to_string(),
            }],
        },
    }
}

pub fn serialize_vcp_mobile_cli_manifest() -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(&vcp_mobile_cli_manifest())
}

/// 前端 `invoke<string>('get_vcp_mobile_cli_manifest')` 得到 canonical JSON 文本。
/// 文本由唯一 typed manifest 构造器生成，使用两空格缩进且没有结尾换行；
/// 复制/导出侧不得二次 stringify。
#[tauri::command]
pub fn get_vcp_mobile_cli_manifest() -> Result<String, String> {
    serialize_vcp_mobile_cli_manifest().map_err(|error| error.to_string())
}
