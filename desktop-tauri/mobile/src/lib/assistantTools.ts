/**
 * AI 助手的工具集（手机端）。
 *
 * ── 为什么手机端也要有工具表 ──────────────────────────────────
 * 后端的 `/api/assistant/chat` 有一条产品口径（见 `config::AssistantConfig::
 * system_prompt`）：**一只工具都没勾 → 不注入系统提示词**。而系统提示词正是
 * 告诉模型「你是 Agent2API 的内置助手，管的是本机模型转发配置」的那段话。
 * 手机端早先只发 messages、不带 tools，于是模型拿到的是一个没有身份设定的
 * 通用对话 —— 用户问「各账号余额」，它答成了银行账户余额。
 *
 * 原有九只操作/查询工具、共享的六只诊断工具、图片工具，以及附件读取 / 账号
 * 文件导入工具都走**网关的管理 API**（手机端本来就在用那些接口），不经过桌面
 * 壳的桥。
 *
 * ── 与桌面端的差异 ────────────────────────────────────────────
 *   · 执行层从 `window.workbuddyDesktop` 换成 `api/gateway` 的 HTTP 调用；
 *   · 自定义提供商（`custom-` 前缀）的读写走 `/api/custom-providers`；
 *   · 写操作与额度消耗遵守同一份 confirm / full 配置，手机端用确认弹窗展示参数；
 *     未勾选的工具不进入请求，执行入口仍须再次核对权限。
 */

import {
  fetchAccounts,
  fetchAccountUsage,
  fetchManage,
  fetchUsageSnapshot,
  setAccountEnabled,
  setModelEnabled,
  type Account,
  type ManageModel,
} from '../api/gateway'
import { apiCall } from '../api/client'
import { accountName } from '../lib/format'
import { createBalanceTool } from '../../../ui-shared/assistant-read-balance'
import { t } from '../i18n'
import { ASSISTANT_READ_TOOLS } from './assistant-read-tools'
import { ASSISTANT_IMAGE_TOOLS } from './assistant-image-tools'
import {
  createAccountImportTool,
  createAttachmentReadTool,
} from '../../../ui-shared/assistant-account-import-tools'
import type { ImageAsset, ImageToolContext } from '../../../ui-shared/assistant-image-tools'
import { checkToolSignal, providerGroups, runToolBatch } from '../../../ui-shared/assistant-tool-execution'
import { safeText } from '../../../ui-shared/assistant-read-data'
import { isCustomModelProvider, readCustomModelView, removeCustomMapping, setCustomBinding, setCustomCapabilities } from './assistant-custom-models'

export type ToolResult = { text: string; summary: string; images?: ImageAsset[] }

export type AssistantTool = {
  id: string
  label: string
  kind: 'read' | 'write' | 'run'
  desc: string
  params: Record<string, unknown>
  plan?: (args: Record<string, unknown>) => { lead: string; table?: { head: string[]; rows: string[][] }; note?: string }
  redactArgs?: (args: Record<string, unknown>) => Record<string, unknown>
  run: (args: Record<string, unknown>, context?: ImageToolContext) => Promise<ToolResult>
}

/* ─── 入参读取（模型给的东西不一定守规矩，坏值一律当缺）── */

function str(value: unknown, max = 256): string {
  return typeof value === 'string' ? value.trim().slice(0, max) : ''
}
function bool(value: unknown): boolean | undefined {
  return typeof value === 'boolean' ? value : undefined
}
function num(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) ? value : undefined
}
function rows(value: unknown): Array<Record<string, unknown>> {
  return Array.isArray(value)
    ? value.filter((item): item is Record<string, unknown> => Boolean(item) && typeof item === 'object')
    : []
}

/** 分页：模型与映射共用（一页塞太多会撑爆上下文窗口） */
const PAGE_DEFAULT = 100
const PAGE_MAX = 500

function paginate<T>(items: T[], offset: number, limit: number) {
  const start = Math.min(offset, items.length)
  const end = Math.min(start + limit, items.length)
  return {
    meta: {
      total: items.length,
      offset: start,
      limit,
      returned: end - start,
      hasMore: end < items.length,
      ...(end < items.length ? { nextOffset: end } : {}),
    },
    items: items.slice(start, end),
  }
}

