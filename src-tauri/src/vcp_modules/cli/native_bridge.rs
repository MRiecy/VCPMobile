//! CLI 原生能力桥预留接口。
//!
//! 暂不耦合现有分布式/插件实现，待插件系统重构完成后由宿主侧注入具体实现，
//! 用于向容器内 `vcp` 命令与可选提权宿主（Shizuku / Root）暴露手机端原生能力。

#![allow(dead_code)]

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 原生能力桥当前可用的权限层级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliBridgePrivilegeTier {
    /// 普通 App 沙箱（零额外权限：状态/剪贴板/通知/分享）。
    AppSandbox,
    /// Shizuku 无线调试通道（UID 2000，可查看全机进程与系统管理）。
    Shizuku,
    /// Root 权限通道（UID 0，如 Magisk / KernelSU / APatch）。
    Root,
}

/// 预留给容器内 `vcp` 命令调用的原生能力分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliNativeCapability {
    DeviceStatus,
    Clipboard,
    Notification,
    FileShare,
    HostShell,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CliNativeBridgeRequest {
    pub capability: CliNativeCapability,
    pub action: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CliNativeBridgeResponse {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

/// 宿主原生能力桥抽象。
///
/// 未来插件重构完成后：
/// 1. 宿主启动本机回环 Bridge 并通过 `container_env()` 向 PRoot 注入连接地址与一次性 token；
/// 2. 容器内 `/usr/local/bin/vcp` 请求经 Bridge 转发至 `dispatch()`；
/// 3. 通过 `MobileCliRuntimeState::set_native_bridge(...)` 注入即可，无需修改 CLI 核心状态机。
#[async_trait]
pub trait CliNativeBridge: Send + Sync {
    fn privilege_tier(&self) -> CliBridgePrivilegeTier {
        CliBridgePrivilegeTier::AppSandbox
    }

    fn capabilities(&self) -> Vec<CliNativeCapability> {
        Vec::new()
    }

    /// 注入进容器进程的环境变量（如 `VCP_BRIDGE_ADDR`、`VCP_BRIDGE_TOKEN`）。
    fn container_env(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    async fn dispatch(
        &self,
        request: CliNativeBridgeRequest,
    ) -> Result<CliNativeBridgeResponse, String>;
}

/// 默认占位实现：在插件系统接入前保持零开销与明确降级。
#[derive(Debug, Default)]
pub struct NoopCliNativeBridge;

#[async_trait]
impl CliNativeBridge for NoopCliNativeBridge {
    async fn dispatch(
        &self,
        _request: CliNativeBridgeRequest,
    ) -> Result<CliNativeBridgeResponse, String> {
        Err("native_bridge_unavailable: CLI native bridge is reserved for the refactored plugin system".to_string())
    }
}
