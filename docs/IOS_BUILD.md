# iPhone / iPad 下载、构建与自签

VCP Mobile 为运行 iOS/iPadOS 26.0 或更新系统的 arm64 真机提供无签名应用。安装者负责授权、签名和安装。

## 从 GitHub Release 下载

维护者为 `vX.Y.Z` 标签点击一次 **Publish release**，工作流即从同一标签构建 Android 与 iOS。构建、核验成功后，对应版本的 **Assets** 提供以下文件，每个文件都有同名追加 `.sha256` 的校验文件。[发布页](https://github.com/MRiecy/VCPMobile/releases) · [发布工作流](../.github/workflows/release.yml)

| 文件 | 用途 |
| --- | --- |
| `VCPMobile_vX.Y.Z_arm64-v8a.apk` | 已签名的 Android 安装包。 |
| `VCPMobile_vX.Y.Z_ios-arm64.unsigned.ipa` | 使用接受 IPA 的工具自签，包内含主应用和分享扩展。 |
| `VCPMobile_vX.Y.Z_ios-arm64.app.zip` | 使用需要 `.app` 目录的签名工具时，先解压这份文件。 |

iOS 用户根据签名工具选择其中一种格式，校验下载文件的 SHA-256，再按下文处理主应用和扩展的签名。

## 从 GitHub Actions 手动构建

1. 在 GitHub Actions 选择 **iOS Device Archive**，点击 **Run workflow**，选择要构建的分支。[工作流定义](../.github/workflows/ios-archive.yml)
2. 默认的 `release` 与发布版使用同一优化配置。需要定位调试配置下的问题时选 `debug`。两者都生成供自签的 IPA 和应用 ZIP，调试包在文件名中标有 `debug`。
3. 手动构建的文件在该次运行的 **Artifacts** 下载。除自签包和校验文件外，还保留完整的 `.xcarchive.zip` 和 `manifest.json`。清单记录提交 SHA、profile、Xcode/SDK 版本和归档 SHA-256。解压归档后，主应用位于 `.xcarchive/Products/Applications/`，内嵌扩展位于主应用的 `PlugIns/VCPShare.appex`。
4. 构建或归档核验失败时，在运行页打开失败步骤，查看工具输出。记录提交 SHA、构建配置和该次运行的链接，便于复现。

清单分别记录主应用和分享扩展可执行文件的实际架构与 Mach-O 平台。真机 arm64 产物应显示 `arm64` 和 `IOS`，`IOSSIMULATOR` 表示模拟器。

## 修改工程

| 输入 | 维护位置 |
| --- | --- |
| 最低系统版本和 Apple framework | [Tauri iOS 配置](../src-tauri/tauri.ios.conf.json)。更改系统下限时也要核对 [Swift 插件 manifest](../src-tauri/plugins/vcp-mobile/ios/Package.swift)。 |
| 主应用用途声明、单 Scene 和分享组标识 | [主应用 Info.plist 输入](../src-tauri/Info.ios.plist) |
| XcodeGen 工程模板、分享扩展和原生资源输入 | 在基于官方 Tauri 模板的 [project.yml.hbs](../src-tauri/gen/apple/project.yml.hbs) 中维护主 target、扩展 target、资源与嵌入关系。同一次 `ios init` 根据该模板生成 Xcode 工程。 |
| 原生能力 | [Swift 插件](../src-tauri/plugins/vcp-mobile/ios/Sources/) |
| 本地语音 | [语音构建输入](../src-tauri/runtime-assets/voice/)。裁剪后的 iOS 运行库（`Runtime/` 与 `OrtObjC/`）已作为哈希锁定产物入库，归档直接消费并逐文件核对锁定哈希，不实时编译 ONNX Runtime 或 Swift 绑定；模型与许可证装入应用。 |
| JS 插件运行时 | [QuickJS 构建输入](../src-tauri/runtime-assets/quickjs/)。已锁定的 `libvcp_quickjs.a` 由归档工作流直接做 `SHA-256` 校验；若锁文件尚未登记 iOS 哈希，[iOS 归档工作流](../.github/workflows/ios-archive.yml) 会自动编译并导出运行库产物供下载入库。 |

在仓库根目录运行 `pnpm check:ios`，在 Windows 或 CI 上检查版本管理的工程输入，并运行归档校验逻辑的 Node 测试。实际 Swift 编译、链接和产物核验由 macOS 工作流完成。更新说明时请使用对应提交的结果，分别记录本地检查、归档和设备运行情况。

## 分享扩展与自签

用户通过系统分享面板将内容保存到扩展，再打开 VCP Mobile 选择助手。扩展把交付清单与文件写入 App Group 容器，主应用读取并导入附件。扩展 bundle 包含原生入口、Info.plist 和自己的隐私清单。

重签时同时处理主应用和内嵌的 `.appex`，为每个 target 准备对应的 App ID、签名身份和 provisioning profile。仓库默认的主 bundle ID 为 `com.vcp.avatar`，扩展为 `com.vcp.avatar.share`，共享 App Group 为 `group.com.vcp.avatar`。两个 target 的 Xcode 签名配置引用同一份 [App Group entitlement 输入](../src-tauri/gen/apple/VCPShare/AppGroups.entitlements)。使用自己的标识时，确保两份 profile 都授权同一组，两个签名中的 `com.apple.security.application-groups` 与各自 Info.plist 的 `VCPShareAppGroup` 均使用该组名。先签扩展，再签主应用，并保留两者的版本对应关系、扩展入口和 `com.apple.share-services` 声明。

分享接收是否可用，以本次安装能否取得 App Group 共享容器为准，不按免费或付费账号判断。自签工具若改写了组名，须同步核对主应用与扩展最终签名、profile 和 Info.plist 中的实际组名；仅改 bundle ID 不会自动修正这些配置。

共享容器不可用时，主应用在启动和回前台的自动检查保持安静；用户主动从其他 App 分享时，扩展说明当前安装无法接收，并提示在 VCPMobile 内直接选择文件或粘贴文字。应用不会用私有临时目录替代共享容器，也不会将无法交付的内容显示为已保存。

归档验证覆盖打包内容。签名后的授权、系统分享面板能否展示扩展，以及设备上的使用体验，需在最终签名安装后确认。

主应用的持续后台聊天任务还依赖 `UIBackgroundModes` 中的 `processing` 和 `BGTaskSchedulerPermittedIdentifiers` 中的 `<主应用 bundle ID>.chat.*`。Xcode 构建时展开 bundle ID。如果自签工具改了主应用标识，也应在签名前把已展开的任务标识改成对应前缀。