/** 账号点名：id 精确 > 名字精确 > 名字子串（唯一命中才算） */
function findAccount(accounts: Account[], ref: string): Account {
  const needle = ref.trim()
  if (!needle) throw new Error(t('没给账号名'))
  const byId = accounts.find(row => row.id === needle)
  if (byId) return byId
  const exact = accounts.filter(row => accountName(row) === needle)
  if (exact.length === 1) return exact[0]
  const fuzzy = accounts.filter(row => accountName(row).includes(needle))
  if (fuzzy.length === 1) return fuzzy[0]
  const candidates = (exact.length ? exact : fuzzy).map(accountName).slice(0, 6)
  if (!candidates.length) throw new Error(t('没有找到账号「{name}」', { name: needle }))
  throw new Error(
    t('「{name}」匹配到多个账号：{list}，请用完整账号名重试', {
      name: needle,
      list: candidates.join('、'),
    }),
  )
}

async function readAccounts(): Promise<Account[]> {
  const data = await fetchAccounts()
  // 全局队列 = priority 升序（后端 priority 越小越靠前）
  return (data.accounts || [])
    .slice()
    .sort((a, b) => Number(a.priority ?? 0) - Number(b.priority ?? 0))
}

async function readModels(): Promise<{ models: ManageModel[]; mappings: Record<string, unknown>[] }> {
  const [view, custom] = await Promise.all([fetchManage(), readCustomModelView()])
  if (!Array.isArray(view.models)) throw new Error(t('读取模型清单失败'))
  const mappings = (view as { mappings?: Record<string, unknown>[] }).mappings
  return { models: [...view.models, ...custom.models] as ManageModel[], mappings: [...(mappings || []), ...custom.mappings] }
}

/* ─── 原有工具（诊断读取由 assistant-read-tools 共享）── */

/** 1 · 获取模型列表（只读，分页） */
const listModels: AssistantTool = {
  id: 'list_models',
  label: t('获取模型列表'),
  kind: 'read',
  desc: '分页读取各提供商的模型清单（模型 ID、所属提供商、是否启用、已挂的映射名）。回答「有哪些模型」「哪些模型在多家重复」「某个名字挂在哪」这类问题之前先调用它。\n\n结果分页：响应里带 total / offset / limit / returned / hasMore / nextOffset。hasMore 为 true 时用 nextOffset 继续取，直到取完；不要只看第一页就下结论。',
  params: {
    type: 'object',
    properties: {
      provider: { type: 'string', description: '只看某一家（提供商 id）；不填 = 全部' },
      keyword: { type: 'string', description: '按模型 ID 或映射名做子串过滤；不填 = 不过滤' },
      enabledOnly: { type: 'boolean', description: 'true = 只看已启用的模型' },
      section: { type: 'string', enum: ['models', 'mappings', 'both'], description: '默认 both；模型与映射各自分页' },
      offset: { type: 'number', description: '本页起点（从 0 开始）；翻页时传上一页的 nextOffset' },
      limit: { type: 'number', description: `每页条数（默认 ${PAGE_DEFAULT}，最多 ${PAGE_MAX}）` },
    },
  },
  run: async args => {
    const provider = str(args.provider, 64).toLowerCase()
    const keyword = str(args.keyword, 128).toLowerCase()
    const enabledOnly = bool(args.enabledOnly) === true
    const offset = Math.max(0, Math.round(num(args.offset) ?? 0))
    const limit = Math.max(1, Math.min(PAGE_MAX, Math.round(num(args.limit) ?? PAGE_DEFAULT)))

    const section = str(args.section) || 'both'
    if (!['models', 'mappings', 'both'].includes(section)) throw new Error(t('section 只能是 models / mappings / both'))
    const data = await readModels()
    const filtered = data.models.filter(row => {
      if (provider && str(row.provider).toLowerCase() !== provider) return false
      if (enabledOnly && row.enabled !== true) return false
      if (!keyword) return true
      const hay = [str(row.id), str(row.name), ...(row.aliases || [])].join(' ').toLowerCase()
      return hay.includes(keyword)
    })
    const page = paginate(
      filtered.map(row => ({
        provider: str(row.provider),
        providerLabel: str(row.providerLabel) || str(row.provider),
        id: str(row.id),
        enabled: row.enabled === true,
        kind: row.kind || 'chat',
        supports_image_generation: row.supports_image_generation === true,
        supports_image_editing: row.supports_image_editing === true,
        aliases: Array.isArray(row.aliases) ? row.aliases : [],
      })),
      offset,
      limit,
    )
    const mappings = data.mappings.filter(row => (!provider || str(row.provider).toLowerCase() === provider)
      && (!enabledOnly || row.enabled === true)
      && (!keyword || [str(row.alias), str(row.target)].join(' ').toLowerCase().includes(keyword)))
    const mappingPage = paginate(mappings.map(row => ({
      provider: str(row.provider), alias: str(row.alias), target: str(row.target),
      enabled: row.enabled === true, isDefault: row.isDefault === true, dangling: row.dangling === true,
    })), offset, limit)
    return {
      text: JSON.stringify({
        ...(section !== 'mappings' ? { models: { ...page.meta, items: page.items } } : {}),
        ...(section !== 'models' ? { mappings: { ...mappingPage.meta, items: mappingPage.items } } : {}),
      }),
      summary: section === 'mappings' ? t('{n} 条映射', { n: mappingPage.meta.total }) : t('{n} 个模型', { n: page.meta.total }),
    }
  },
}

