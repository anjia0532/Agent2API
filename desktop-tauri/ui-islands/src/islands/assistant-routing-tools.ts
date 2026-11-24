import { t } from '../i18n'
import type { AssistantTool } from './assistant-tools'
import type { AccountRecord } from './accounts-shared'
import { accountName, accountsOf } from '../../../ui-shared/assistant-read-data'
import { checkToolSignal, runToolBatch } from '../../../ui-shared/assistant-tool-execution'
import { providerOf } from './accounts-domain'

/**
 * 路由组（「路由配置 → 自定义路由组」）的两只工具：读现状 + 增删成员。
 *
 * ── 为什么需要它们 ──────────────────────────────────────────
 * 助手原先只能读**运行时排队**（`get_routing_queue`），没法改「这个对外模型由
 * 哪几家的哪几个模型来扛」。用户的原话是「把模型加入或者移除路由转发里」——
 * 那正是路由组成员（`RoutingGroup.members`）。
 *
 * ── 写入口只有一条：整组回写（带 revision 的 CAS）───────────
 * 网关没有「只加一个成员」的接口：`PUT /api/routing/groups` 收的是**完整的**
 * `{ id, group, revision }`，revision 不匹配就 409（「路由配置已在其他位置
 * 修改」）。所以这里是标准的读-改-写，并在 409 时**重读一次再重放**同一批
 * 改动 —— 另一个标签页刚存过不该让助手的操作白做，也不该覆盖别人的配置。
 *
 * ── 与界面同一套口径 ────────────────────────────────────────
 * 成员的 `accounts`（参与账号）按界面 `createRouteMembers` 的做法填：该提供商下
 * **已启用**的账号。空表示「这个成员没有可用账号」，界面会把它标成不可用。
 */

type Row = Record<string, unknown>

type RouteMember = { id: string; provider: string; model: string; included: boolean; accounts: string[] }
type RouteGroup = { id: string; name: string; model: string; description: string; strategy: string; sticky: string; members: RouteMember[] }
type RouteGroups = { groups: Array<{ group: RouteGroup; revision: string }>; newRevision: string; catalog: Array<{ provider: string; providerLabel?: string; model: string }> }

type RoutingBridge = {
  getAccounts?: () => Promise<unknown>
  getRoutingGroups?: () => Promise<unknown>
  saveRoutingGroup?: (payload: Record<string, unknown>) => Promise<unknown>
}

function bridge(): RoutingBridge {
  const api = (window as unknown as { workbuddyDesktop?: RoutingBridge }).workbuddyDesktop
  if (!api) throw new Error(t('桌面桥不可用（本页需要在 Agent2API 客户端里打开）'))
  return api
}

function str(value: unknown, max = 256): string {
  return typeof value === 'string' ? value.trim().slice(0, max) : ''
}
function bool(value: unknown): boolean | undefined {
  return typeof value === 'boolean' ? value : undefined
}
function rows(value: unknown): Row[] {
  return Array.isArray(value) ? value.filter((item): item is Row => Boolean(item) && typeof item === 'object' && !Array.isArray(item)) : []
}
function refreshApp(): void {
  const app = (window as unknown as { wbApp?: { refresh?: () => void } }).wbApp
  void app?.refresh?.()
}
function newId(): string {
  const cryptoApi = globalThis.crypto
  if (typeof cryptoApi?.randomUUID === 'function') return cryptoApi.randomUUID()
  const bytes = cryptoApi?.getRandomValues(new Uint8Array(16))
  return bytes
    ? `route-${Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('')}`
    : `route-${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`
}

const ACTIONS = ['add', 'remove', 'enable', 'disable'] as const
type Action = (typeof ACTIONS)[number]

function actionLabel(action: string): string {
  if (action === 'remove') return t('移除')
  if (action === 'enable') return t('启用')
  if (action === 'disable') return t('停用')
  return t('加入')
}

/** 读一份路由组视图（含 catalog 与 revision）。 */
async function loadGroups(): Promise<RouteGroups> {
  const read = bridge().getRoutingGroups
  if (typeof read !== 'function') throw new Error(t('当前客户端缺少读取接口：{name}', { name: 'getRoutingGroups' }))
  const data = (await read()) as Row
  return {
    groups: rows(data?.groups).map(entry => ({
      group: entry.group as RouteGroup,
      revision: str(entry.revision),
    })).filter(entry => Boolean(entry.group) && typeof entry.group.model === 'string'),
    newRevision: str(data?.newRevision),
    catalog: rows(data?.catalog).map(item => ({
      provider: str(item.provider), providerLabel: str(item.providerLabel), model: str(item.model),
    })).filter(item => item.provider && item.model),
  }
}

/** 成员参与账号：该提供商下已启用的账号（与界面 `createRouteMembers` 同口径）。 */
function memberAccounts(provider: string, accounts: AccountRecord[]): string[] {
  return accounts
    .filter(account => providerOf(account) === provider && account.enabled !== false)
    .map(account => str(account.id))
    .filter(Boolean)
}

