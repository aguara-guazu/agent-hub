// @vitest-environment jsdom
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { expect, it, vi } from 'vitest'
import type { PortfolioPolicy } from '../../generated/contracts/types'
import Inbox from './Inbox'
import Settings from './Settings'
import { api } from '../../lib/api'
import { ToastProvider } from '../../components/ui'

const policy: PortfolioPolicy = {
  delay_minutes: 10, threshold: 5, jira_assignee_scope: 'mine', timezone: 'UTC', start: '09:00', end: '18:00',
  weekdays: [1, 2, 3, 4, 5], night_work: true, keep_awake: false, style: '',
  notifications: { pause_in_meetings: true, adaptive_cooldown: true, interrupt_severity: 9, cooldown_minutes: 15, reminder_minutes: 30, daily_limit: 3 },
  notion_contracts: { database: '', areas: [], area_property: '' },
}

it('abre la bandeja, el chat y los ajustes generales sin elegir el primer proyecto', async () => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  const projects = ['Alfa', 'Beta'].map((title) => ({ id: title.toLowerCase(), title, active: true, last_scan: null, last_error: null }))
  const notice = 'b2413265-13b5-49c6-96c5-c0d1c5991d4d'
  const put = vi.spyOn(api, 'put').mockResolvedValue({})
  const get = vi.spyOn(api, 'get').mockImplementation(async (path: string) => {
    if (path === '/modules') return { agents: true, connections: true }
    if (path === '/assistants/projects') return { items: projects }
    if (path === '/assistants/notices/' + notice)
      return {
        entries: [
          {
            id: 'case-0',
            project: 'Alfa',
            source: 'Jira',
            title: 'ALF-1 vencida',
            reason: 'Bloquea la entrega de hoy',
            severity: 7,
            calendar: 'Demo Alfa en 25 min',
            url: 'https://example.atlassian.net/browse/ALF-1',
            route: '/assistants/case-0',
          },
          {
            id: 'case-1',
            project: 'Beta',
            source: 'Slack · clientes',
            title: 'Pregunta del cliente',
            reason: 'Te mencionaron en el hilo',
            severity: 8,
            url: 'https://app.slack.com/archives/CTest/p100',
            route: '/assistants/case-1',
          },
        ],
      }
    if (path.startsWith('/assistants/inbox?'))
      return {
        items: projects.map((p, i) => ({
          id: 'case-' + i,
          project_id: p.id,
          title: 'Asunto ' + p.title,
          state: 'open',
          kind: 'jira',
          reason: 'Entrega del proyecto',
          score: 9 - i,
        })),
        has_more: false,
        total: projects.length,
        urgent: projects.length,
        important: 0,
      }
    if (path === '/assistants/chat') return { item: null, messages: [] }
    if (path === '/assistants/work') return { items: [] }
    if (path === '/assistants/settings') return { version: 0, config: policy }
    throw Error('Ruta inesperada ' + path)
  })
  const cache = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  const host = document.createElement('div')
  document.body.appendChild(host)
  const root = createRoot(host)
  const open = (entry: string) =>
    act(async () => {
      root.render(
        <QueryClientProvider client={cache}>
          <ToastProvider>
            <MemoryRouter key={entry} initialEntries={[entry]}>
              <Inbox />
            </MemoryRouter>
          </ToastProvider>
        </QueryClientProvider>,
      )
    })
  const shows = (text: string) =>
    vi.waitFor(async () => {
      await act(async () => {
        await new Promise((r) => setTimeout(r, 5))
      })
      expect(host.textContent).toContain(text)
    })
  try {
    await open('/assistants')
    await shows('Asunto Beta')
    expect(host.textContent).toContain('Asunto Alfa')
    expect(host.textContent).toMatch(/(Urgentes|Urgent) · 2/)
    expect(host.querySelector('.ph-text')?.textContent).toMatch(/^\D+2 /)
    expect(host.querySelector('#issue-case-1')).toBeTruthy()
    expect(host.querySelector('.assistant-composer textarea')).toBeTruthy()
    expect(get.mock.calls.some(([path]) => path === '/assistants/chat')).toBe(true)
    expect(get.mock.calls.some(([path]) => path.includes('project=') || path.startsWith('/assistants/projects/'))).toBe(false)
    await open('/assistants?notice=' + notice)
    await shows('ALF-1 vencida')
    expect(host.querySelectorAll('.assistant-rows .row')).toHaveLength(2)
    expect(host.textContent).toContain('Bloquea la entrega de hoy')
    expect(host.textContent).toContain('Demo Alfa en 25 min')
    expect(host.textContent).toContain('Slack · clientes')
    expect(host.textContent).not.toContain('Asunto Beta')
    expect(host.querySelector('#issue-case-1')).toBeTruthy()
    await act(async () => {
      root.render(
        <QueryClientProvider client={cache}>
          <MemoryRouter>
            <Settings />
          </MemoryRouter>
        </QueryClientProvider>,
      )
    })
    await vi.waitFor(async () => {
      await act(async () => {
        await new Promise((r) => setTimeout(r, 5))
      })
      expect(host.querySelector('form input[type=number]')).toBeTruthy()
    })
    expect(host.querySelector<HTMLInputElement>('input[min="1"][max="4"]')?.value).toBe('3')
    expect(host.querySelector<HTMLInputElement>('input[min="5"][max="240"]')?.value).toBe('30')
    const contracts = [...host.querySelectorAll('fieldset')].find(field => /Contratos de mi área en Notion|Contracts for my area in Notion/.test(field.textContent ?? ''))
    expect(contracts?.querySelectorAll('input')).toHaveLength(3)
    expect(host.querySelector('[role="combobox"][aria-label$="9/10"]')).toBeTruthy()
    const scope = host.querySelector<HTMLButtonElement>('button[role="combobox"][aria-label*="Jira"]')!
    expect(scope.textContent).toMatch(/Solo las asignadas a mí|Only tasks assigned to me/)
    await act(async () => scope.click())
    const projectOption = Array.from(document.querySelectorAll<HTMLElement>('[role="option"]'))
      .find(option => /Todas las tareas del proyecto|All tasks in the project/.test(option.textContent ?? ''))!
    await act(async () => projectOption.click())
    await act(async () => host.querySelector('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })))
    expect(put).toHaveBeenCalledWith('/assistants/settings', { version: 0, config: expect.objectContaining({ jira_assignee_scope: 'project' }) })
    expect(get.mock.calls.some(([path]) => path === '/assistants/settings')).toBe(true)
    expect(get.mock.calls.some(([path]) => path.startsWith('/assistants/projects/'))).toBe(false)
  } finally {
    await act(async () => root.unmount())
    host.remove()
    cache.clear()
    get.mockRestore()
    put.mockRestore()
  }
})

it('envía el identificador abierto aunque todavía esté cargando el detalle y también al abrir una microtarea', async () => {
  const { AssistantPanel } = await import('./AssistantPanel')
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  const get = vi.spyOn(api, 'get').mockResolvedValue({ item: null, messages: [] })
  const post = vi.spyOn(api, 'post').mockResolvedValue({ item: null, messages: [] })
  const cache = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  const host = document.body.appendChild(document.createElement('div'))
  const app = createRoot(host)
  try {
    for (const selection of [{ issueId: 'case-a' }, { workId: 'work-b' }]) {
      await act(async () => app.render(
        <QueryClientProvider client={cache}><ToastProvider><MemoryRouter>
          <AssistantPanel {...selection} tracked={1} issue={undefined} work={undefined} issueProject="" issueActive
            issueError={null} connections busy={false} onClose={() => {}} onDismiss={() => {}} onRestore={() => {}} onRetry={() => {}} />
        </MemoryRouter></ToastProvider></QueryClientProvider>,
      ))
      const input = host.querySelector('textarea')!
      await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(input, '¿Qué pasó?')
        input.dispatchEvent(new Event('input', { bubbles: true }))
      })
      await act(async () => { host.querySelector('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })) })
      expect(post.mock.lastCall).toEqual(['/assistants/chat', { text: '¿Qué pasó?', mode: 'chat',
        ...(selection.issueId ? { case_id: 'case-a' } : { work_id: 'work-b' }) }])
    }
  } finally {
    await act(async () => app.unmount())
    host.remove()
    cache.clear()
    get.mockRestore()
    post.mockRestore()
  }
})