const listAccountBalance: AssistantTool = createBalanceTool({
  accounts: () => fetchAccounts(),
  usageSnapshot: () => fetchUsageSnapshot(),
  refreshBalance: id => fetchAccountUsage(id),
}, t)

/** 3 · 启用 / 禁用模型（改动） */
const setModelEnabledTool: AssistantTool = {
  id: 'set_model_enabled',
  label: t('启用 / 禁用模型'),
  kind: 'write',
  desc: '开启或关闭某几个模型在网关上的可用性（粒度是「提供商 × 模型」）。禁用后下游请求不再路由到它。一次可以改多个。',
  params: {
    type: 'object',
    properties: {
      items: {
        type: 'array',
        description: '要改的模型列表',
        items: {
          type: 'object',
          properties: {
            provider: { type: 'string', description: '提供商 id' },
            id: { type: 'string', description: '模型 ID' },
            enabled: { type: 'boolean', description: 'true = 启用，false = 禁用' },
          },
          required: ['provider', 'id', 'enabled'],
        },
      },
    },
    required: ['items'],
  },
  run: async (args, context) => {
    // 允许用映射名（对外名）定位模型：先按上游 ID 精确匹配，匹配不到再按映射表解析。
    const view = await readModels()
    const resolve = (provider: string, idOrAlias: string) => {
      const direct = view.models.some(row => str(row.provider) === provider && str(row.id) === idOrAlias)
      if (direct) return { provider, id: idOrAlias }
      const mapped = view.mappings.find(row => str(row.alias) === idOrAlias
        && (!provider || str(row.provider) === provider))
      return mapped ? { provider: str(mapped.provider), id: str(mapped.target) } : { provider, id: idOrAlias }
    }
    return runToolBatch(rows(args.items), context, async item => {
      const provider = str(item.provider)
      const raw = str(item.id)
      const enabled = bool(item.enabled)
      if (!provider || !raw || enabled === undefined) throw new Error(t('参数不完整（需要 provider / id / enabled）'))
      const { provider: targetProvider, id } = resolve(provider, raw)
      if (isCustomModelProvider(targetProvider)) await setCustomBinding(targetProvider, id, id, enabled, context)
      else await setModelEnabled({ provider: targetProvider, id, enabled })
      return `${enabled ? t('启用') : t('禁用')} ${targetProvider}/${id}`
    }, t)
  },
}

/** 4 · 设置模型映射 ID（改动） */
const setModelMapping: AssistantTool = {
  id: 'set_model_mapping',
  label: t('设置模型映射 ID'),
  kind: 'write',
  desc: '给模型新增或删除映射名（对外名）。同一对外名可以在多个提供商各挂一条：下游用同一个名字请求，网关按账号优先级主备切换；也可以给不同家的同名模型各加前缀来精确指定某一家。一次可以改多条。删掉的映射名只是不再对外可用，不删任何模型。`action=add` 且 `disableSource=true` 时同时禁用上游原名，做到「只保留新映射名」。',
  params: {
    type: 'object',
    properties: {
      items: {
        type: 'array',
        description: '要改的映射列表',
        items: {
          type: 'object',
          properties: {
            provider: { type: 'string', description: '提供商 id' },
            id: { type: 'string', description: '上游模型 ID' },
            alias: { type: 'string', description: '要新增 / 删除的映射名（对外名）' },
            action: { type: 'string', enum: ['add', 'remove'], description: 'add = 新增，remove = 删除' },
            disableSource: { type: 'boolean', description: '仅 add 有效：同时禁用上游原名' },
          },
          required: ['provider', 'id', 'alias', 'action'],
        },
      },
    },
    required: ['items'],
  },
  run: async (args, context) => runToolBatch(rows(args.items), context, async item => {
    const provider = str(item.provider)
    const target = str(item.id)
    const alias = str(item.alias, 128)
    const action = str(item.action)
    if (!provider || !target || !alias || !['add', 'remove'].includes(action)) throw new Error(t('参数不完整（需要 provider / id / alias / action）'))
    if (isCustomModelProvider(provider)) {
      if (action === 'remove') await removeCustomMapping(provider, alias, target, context)
      else await setCustomBinding(provider, alias, target, true, context)
    } else {
      await apiCall(`/api/models/mappings${action === 'remove' ? '/remove' : ''}`, { method: 'POST', body: { provider, target, alias } })
    }
    if (action === 'add' && bool(item.disableSource) === true) {
      if (isCustomModelProvider(provider)) await setCustomBinding(provider, target, target, false, context)
      else await setModelEnabled({ provider, id: target, enabled: false })
      return t('新增 {alias} → {provider}/{target}，并禁用原名', { alias, provider, target })
    }
    return `${action === 'remove' ? '删除' : '新增'} ${alias} → ${provider}/${target}`
  }, t),
}

