import type { ConfigDomain, FieldIssue } from '../../../core/config/generated/config';
import type { SettingsFieldPath } from '../../../core/config/fields';

export const CONFIG_DOMAIN_LABELS: Record<ConfigDomain, string> = {
  identity: '用户身份与账号', server: '主服务器', log: '日志连接',
  hub: 'VChat 中枢',
  distributed: '分布式', conversation: '对话辅助', voice: '语音', navigation: '侧栏排序',
  jev: 'JEV',
  preferences: '本地偏好',
};

const FIELD_LABELS: Record<SettingsFieldPath, string> = {
  'identity.userName': '用户名',
  'server.url': 'Chat 服务器地址', 'server.apiKey': 'Chat API Key', 'server.endpointMode': 'Chat 请求入口',
  'server.humanToolToken': 'HumanTool 独立令牌', 'server.humanToolUrl': 'HumanTool 独立地址',
  'server.adminUsername': '管理员账号', 'server.adminPassword': '管理员密码', 'server.fileKey': '图床密钥',
  'log.url': '日志服务器地址', 'log.key': '日志鉴权 Key',
  'hub.standaloneMode': '单机模式', 'hub.onboardingSettled': '引导完成标记', 'hub.url': '中枢地址', 'hub.token': '中枢访问令牌',
  'distributed.enabled': '分布式连接开关', 'distributed.wsUrl': '分布式服务器地址',
  'distributed.vcpKey': '分布式鉴权 Key', 'distributed.deviceName': '设备名称',
  'conversation.topicSummaryModel': '话题总结模型',
  'conversation.pdfProcessingMode': 'PDF 解析模式',
  'voice.connection.apiBaseUrl': '语音 API 地址', 'voice.connection.apiKey': '语音 API Key',
  'voice.asr.stream': '流式识别结果', 'voice.asr.inputEncoding': '语音输入编码', 'voice.asr.language': '识别语言',
  'voice.tts.stream': '流式朗读', 'voice.tts.voice': '朗读音色', 'voice.tts.mode': '音色模式',
  'voice.tts.cloneSampleId': '复刻参考音频',
  'voice.guidance.rules': '风格指导规则',
  'voice.vad.sensitivity': '人声检测灵敏度', 'voice.vad.endSilenceMs': '说完等待时间',
  'voice.vad.playbackOnsetMs': '朗读时插话确认',
  'navigation.agentOrder': '智能体排序', 'navigation.groupOrder': '群组排序',
  'jev.enabled': '启用 JEV', 'jev.provider': '服务提供商',
  'jev.typesafe.apiUrl': 'TypeSafe API 地址', 'jev.typesafe.apiKey': 'TypeSafe API Key', 'jev.typesafe.model': 'TypeSafe 模型',
  'jev.openrouter.apiUrl': 'OpenRouter API 地址', 'jev.openrouter.apiKey': 'OpenRouter API Key', 'jev.openrouter.model': 'OpenRouter 模型',
  'jev.timeoutMs': '响应超时', 'jev.maxRetries': '最大重试次数', 'jev.retryBaseDelayMs': '重试等待时间',
  'jev.proxyUrl': '代理地址', 'jev.httpReferer': '应用网址', 'jev.appTitle': '应用名称',
  'preferences.theme.themeKey': '主题方案', 'preferences.theme.mode': '明暗模式',
  'preferences.chat.presentationMode': '消息呈现模式',
  'preferences.chat.smoothStreamingEnabled': '流式平滑输出',
  'preferences.chat.messageHapticsEnabled': '消息触感反馈',
  'preferences.chat.toolPresentation': '工具块样式',
  'preferences.chat.toolExpansion': '工具块默认展开',
  'preferences.topic.sortMode': '话题排序方式',
  'preferences.topic.pinnedTopicKeys': '置顶话题',
  'preferences.diary.hiddenFolders': '隐藏日记目录',
  'preferences.diary.folderOrder': '日记目录排序',
  'preferences.diary.collapsedCategories': '折叠日记分类',
  'preferences.guide.completed': '已完成引导',
  'preferences.guide.lastSeenAppVersion': '已读版本号',
  'preferences.client.autoCheckUpdate': '自动检查更新',
  'preferences.client.skippedUpdateVersion': '已跳过更新版本',
  'preferences.client.developerMode': '开发者模式',
};

export function configIssueLabel(issue: FieldIssue): string {
  const field = FIELD_LABELS[`${issue.domain}.${issue.field}` as SettingsFieldPath];
  return field ? `${CONFIG_DOMAIN_LABELS[issue.domain]} · ${field}` : CONFIG_DOMAIN_LABELS[issue.domain];
}
