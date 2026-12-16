import { useQuery } from "@tanstack/react-query"
import { api } from "../../lib/api"

export interface PreviousBackup {
  migration_failed: boolean
  cleanup_pending: boolean
  can_retire: boolean
  attempt: string
  bytes: number
  delete_at: string | null
  unverified: boolean
  confirmation?: string
  warn: boolean
  acknowledged: boolean
  retiring: boolean
}

type PreviousStatus = PreviousBackup
  | { migration_failed: true; cleanup_pending?: false }
  | { migration_failed: false; cleanup_pending: true; can_retire: false }

export const previousPath = "/memory/backups/previous"
export const previousKey = ["memory", "previous-backup"] as const

export function usePreviousData(enabled: boolean) {
  return useQuery({
    queryKey: previousKey,
    queryFn: async ({ signal }) => (await api.get<{ backup: PreviousStatus | null }>(previousPath, signal)).backup,
    enabled,
    staleTime: 60_000,
    refetchInterval: query => query.state.data ? 3_600_000 : false,
  })
}