/** 5 · 修改模型能力（改动） */
const CAPABILITY_KEYS = [
  'maxInputTokens',
  'maxOutputTokens',
  'supportsToolCall',
  'supportsImages',
  'supportsVideo',
  'supportsReasoning',
] as const

const CAPABILITY_LABELS: Record<string, string> = {
  maxInputTokens: t('上下文窗口'),
  maxOutputTokens: t('最大输出 Token'),
  supportsToolCall: t('工具调用'),
  supportsImages: t('图片识别'),
  supportsVideo: t('视频识别'),
  supportsReasoning: t('深度推理'),
}

const setModelCapability: AssistantTool = {
  id: 'set_model_capability',
  label: t('修改模型能力'),
  kind: 'write',
  desc: '修改某个模型对下游声明的能力位：上下文窗口、最大输出 Token、工具调用 / 图片 / 视频 / 深度推理四个布尔位。只传要改的键；布尔位给 null 表示恢复上游原值。',
  params: {
    type: 'object',
    properties: {
      provider: { type: 'string', description: '提供商 id' },
      id: { type: 'string', description: '模型 ID' },
      capabilities: {
        type: 'object',
        description: '要改的能力位（只写要改的键）',
        properties: {
          maxInputTokens: { type: ['number', 'null'], description: '上下文窗口（token 数）' },
          maxOutputTokens: { type: ['number', 'null'], description: '最大输出 token 数' },
          supportsToolCall: { type: ['boolean', 'null'], description: '是否支持工具调用' },
          supportsImages: { type: ['boolean', 'null'], description: '是否支持图片识别' },
          supportsVideo: { type: ['boolean', 'null'], description: '是否支持视频识别' },
          supportsReasoning: { type: ['boolean', 'null'], description: '是否支持深度推理' },
        },
      },
    },
    required: ['provider', 'id', 'capabilities'],
  },
  run: async (args, context) => {
    checkToolSignal(context)
    const provider = str(args.provider)
    const id = str(args.id)
    const raw = (args.capabilities && typeof args.capabilities === 'object'
      ? args.capabilities
      : {}) as Record<string, unknown>
    const caps: Record<string, unknown> = {}
    for (const key of CAPABILITY_KEYS) {
      if (!(key in raw)) continue
      const value = raw[key]
      if (value === null) {
        caps[key] = null
        continue
      }
      if (key === 'maxInputTokens' || key === 'maxOutputTokens') {
        const value2 = num(value)
        if (value2 === undefined) throw new Error(t('{key} 需要数字', { key: CAPABILITY_LABELS[key] }))
        caps[key] = Math.round(value2)
      } else {
        const value2 = bool(value)
        if (value2 === undefined) {
          throw new Error(t('{key} 需要 true / false / null', { key: CAPABILITY_LABELS[key] }))
        }
        caps[key] = value2
      }
    }
    if (!provider || !id || !Object.keys(caps).length) {
      throw new Error(t('参数不完整（需要 provider / id / capabilities）'))
    }
    if (isCustomModelProvider(provider)) await setCustomCapabilities(provider, id, caps, context)
    else await apiCall('/api/models/capabilities', { method: 'POST', body: { provider, id, capabilities: caps } })
    return {
      text: JSON.stringify({ ok: true, provider, id, capabilities: caps }),
      summary: t('已修改 {n} 项能力', { n: Object.keys(caps).length }),
    }
  },
}

