import { operationModules } from '@agenthub/shared/modules'
import { useModules } from '../modules/state'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useEffect } from "react"
import { api } from './api'
import { useDocumentVisible } from "./visibility"
import { useToast } from '../components/Toast'

export interface MemoryEntity { archived_at?: string | null; archive_version?: number; id: string; kind: string; title: string; data: Record<string, any>; created_at: string; updated_at: string }
export interface Page<T = any> { items: T[]; total: number; limit: number; offset: number }
export const memoryCall = <T = any,>(operation: string, input: unknown = {}) => api.post<T>('/memory/call', { operation, input })
export const MEMORY_REFRESH_MS = 5000
export function useMemory<T = any>(operation: string, input: unknown = {}, enabled = true) {
  const modules = useModules().data
  enabled = enabled && operationModules(operation).every(id => modules?.[id] !== false)
  return useQuery({ queryKey: ['memory', operation, input], queryFn: () => memoryCall<T>(operation, input), enabled,
    // Writes are pushed by the core's revision long-poll; visible queries also refresh on focus.
    refetchInterval: false, refetchIntervalInBackground: false, refetchOnWindowFocus: "always" })
}
export function useMemoryMutation<T = any>(operation: string, onSuccess?: (data: T) => void) {
  const cache = useQueryClient(), toast = useToast()
  return useMutation({ mutationFn: (input: unknown) => memoryCall<T>(operation, input), onSuccess: data => {
    void cache.invalidateQueries({ queryKey: ['memory'] }); void cache.invalidateQueries({ queryKey: ['memory-status'] }); onSuccess?.(data)
  }, onError: error => toast.error('No se pudo completar', error.message) })
}
export function useMemoryStatus() {
  return useQuery({ queryKey: ['memory-status'], queryFn: () => api.get<any>('/memory/status'),
    refetchInterval: query => query.state.data?.state === "migrating" ? 2_000 : query.state.data?.migration?.blocking ? 5_000 : false })
}

/** One long-poll per visible shell: the core pushes a revision after committing writes; hidden windows stay quiet. */
export function useMemoryRevision() {
  const cache = useQueryClient()
  const visible = useDocumentVisible()
  useEffect(() => {
    if (!visible) return
    const controller = new AbortController()
    const { signal } = controller
    let revision: number | undefined
    let timer: ReturnType<typeof setTimeout> | undefined
    const pause = () => new Promise<void>(resolve => { timer = setTimeout(resolve, 2_000) })
    const invalidate = (resources?: string[]) => {
      const targets = resources?.length ? new Set(resources) : null
      if (!targets || targets.has("memory")) void cache.invalidateQueries({ queryKey: ["memory"] })
      if (!targets || targets.has("memory-status")) void cache.invalidateQueries({ queryKey: ["memory-status"] })
      if (!targets || targets.has("local-overview")) void cache.invalidateQueries({ queryKey: ["local-overview"] })
      if (!targets || targets.has("schedules")) void cache.invalidateQueries({ queryKey: ["schedules"] })
      if (!targets || targets.has("schedule-runs")) void cache.invalidateQueries({ queryKey: ["schedule-runs"] })
      if (!targets || targets.has("automations")) void cache.invalidateQueries({ queryKey: ["automations"] })
    }
    const loop = async () => {
      while (!signal.aborted) {
        try {
          const result = await api.get<{ revision: number; resources?: string[] }>(`/memory/revision?since=${revision ?? 0}`, signal)
          if (signal.aborted) break
          // An incompatible response must back off even before the first valid revision.
          if (!Number.isSafeInteger(result?.revision) || result.revision < 0) {
            await pause()
            continue
          }
          const unchanged = result.revision === (revision ?? 0)
          if (result.revision !== revision) {
            // The first response is the baseline: queries may have read before it arrived.
            if (revision === undefined || visible) invalidate(revision === undefined ? undefined : result.resources)
            revision = result.revision
          }
          if (unchanged) await pause()
        } catch {
          if (signal.aborted) break
          await pause()
        }
      }
    }
    void loop()
    return () => { controller.abort(); clearTimeout(timer) }
  }, [cache, visible])
}
export function entityPath(entity: { id: string; kind: string }, project?: string) {
  if (entity.kind === 'project') return `/projects/${entity.id}`
  return `/memory/entities/${entity.id}${project ? '?archive_project_id=' + encodeURIComponent(project) : ''}`
}
