// 稳定 ID 仍用于存量账号；Rust 执行体恢复前不开放添加和调用。
// Kiro 已由「提供商增强」插件实现（2026-11），与后端
// `core/providers/availability.rs` 的 SUSPENDED_IDS 同步移出。
// Kimi Work（`kimi-work`）同理由「提供商增强」插件实现（2026-11，手机验证码 /
// 本机凭证 / 模型 Key 三种登录），后端 SUSPENDED_IDS 已移出；这份名单必须
// 一起改，否则后端注册好了、前端仍然不渲染这张卡 —— 症状正是「插件加载了
// 44 家，但添加账号里找不到 Kimi Work」，日志里也不会留下任何痕迹。
export const SUSPENDED_PROVIDER_IDS: ReadonlySet<string> = new Set([
  'cursor',
  'devin',
  'factory',
  'zed',
  'grok',
  'minimax-code',
  'minimax-code-global',
  // 千问办公国际版：登录链路被上游挡住（只认它自己的回调地址），
  // 添加不了账号，先从可见列表摘掉；国内版 (`qwenwork`) 不受影响。
  'qwenwork-intl',
  'qwenwork-enterprise',
  'opendesign',
  'nous-portal',
  'claude-subscription',
  'codex-subscription',
  'chatgpt-subscription',
  'copilot-subscription',
  'gemini-subscription',
])

export function isSuspendedProvider(id: string): boolean {
  return SUSPENDED_PROVIDER_IDS.has(id)
}

// LobsterAI 的新增入口**恢复显示**（2026-11-12）：此前因为封号风险摘掉，
// 现在插件侧改用「手机验证码登录」（admin_action 的 login.sms-send /
// login.sms-verify），不再依赖本机 loopback 回调，远端网关也能加号；
// 要不要加由用户在界面上自己决定，入口不该由前端单方面藏掉。
// 存量账号的显示与调用这条从来没有受影响。

export function isAddAccountProviderHidden(id: string): boolean {
  return isSuspendedProvider(id)
}