/** 6 · 发起模型测试（消耗额度） */
const testModel: AssistantTool = {
  id: 'test_model',
  label: t('发起模型测试'),
  kind: 'run',
  desc: '对某个模型发一次真实的对话请求，回报连通性、耗时与首字延迟。会消耗该账号的额度。回答「这个模型通不通 / 快不快」时用它。',
  params: {
    type: 'object',
    properties: {
      provider: { type: 'string', description: '提供商 id' },
      id: { type: 'string', description: '模型 ID' },
      prompt: { type: 'string', description: '测试用的用户提示词；不填 = 默认一句问候' },
    },
    required: ['provider', 'id'],
  },
  run: async (args, context) => {
    checkToolSignal(context)
    if (!context?.apiKey) throw new Error(t('请先选择一把 API Key'))
    const testId = crypto.randomUUID()
    const payload: Record<string, unknown> = { provider: str(args.provider), model: str(args.id), test_id: testId }
    const prompt = str(args.prompt, 4000)
    if (prompt) payload.prompt = prompt
    const cancel = () => { void apiCall(`/api/stats/requests/terminate?id=${encodeURIComponent(testId)}`, { method: 'POST' }).catch(() => {}) }
    context?.signal?.addEventListener('abort', cancel, { once: true })
    let result: Record<string, unknown> | undefined
    try {
      result = await apiCall('/api/models/test', { method: 'POST', body: payload, apiKey: context.apiKey }) as Record<string, unknown> | undefined
    } finally {
      context?.signal?.removeEventListener('abort', cancel)
    }
    const status = String(result?.status ?? '')
    const ok = result?.success === true
    const slim = {
      ok,
      status,
      error: result?.error ? safeText(result.error, 3000) : null,
      reply: safeText(result?.reply, 1500),
      duration_ms: result?.duration_ms ?? null,
      ttfb_ms: result?.ttfb_ms ?? null,
      account: result?.account_name ?? null,
    }
    return {
      text: JSON.stringify(slim),
      summary: ok
        ? t('连通 · {ms}ms', { ms: String(slim.duration_ms ?? '') })
        : t('失败 · {status}', { status: status || '—' }),
    }
  },
}

/** 7 · 调整提供商顺位（改动）—— 整组移动 */
const setProviderOrder: AssistantTool = {
  id: 'set_provider_order',
  label: t('调整提供商顺位'),
  kind: 'write',
  desc: '调整某个提供商在账号全局队列里的**整组顺位**（第几组），决定路由时先试哪一家。这一家的所有账号会作为一整块移动。位置从 1 开始数。',
  params: {
    type: 'object',
    properties: {
      provider: { type: 'string', description: '提供商 id' },
      position: { type: 'number', description: '目标组顺位（1 = 最前）' },
    },
    required: ['provider', 'position'],
  },
  run: async (args, context) => {
    checkToolSignal(context)
    const provider = str(args.provider).toLowerCase()
    const position = num(args.position)
    if (!provider || position === undefined) {
      throw new Error(t('参数不完整（需要 provider / position）'))
    }
    const accounts = await readAccounts()
    const groups = providerGroups(accounts)
    const from = groups.findIndex(group => group.provider === provider)
    if (from < 0) throw new Error(t('没有找到提供商「{provider}」的账号', { provider }))
    const to = Math.max(0, Math.min(groups.length - 1, Math.round(position) - 1))
    const [moved] = groups.splice(from, 1)
    groups.splice(to, 0, moved)
    checkToolSignal(context)
    await apiCall('/api/accounts/reorder', {
      method: 'POST',
      body: { queue: groups.flatMap(group => group.ids) },
    })
    return {
      text: JSON.stringify({ ok: true, provider, from: from + 1, to: to + 1, moved: moved.ids.length }),
      summary: t('已移到第 {n} 顺位', { n: to + 1 }),
    }
  },
}

