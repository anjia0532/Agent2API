//! 两件事在这里被分开：**独立 FULL-auth 边界的身份**（scoped runtime）与
//! **此刻有没有执行体**（suspended）。历史上它们是同一份名单，千问办公接入
//! 之后必须拆开 —— 它既是 scoped runtime，又已经有执行体了。

pub const BUILTIN_SUBSCRIPTION_IDS: [&str; 5] = [
    "claude-subscription",
    "codex-subscription",
    "chatgpt-subscription",
    "copilot-subscription",
    "gemini-subscription",
];

/// **scoped runtime**（使用独立 FULL-auth 边界的稳定身份）的完整名单。
///
/// 它决定的是**语义**，不是**可用性**：这些家的凭证以完整形态交给宿主、
/// 错误走严格投影（`plugin_host/strict_errors.rs`）、目录刷新要求同一次往返
/// 里带回真实远程快照（`plugin_host/rpc.rs`）。名单里的家可能正在跑，也可能
/// 停用 —— 「有没有执行体」看 [`is_suspended`]。
const SCOPED_RUNTIME_IDS: [&str; 13] = [
    "cursor",
    "devin",
    "factory",
    "zed",
    "grok",
    "minimax-code",
    "minimax-code-global",
    "qwenwork",
    // 千问办公国际版（`qwenwork-intl`）与国内版同协议、同凭证形态，
    // 因此同属 scoped runtime —— 漏了它两版的错误投影会不一样。
    "qwenwork-intl",
    "qwenwork-enterprise",
    "kimi-work",
    "opendesign",
    "nous-portal",
];

/// 目前**没有执行体**的路线（保留存量账号与稳定身份，不提供添加入口与调用）。
///
/// ── 千问办公国内版为什么不在里面 ──────────────────────────────
/// 它已由「提供商增强」插件实现（Rust，见 Agent2Providers 的 `qwenwork`）。
/// 留在停用名单里会让 `is_executable_provider` 恒为假
/// （`!is_suspended(id) && serves_provider(id)`），于是插件装了也不被认作执行体
/// —— 症状是「账号加得上，请求永远没有上游」，而日志里看不出任何异常。
///
/// ── 千问办公**国际版**为什么在停用名单里（2026-11-03）────────────
/// 与「没有实现」不同：它的对话/余额链路是通的，卡住的是**登录**——用户点了
/// 添加账号也加不上，留着入口只会让人反复失败。上游对国际站只接受它自己注册的
/// 回调地址（`https://gateway.qwenwork.ai/oauth/callback`），本机回环一律被拒；
/// 设备码入口又已整体停用（对任何请求都回 400），授权码因此回不到我们手里。
/// 所以先从可见列表里摘掉：`is_suspended` 会让注册、添加、目录刷新全部跳过它，
/// 但身份仍在 [`SCOPED_RUNTIME_IDS`] 里 —— 已存在的记录照旧能显示与被识别。
/// 上游哪天放开回调白名单，把它从这份名单里移出即可（插件侧代码不用动）。
///
/// `qwenwork-enterprise`（企业旗舰版）同样停用：插件要另立 provider
/// （企业自己的域名）。
///
/// ── Kiro 为什么在 2026-11 移出这两份名单 ─────────────────────
/// 它已由「提供商增强」插件实现（Rust，见 Agent2Providers 的 `kiro`）。
/// 留在 [`SUSPENDED_IDS`] 里会让 `is_executable_provider` 恒为假，症状与
/// 千问办公国内版完全一样：插件装了、账号也加得上，但界面上看不到这家。
/// 同时从 [`SCOPED_RUNTIME_IDS`] 移出：Kiro 的凭证、错误码与目录快照都由
/// 插件自己定义，不再需要网关的严格投影与「同一次往返必带远程快照」约束。
///
/// ── CodeBuddy（`buddy`）为什么在停用名单里（2026-11）──────────
/// 这是**产品取舍**，不是「没有实现」：本项目的上游身份只有 WorkBuddy 一家，
/// CodeBuddy 渠道不再作为可选供应商提供。插件里那家仍然完整（`buddy`），
/// 因此这里只摘入口、不删实现 —— 与上面几家（qwenwork-intl 等）同一套做法：
///   · `is_suspended` 让注册、添加账号入口、目录刷新全部跳过它
///     （`pack_view` 的 providers 列表直接把它过滤掉，所以「添加账号」里不再出现）；
///   · 存量 `buddy` 账号记录**数据仍留在库里、身份仍被识别**（`is_known_provider_id`
///     为真，导入导出与错误分类照旧按这家处理），但按 `store_view::account_visible`
///     的口径**从界面隐藏** —— 与 qwenwork-intl 停用时的行为完全一致；
///   · 想恢复只需把 `"buddy"` 从本名单移出，插件侧代码不用动。
///
/// 注意**不要**顺手去动 `core::client::catalog` 里那条 `id: "codebuddy"`：
/// 那是**入站客户端识别**（判断是哪个客户端在调本网关，用于日志与报表归类），
/// 与「上游渠道供应商」是两套完全不同的表，删了会让 CodeBuddy 客户端的请求
/// 从报表里掉进 `other`。同理 `agents` / `login` 里的 `CodeBuddy` 字样是
/// WorkBuddy 官方客户端的**引擎名与登录域**（`CodeBuddyExtension` 凭证目录、
/// `codebuddy.cn`），删了会直接打断 WorkBuddy 自己的凭证发现与网页登录。
const SUSPENDED_IDS: [&str; 18] = [
    "cursor",
    "devin",
    "factory",
    "zed",
    "grok",
    "minimax-code",
    "minimax-code-global",
    "qwenwork-intl",
    "qwenwork-enterprise",
    "kimi-work",
    "opendesign",
    "nous-portal",
    "claude-subscription",
    "codex-subscription",
    "chatgpt-subscription",
    "copilot-subscription",
    "gemini-subscription",
    // CodeBuddy 渠道：产品取舍（只留 WorkBuddy），见上方说明。
    "buddy",
];

/// 本家是不是「千问办公」那一族（国内版 / 国际版 / 企业版）。
///
/// 严格错误投影要对这三个 id 用同一套业务码表（`strict_error_codes` 的
/// `qwen_number`），所以判据只有这一份，别在别处再写一遍 id 清单。
pub(crate) fn is_qwenwork_family(id: &str) -> bool {
    matches!(id, "qwenwork" | "qwenwork-intl" | "qwenwork-enterprise")
}

pub(crate) fn is_runtime_identity(id: &str) -> bool {
    BUILTIN_SUBSCRIPTION_IDS.contains(&id) || SCOPED_RUNTIME_IDS.contains(&id)
}

/// 这条路线此刻有没有执行体。
pub fn is_suspended(id: &str) -> bool {
    SUSPENDED_IDS.contains(&id)
}