/** 一个路由组的可读投影（回给模型，不带账号明细）。 */
function groupView(entry: { group: RouteGroup; revision: string }) {
  return {
    model: entry.group.model,
    name: entry.group.name,
    strategy: entry.group.strategy,
    sticky: entry.group.sticky,
    description: entry.group.description,
    members: entry.group.members.map(member => ({
      provider: member.provider,
      model: member.model,
      included: member.included,
      accounts: member.accounts.length,
    })),
  }
}

const listRoutingGroups: AssistantTool = {
  id: 'list_routing_groups',
  label: t('读取路由组'),
  kind: 'read',
  desc: '读取「路由配置 → 自定义路由组」：每个对外模型 ID 由哪几家的哪几个模型组成、每个成员是否参与（included）、参与账号数。要改组之前先调用它拿到当前的组与成员；回答「某个对外模型是谁在扛」「某家的模型在哪个组里」也先调它。\n\n结果还带一份可选目录（catalog）：传 keyword 且命中时返回可加入的「提供商 + 模型」候选，**做不到的成员组合不要去试**（网关只接受目录里存在的模型）。',
  params: {
    type: 'object',
    properties: {
      keyword: { type: 'string', description: '按对外模型 ID / 组名 / 成员模型做子串过滤；不填 = 全部组' },
      includeCatalog: { type: 'boolean', description: 'true = 同时返回可加入的候选模型（受 keyword 过滤，最多 50 条）' },
    },
  },
  run: async args => {
    const keyword = str(args.keyword, 128).toLowerCase()
    const includeCatalog = bool(args.includeCatalog) === true
    const data = await loadGroups()
    const groups = data.groups.filter(entry => {
      if (!keyword) return true
      const hay = [entry.group.model, entry.group.name, ...entry.group.members.map(member => `${member.provider} ${member.model}`)]
        .join(' ').toLowerCase()
      return hay.includes(keyword)
    })
    const payload: Record<string, unknown> = {
      total: groups.length,
      groups: groups.slice(0, 50).map(groupView),
    }
    if (includeCatalog) {
      const matched = data.catalog.filter(item => !keyword
        || [item.provider, item.providerLabel, item.model].join(' ').toLowerCase().includes(keyword))
      payload.catalog = {
        total: matched.length,
        items: matched.slice(0, 50).map(item => ({ provider: item.provider, providerLabel: item.providerLabel, model: item.model })),
      }
    }
    return {
      text: JSON.stringify(payload),
      summary: t('{n} 个路由组', { n: groups.length }),
    }
  },
}