/** 8 · 调整账号优先级（改动） */
const setAccountOrder: AssistantTool = {
  id: 'set_account_order',
  label: t('调整账号优先级'),
  kind: 'write',
  desc: '把某个账号移动到账号全局队列的第 N 顺位（1 = 最前）。位置决定主备与切换顺序：越靠前越先被使用。',
  params: {
    type: 'object',
    properties: {
      account: { type: 'string', description: '账号名或账号 id' },
      position: { type: 'number', description: '目标顺位（1 = 最前）' },
    },
    required: ['account', 'position'],
  },
  run: async (args, context) => {
    checkToolSignal(context)
    const ref = str(args.account, 128)
    const position = num(args.position)
    if (!ref || position === undefined) {
      throw new Error(t('参数不完整（需要 account / position）'))
    }
    const accounts = await readAccounts()
    const target = findAccount(accounts, ref)
    const ids = accounts.map(row => row.id).filter(Boolean)
    const from = ids.indexOf(target.id)
    if (from < 0) throw new Error(t('账号不在当前队列里'))
    ids.splice(from, 1)
    const to = Math.max(0, Math.min(ids.length, Math.round(position) - 1))
    ids.splice(to, 0, target.id)
    checkToolSignal(context)
    await apiCall('/api/accounts/reorder', { method: 'POST', body: { queue: ids } })
    return {
      text: JSON.stringify({ ok: true, account: accountName(target), from: from + 1, to: to + 1 }),
      summary: t('已移到第 {n} 顺位', { n: to + 1 }),
    }
  },
}

/** 9 · 启用 / 禁用账号（高危） */
const setAccountEnabledTool: AssistantTool = {
  id: 'set_account_enabled',
  label: t('启用 / 禁用账号'),
  kind: 'write',
  desc: '开启或关闭某几个账号的转发资格。禁用只是把它移出队列（余额仍可查），但如果某条线路只剩它，禁用会直接断供。一次可以改多个。',
  params: {
    type: 'object',
    properties: {
      items: {
        type: 'array',
        description: '要改的账号列表',
        items: {
          type: 'object',
          properties: {
            account: { type: 'string', description: '账号名或账号 id' },
            enabled: { type: 'boolean', description: 'true = 启用，false = 禁用' },
          },
          required: ['account', 'enabled'],
        },
      },
    },
    required: ['items'],
  },
  run: async (args, context) => {
    checkToolSignal(context)
    const accounts = await readAccounts()
    return runToolBatch(rows(args.items), context, async item => {
      const enabled = bool(item.enabled)
      if (enabled === undefined) throw new Error(t('参数不完整（需要 account / enabled）'))
      const target = findAccount(accounts, str(item.account, 128))
      await setAccountEnabled(target.id, enabled)
      return `${enabled ? '启用' : '禁用'} ${accountName(target)}`
    }, t)
  },
}

/** 附件读取与账号文件导入：与桌面端共用同一份定义，注入手机端的 HTTP 调用。 */
const readAttachment = createAttachmentReadTool(t)
const importAccount = createAccountImportTool({
  post: (path, body, signal) => apiCall(path, { method: 'POST', body, signal }),
}, t)

/** 全部工具（顺序 = 设置页清单顺序：只读在前，改动在后，高危最后） */
/** 自定义路由组：读现状 + 增删成员（手机端只用网关 HTTP 接口，CAS 语义与桌面端一致）。 */
type RouteMemberRow = { id: string; provider: string; model: string; included: boolean; accounts: string[] }
type RouteGroupRow = { id: string; name: string; model: string; description: string; strategy: string; sticky: string; members: RouteMemberRow[] }
type RouteGroupsRow = {
  groups: Array<{ group: RouteGroupRow; revision: string }>
  newRevision: string
  catalog: Array<{ provider: string; model: string; providerLabel: string }>
}

function routeRows(value: unknown): Record<string, unknown>[] {
  return Array.isArray(value)
    ? value.filter((item): item is Record<string, unknown> => Boolean(item) && typeof item === 'object' && !Array.isArray(item))
    : []
}

function routeId(): string {
  const cryptoApi = globalThis.crypto
  if (typeof cryptoApi?.randomUUID === 'function') return cryptoApi.randomUUID()
  const bytes = cryptoApi?.getRandomValues(new Uint8Array(16))
  return bytes
    ? `route-${Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('')}`
    : `route-${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`
}

async function readRouteGroups(): Promise<RouteGroupsRow> {
  const data = await apiCall<Record<string, unknown>>('/api/routing/groups')
  return {
    groups: routeRows(data?.groups)
      .map(entry => ({ group: entry.group as RouteGroupRow, revision: str(entry.revision) }))
      .filter(entry => Boolean(entry.group) && typeof entry.group.model === 'string'),
    newRevision: str(data?.newRevision),
    catalog: routeRows(data?.catalog)
      .map(item => ({ provider: str(item.provider), providerLabel: str(item.providerLabel), model: str(item.model) }))
      .filter(item => item.provider && item.model),
  }
}

/** 成员参与账号：该提供商下已启用的账号（与桌面端 / 路由页同口径）。 */
function memberAccountsOf(provider: string, accounts: Account[]): string[] {
  return accounts
    .filter(account => (account.provider || '') === provider && account.enabled !== false)
    .map(account => account.id)
    .filter(Boolean)
}

