import * as React from 'react'

type Point = { x: number; y: number }
/**
 * `clipped` = 目标在滚动视口之外（上 / 下），终点已被夹到视口边缘。
 * 带这一项的在途连线要在端点画一枚方向箭头，表示「它不在当前视野里」，
 * 否则用户只能来回滚动才找得到命中的是谁。
 */
type Edge = { id: string; d: string; from: Point; to: Point; running: boolean; clipped?: 'up' | 'down' }
type Drawing = { width: number; height: number; edges: Edge[] }

export function RoutingCanvasEdges({ root }: { root: React.RefObject<HTMLDivElement | null> }) {
  const svg = React.useRef<SVGSVGElement>(null)
  const [drawing, setDrawing] = React.useState<Drawing | null>(null)

  React.useEffect(() => {
    const canvas = root.current
    if (!canvas) return
    let frame = 0
    const draw = () => {
      const card = canvas.querySelector<HTMLElement>('[data-route-source]')
      const groups = canvas.querySelector<HTMLElement>('[data-route-scroll]')
      if (!card || !groups || !canvas.clientWidth || !canvas.clientHeight) { setDrawing(null); return }
      const bounds = canvas.getBoundingClientRect()
      const scaleX = bounds.width / canvas.offsetWidth || 1, scaleY = bounds.height / canvas.offsetHeight || 1
      const left = bounds.left + canvas.clientLeft * scaleX, top = bounds.top + canvas.clientTop * scaleY
      const point = (x: number, y: number): Point => ({ x: (x - left) / scaleX, y: (y - top) / scaleY })
      // 连线允许出现的纵向窗口：滚动视口与画布的交集
      const clipTop = () => Math.max(list.top, bounds.top) + 10
      const clipBottom = () => Math.min(list.bottom, bounds.bottom) - 10
      const visible = (rect: DOMRect, clip: DOMRect) => rect.width > 0 && rect.height > 0
        && rect.top + rect.height / 2 >= Math.max(clip.top, bounds.top)
        && rect.top + rect.height / 2 <= Math.min(clip.bottom, bounds.bottom)
      /** 目标中心若在可视窗口之外，把它夹到边缘并说明方向（供画箭头用）。 */
      const anchorY = (rect: DOMRect): { y: number; clipped?: 'up' | 'down' } => {
        const center = rect.top + rect.height / 2
        const top = clipTop(), bottom = clipBottom()
        if (center < top) return { y: top, clipped: 'up' }
        if (center > bottom) return { y: bottom, clipped: 'down' }
        return { y: center }
      }
      const source = card.getBoundingClientRect()
      const sourceY = source.top + source.height / 2
      const list = groups.getBoundingClientRect()
      const edges: Edge[] = []
      const connect = (id: string, from: Point, to: Point, running: boolean, entryX = to.x, clipped?: 'up' | 'down') => {
        if (entryX <= from.x) return
        const mid = from.x + (entryX - from.x) * .52
        const d = `M ${from.x} ${from.y} C ${mid} ${from.y}, ${mid} ${to.y}, ${entryX} ${to.y}`
        edges.push({ id, from, to, running, clipped, d: entryX === to.x ? d : `${d} L ${to.x} ${to.y}` })
      }
      if (visible(source, bounds)) {
        const selected = canvas.querySelector<HTMLElement>('.routing-config-scope-item[data-active]')
        const rail = canvas.querySelector<HTMLElement>('.routing-config-rail-list')
        if (selected && rail) {
          const start = selected.getBoundingClientRect()
          if (visible(start, rail.getBoundingClientRect())) connect('scope', point(start.right, start.top + start.height / 2),
            point(source.left, sourceY), card.hasAttribute('data-route-running'))
        }
        if (list.left > source.right) {
          const from = point(source.right, sourceY)
          for (const node of groups.querySelectorAll<HTMLElement>('[data-route-node]')) {
            const connected = node.hasAttribute('data-route-connected')
            const running = node.hasAttribute('data-route-running')
            if (!connected && !running) continue
            const nodeBounds = node.getBoundingClientRect()
            if (!nodeBounds.width || !nodeBounds.height) continue
            if (node.hasAttribute('data-route-expanded')) {
              for (const account of node.querySelectorAll<HTMLElement>('[data-route-account]')) {
                const active = account.hasAttribute('data-route-running')
                if (!active && !(connected && account.hasAttribute('data-route-connected'))) continue
                const target = account.getBoundingClientRect()
                if (!target.width || !target.height) continue
                const inside = visible(target, list) && visible(target, nodeBounds)
                // 在途的账号即使被滚出视野也要留一条线：夹到视口边缘并带箭头。
                if (!inside && !active) continue
                const anchor = inside ? { y: target.top + target.height / 2 } : anchorY(target)
                connect(JSON.stringify([node.dataset.routeNode, account.dataset.routeAccount]), from,
                  point(target.left, anchor.y), active, point(nodeBounds.left - 4 * scaleX, 0).x, anchor.clipped)
              }
            } else {
              const header = node.querySelector('header')?.getBoundingClientRect() || nodeBounds
              const inside = visible(header, list)
              if (!inside && !running) continue
              const anchor = inside ? { y: header.top + header.height / 2 } : anchorY(header)
              connect(JSON.stringify([node.dataset.routeNode]), from, point(nodeBounds.left, anchor.y), running, undefined, anchor.clipped)
            }
          }
        }
      }
      setDrawing({ width: canvas.clientWidth, height: canvas.clientHeight, edges })
    }
    const schedule = () => { cancelAnimationFrame(frame); frame = requestAnimationFrame(draw) }
    const resize = new ResizeObserver(schedule)
    let observed = new Set<Element>()
    const resizeTargets = '[data-route-source], [data-route-scroll], [data-route-node], [data-route-account], .routing-config-column, .routing-groups-column, .routing-column-head, .routing-canvas-note, .routing-config-rail, .routing-config-rail-list, .routing-config-scope-item'
    const observeNodes = () => {
      const nodes = new Set<Element>([canvas, ...canvas.querySelectorAll(resizeTargets)])
      for (const node of observed) if (!nodes.has(node)) resize.unobserve(node)
      for (const node of nodes) if (!observed.has(node)) resize.observe(node)
      observed = nodes
    }
    observeNodes()
    const mutation = new MutationObserver(records => {
      if (!records.some(record => !svg.current?.contains(record.target))) return
      if (records.some(record => record.type === 'childList')) observeNodes()
      schedule()
    })
    mutation.observe(canvas, { childList: true, subtree: true, attributes: true,
      attributeFilter: ['data-active', 'data-route-connected', 'data-route-expanded', 'data-route-running', 'data-route-node', 'data-route-account', 'data-open', 'data-closed', 'hidden'] })
    canvas.addEventListener('scroll', schedule, true)
    window.addEventListener('resize', schedule)
    schedule()
    return () => {
      resize.disconnect(); mutation.disconnect(); cancelAnimationFrame(frame)
      canvas.removeEventListener('scroll', schedule, true); window.removeEventListener('resize', schedule)
    }
  }, [root])

  const origins = new Map<string, Point>()
  for (const edge of drawing?.edges || []) origins.set(`${edge.from.x}:${edge.from.y}`, edge.from)
  return <svg ref={svg} className='routing-canvas-edges' viewBox={drawing ? `0 0 ${drawing.width} ${drawing.height}` : undefined} aria-hidden='true'>
    {drawing?.edges.map(edge => {
      // 被视口截断的在途连线：端点换成一枚指向出视野方向的实心箭头，
      // 让人一眼看出「命中的账号在下面（或上面）」，不用来回滚动找。
      const marker = edge.clipped === 'up'
        ? `M ${edge.to.x} ${edge.to.y} L ${edge.to.x - 4.5} ${edge.to.y + 7} L ${edge.to.x + 4.5} ${edge.to.y + 7} Z`
        : edge.clipped === 'down'
          ? `M ${edge.to.x} ${edge.to.y} L ${edge.to.x - 4.5} ${edge.to.y - 7} L ${edge.to.x + 4.5} ${edge.to.y - 7} Z`
          : ''
      return <g key={edge.id} className={[edge.running ? 'is-running' : '', edge.clipped ? 'is-clipped' : ''].filter(Boolean).join(' ') || undefined}>
        <path d={edge.d} />
        {edge.clipped ? <path className='routing-canvas-clip' d={marker} /> : <circle cx={edge.to.x} cy={edge.to.y} r={3} />}
      </g>
    })}
    {[...origins].map(([key, origin]) => <circle key={key} className='routing-canvas-origin' cx={origin.x} cy={origin.y} r={3} />)}
  </svg>
}