const setRoutingMembers: AssistantTool = {
  id: 'set_routing_members',
  label: t('增删路由组成员'),
  kind: 'write',
  desc: '把模型加入 / 移出某个**路由组**（对外模型 ID），或把已在组里的成员停用（included=false，保留配置但不再参与转发）。一次可以改多条。\n\n'
    + '组不存在时默认会新建（create=false 可关掉），组名取 name 或对外模型 ID。成员按「提供商 + 模型 ID」定位；加入时参与账号自动取该提供商下**已启用**的账号。\n\n'
    + '只能加入目录里存在的模型（先用 list_routing_groups 的 catalog 确认）；生图模型不能进对话路由组。「停用某家模型、只保留一家」用 disable，不要用 remove —— remove 会把账号选择一起丢掉。',
  params: {
    type: 'object',
    properties: {
      model: { type: 'string', description: '路由组的对外模型 ID（下游请求用的名字，如 deepseek-v4-1-flash）' },
      name: { type: 'string', description: '组不存在时新建用的组名；不填 = 用对外模型 ID' },
      create: { type: 'boolean', description: '组不存在时是否新建（默认 true）' },
      items: {
        type: 'array',
        description: '要对这个组的成员做的改动',
        items: {
          type: 'object',
          properties: {
            provider: { type: 'string', description: '提供商 id（内置家如 raccoon / trae，自定义家形如 custom-xxxx）' },
            model: { type: 'string', description: '成员模型 ID；remove / enable / disable 时可省略（删除或切换该提供商的全部成员）' },
            action: { type: 'string', enum: ['add', 'remove', 'enable', 'disable'], description: 'add = 加入，remove = 移除，enable / disable = 切换是否参与' },
          },
          required: ['provider', 'action'],
        },
      },
    },
    required: ['model', 'items'],
  },
  plan: args => {
    const items = rows(args.items)
    return {
      lead: t('将更新路由组「{model}」的 {n} 个成员：', {
        model: str(args.model) || t('（未指定）'), n: items.length,
      }),
      table: {
        head: [t('提供商'), t('模型'), t('操作')],
        rows: items.map(item => [str(item.provider), str(item.model) || t('（全部）'), actionLabel(str(item.action))]),
      },
      note: t('路由组是整组回写：改动会与其它标签页的编辑冲突时自动重读重试一次。停用（disable）保留成员与账号选择，移除（remove）会一起丢掉。'),
    }
  },
  run: async (args, context) => {
    checkToolSignal(context)
    const modelKey = str(args.model, 256).toLowerCase()
    if (!modelKey) throw new Error(t('参数不完整（需要 model：路由组的对外模型 ID）'))
    const name = str(args.name, 64) || modelKey
    const create = bool(args.create) !== false
    const items = rows(args.items)
    if (!items.length) throw new Error(t('没有提供要修改的成员'))

    const read = bridge().getAccounts
    if (typeof read !== 'function') throw new Error(t('当前客户端缺少读取接口：{name}', { name: 'getAccounts' }))
    const accounts = accountsOf(await read(), t).accounts as AccountRecord[]
    const save = bridge().saveRoutingGroup
    if (typeof save !== 'function') throw new Error(t('当前客户端缺少读取接口：{name}', { name: 'saveRoutingGroup' }))

    // 读-改-写：409（别人刚改过）时重读一次再重放同一批改动。
    const attempt = async (): Promise<{ text: string; summary: string }> => {
      const data = await loadGroups()
      const entry = data.groups.find(item => item.group.model.toLowerCase() === modelKey)
      if (!entry && !create) {
        const existing = data.groups.map(item => item.group.model).slice(0, 10).join('、')
        throw new Error(t('没有找到对外模型「{model}」的路由组。现有组：{existing}；要新建请把 create 设为 true', {
          model: modelKey, existing: existing || t('（无）'),
        }))
      }
      const group: RouteGroup = entry
        ? (structuredClone(entry.group) as RouteGroup)
        : { id: newId(), name, model: modelKey, description: '', strategy: 'order', sticky: 'auto', members: [] }
      const catalog = new Set(data.catalog.map(item => `${item.provider}\u0000${item.model.toLowerCase()}`))

      const changes: string[] = []
      const result = await runToolBatch(items, context, async item => {
        const provider = str(item.provider, 256)
        const action = str(item.action, 16) as Action
        const memberModel = str(item.model, 256)
        if (!provider || !ACTIONS.includes(action)) throw new Error(t('参数不完整（需要 provider / action）'))
        const match = (model: string) => group.members.find(member =>
          member.provider === provider && member.model.toLowerCase() === model.toLowerCase())

        if (action === 'add') {
          if (!memberModel) throw new Error(t('加入成员需要同时给出 provider 与 model'))
          if (!catalog.has(`${provider}\u0000${memberModel.toLowerCase()}`)) {
            throw new Error(t('提供商「{provider}」下找不到模型「{model}」，请先用 list_routing_groups 的 catalog 确认（或先刷新模型目录）', {
              provider, model: memberModel,
            }))
          }
          const existing = match(memberModel)
          if (existing) {
            existing.included = true
            changes.push(`${provider}/${memberModel}`)
            return t('已在组里，改为参与：{provider}/{model}', { provider, model: memberModel })
          }
          group.members.push({
            id: newId(), provider, model: memberModel, included: true,
            accounts: memberAccounts(provider, accounts),
          })
          changes.push(`${provider}/${memberModel}`)
          return t('加入：{provider}/{model}', { provider, model: memberModel })
        }

        const targets = memberModel ? [match(memberModel)].filter(Boolean) as RouteMember[]
          : group.members.filter(member => member.provider === provider)
        if (!targets.length) throw new Error(t('组里没有「{provider}」的{scope}成员', { provider, scope: memberModel || t('任何') }))

        if (action === 'remove') {
          for (const target of targets) {
            group.members = group.members.filter(member => member !== target)
            changes.push(`-${target.provider}/${target.model}`)
          }
          return t('移除 {n} 个成员', { n: targets.length })
        }
        for (const target of targets) {
          target.included = action === 'enable'
          if (action === 'enable' && !target.accounts.length) target.accounts = memberAccounts(provider, accounts)
          changes.push(`${action === 'enable' ? '+' : '-'}${target.provider}/${target.model}`)
        }
        return t('{action} {n} 个成员', { action: actionLabel(action), n: targets.length })
      }, t)

      // 与服务端 `validate_members` 对齐的前置检查：一个都不参与的组存不进去。
      if (!group.members.some(member => member.included)) {
        throw new Error(t('这个组改完之后没有任何参与的成员，网关会拒绝保存；请先加入至少一个成员'))
      }
      checkToolSignal(context)
      await save({ id: group.id, group, revision: entry?.revision ?? data.newRevision })
      refreshApp()
      const included = group.members.filter(member => member.included).length
      return {
        text: JSON.stringify({
          ok: true, created: !entry, model: group.model, name: group.name,
          members: group.members.map(member => ({ provider: member.provider, model: member.model, included: member.included, accounts: member.accounts.length })),
          changes, result: result.text,
        }),
        summary: t('{name}：{included}/{n} 个成员参与', { name: group.name, included, n: group.members.length }),
      }
    }

    try {
      return await attempt()
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      if (!message.includes('已在其他位置修改')) throw error
      // 别人刚存过：重读一次再重放（只重试一次，避免死循环）。
      return await attempt()
    }
  },
}

export const ASSISTANT_ROUTING_TOOLS: AssistantTool[] = [listRoutingGroups, setRoutingMembers]