const listRoutingGroups: AssistantTool = {
  id: 'list_routing_groups',
  label: t('读取路由组'),
  kind: 'read',
  desc: '读取「路由配置 → 自定义路由组」：每个对外模型 ID 由哪几家的哪几个模型组成、每个成员是否参与（included）、参与账号数。要改组之前先调用它拿到当前成员；回答「某个对外模型是谁在扛」也先调它。传 includeCatalog=true 时同时返回可加入的候选（受 keyword 过滤）。',
  params: {
    type: 'object',
    properties: {
      keyword: { type: 'string', description: '按对外模型 ID / 组名 / 成员模型做子串过滤；不填 = 全部组' },
      includeCatalog: { type: 'boolean', description: 'true = 同时返回可加入的候选模型（最多 50 条）' },
    },
  },
  run: async args => {
    const keyword = str(args.keyword, 128).toLowerCase()
    const includeCatalog = bool(args.includeCatalog) === true
    const data = await readRouteGroups()
    const matched = data.groups.filter(entry => {
      if (!keyword) return true
      const hay = [entry.group.model, entry.group.name, ...entry.group.members.map(member => `${member.provider} ${member.model}`)]
        .join(' ').toLowerCase()
      return hay.includes(keyword)
    })
    const payload: Record<string, unknown> = {
      total: matched.length,
      groups: matched.slice(0, 50).map(entry => ({
        model: entry.group.model,
        name: entry.group.name,
        strategy: entry.group.strategy,
        sticky: entry.group.sticky,
        members: entry.group.members.map(member => ({
          provider: member.provider, model: member.model, included: member.included, accounts: member.accounts.length,
        })),
      })),
    }
    if (includeCatalog) {
      const catalog = data.catalog.filter(item => !keyword
        || [item.provider, item.providerLabel, item.model].join(' ').toLowerCase().includes(keyword))
      payload.catalog = {
        total: catalog.length,
        items: catalog.slice(0, 50).map(item => ({ provider: item.provider, providerLabel: item.providerLabel, model: item.model })),
      }
    }
    return { text: JSON.stringify(payload), summary: t('{n} 个路由组', { n: matched.length }) }
  },
}

const setRoutingMembers: AssistantTool = {
  id: 'set_routing_members',
  label: t('增删路由组成员'),
  kind: 'write',
  desc: '把模型加入 / 移出某个路由组（对外模型 ID），或把组内成员停用（included=false，保留配置但不再参与转发）。组不存在时默认新建（create=false 可关掉）。只能加入目录里存在的模型；生图模型不能进对话路由组。「停用某家、只保留另一家」用 disable，不要用 remove（remove 会连账号选择一起丢掉）。',
  params: {
    type: 'object',
    properties: {
      model: { type: 'string', description: '路由组的对外模型 ID' },
      name: { type: 'string', description: '组不存在时新建用的组名；不填 = 用对外模型 ID' },
      create: { type: 'boolean', description: '组不存在时是否新建（默认 true）' },
      items: {
        type: 'array',
        description: '要对这个组成员做的改动',
        items: {
          type: 'object',
          properties: {
            provider: { type: 'string', description: '提供商 id' },
            model: { type: 'string', description: '成员模型 ID；remove / enable / disable 时可省略（作用于该提供商全部成员）' },
            action: { type: 'string', enum: ['add', 'remove', 'enable', 'disable'], description: 'add = 加入，remove = 移除，enable / disable = 切换是否参与' },
          },
          required: ['provider', 'action'],
        },
      },
    },
    required: ['model', 'items'],
  },
  plan: args => ({
    lead: t('将更新路由组「{model}」的 {n} 个成员：', { model: str(args.model) || t('（未指定）'), n: routeRows(args.items).length }),
    table: {
      head: [t('提供商'), t('模型'), t('操作')],
      rows: routeRows(args.items).map(item => [str(item.provider), str(item.model) || t('（全部）'), str(item.action)]),
    },
    note: t('路由组是整组回写：与其它位置的编辑冲突时自动重读重试一次。停用保留成员与账号选择，移除会一起丢掉。'),
  }),
  run: async (args, context) => {
    checkToolSignal(context)
    const modelKey = str(args.model, 256).toLowerCase()
    if (!modelKey) throw new Error(t('参数不完整（需要 model）'))
    const name = str(args.name, 64) || modelKey
    const create = bool(args.create) !== false
    const items = routeRows(args.items)
    if (!items.length) throw new Error(t('没有提供要修改的成员'))
    const accounts = await readAccounts()

    const attempt = async (): Promise<ToolResult> => {
      const data = await readRouteGroups()
      const entry = data.groups.find(item => item.group.model.toLowerCase() === modelKey)
      if (!entry && !create) throw new Error(t('没有找到对外模型「{model}」的路由组；要新建请把 create 设为 true', { model: modelKey }))
      const group: RouteGroupRow = entry
        ? (JSON.parse(JSON.stringify(entry.group)) as RouteGroupRow)
        : { id: routeId(), name, model: modelKey, description: '', strategy: 'order', sticky: 'auto', members: [] }
      const catalog = new Set(data.catalog.map(item => `${item.provider}\u0000${item.model.toLowerCase()}`))
      const result = await runToolBatch(items, context, async item => {
        const provider = str(item.provider, 256)
        const action = str(item.action, 16)
        const memberModel = str(item.model, 256)
        if (!provider || !['add', 'remove', 'enable', 'disable'].includes(action)) throw new Error(t('参数不完整（需要 provider / action）'))
        const match = (model: string) => group.members.find(member =>
          member.provider === provider && member.model.toLowerCase() === model.toLowerCase())
        if (action === 'add') {
          if (!memberModel) throw new Error(t('加入成员需要同时给出 provider 与 model'))
          if (!catalog.has(`${provider}\u0000${memberModel.toLowerCase()}`)) {
            throw new Error(t('提供商「{provider}」下找不到模型「{model}」，请先用 list_routing_groups 确认', { provider, model: memberModel }))
          }
          const existing = match(memberModel)
          if (existing) { existing.included = true; return t('已在组里，改为参与：{provider}/{model}', { provider, model: memberModel }) }
          group.members.push({ id: routeId(), provider, model: memberModel, included: true, accounts: memberAccountsOf(provider, accounts) })
          return t('加入：{provider}/{model}', { provider, model: memberModel })
        }
        const targets = memberModel
          ? [match(memberModel)].filter(Boolean) as RouteMemberRow[]
          : group.members.filter(member => member.provider === provider)
        if (!targets.length) throw new Error(t('组里没有「{provider}」的成员', { provider }))
        if (action === 'remove') {
          for (const target of targets) group.members = group.members.filter(member => member !== target)
          return t('移除 {n} 个成员', { n: targets.length })
        }
        for (const target of targets) {
          target.included = action === 'enable'
          if (action === 'enable' && !target.accounts.length) target.accounts = memberAccountsOf(provider, accounts)
        }
        return t('{n} 个成员已{state}', { n: targets.length, state: action === 'enable' ? t('启用') : t('停用') })
      }, t)
      if (!group.members.some(member => member.included)) {
        throw new Error(t('改完之后没有任何参与的成员，网关会拒绝保存'))
      }
      checkToolSignal(context)
      await apiCall('/api/routing/groups', { method: 'PUT', body: { id: group.id, group, revision: entry?.revision ?? data.newRevision } })
      const included = group.members.filter(member => member.included).length
      return {
        text: JSON.stringify({ ok: true, created: !entry, model: group.model, members: group.members, result: result.text }),
        summary: t('{name}：{included}/{n} 个成员参与', { name: group.name, included, n: group.members.length }),
      }
    }

    try {
      return await attempt()
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      if (!message.includes('已在其他位置修改')) throw error
      return await attempt()
    }
  },
}

export const ASSISTANT_TOOLS: AssistantTool[] = [
  ...ASSISTANT_READ_TOOLS,
  readAttachment,
  listModels,
  listRoutingGroups,
  listAccountBalance,
  setModelEnabledTool,
  setModelMapping,
  setModelCapability,
  testModel,
  ...ASSISTANT_IMAGE_TOOLS,
  setProviderOrder,
  setAccountOrder,
  setAccountEnabledTool,
  setRoutingMembers,
  importAccount,
]

export function toolById(id: string): AssistantTool | undefined {
  return ASSISTANT_TOOLS.find(tool => tool.id === id)
}

/** 按勾选表组装 OpenAI tools 数组（顺序固定 = ASSISTANT_TOOLS 的顺序） */
export function toolsPayload(enabled: Record<string, boolean>): Array<Record<string, unknown>> {
  return ASSISTANT_TOOLS.filter(tool => enabled[tool.id]).map(tool => ({
    type: 'function',
    function: { name: tool.id, description: tool.desc, parameters: tool.params },
  }))
}
