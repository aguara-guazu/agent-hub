import type { ReactNode } from "react"
import { Banner, Button } from "../../components/ui"
import { useT } from "../../i18n"
import { useMemoryStatus } from "../../lib/memory"
import { RecoveryActions } from "../../modules/memory/RecoveryActions"
import { workerActive, workerRetrying } from "./memory"

/**
 * El único aviso de página de una sección que depende de la memoria. Prioridad: memoria caída o migrando,
 * después `own` (el aviso propio de la sección) y por último el bucle de trabajos detenido. Devuelve `null` si no hay nada.
 */
export function useMemoryBanner(own: ReactNode = null): ReactNode {
  const { t } = useT("settings")
  const status = useMemoryStatus()
  const data = status.data
  if (status.error) return <Banner tone="danger" action={<Button small onClick={() => void status.refetch()}>{t("page.memory.retry")}</Button>}>{t("page.memory.unreachable")}</Banner>
  if (!data) return own
  if (data.state === "unavailable") return <Banner tone="danger" action={<Button small onClick={() => void status.refetch()}>{t("page.memory.retry")}</Button>}>{t("page.memory.unavailable")}</Banner>
  if (data.state === "migrating") {
    const total = data.migration?.total ?? 0
    const percent = total ? Math.floor((data.migration?.copied ?? 0) * 100 / total) : null
    return <Banner tone="neutral">{percent === null ? t("page.memory.migrating") : t("page.memory.migratingPercent", { percent })}</Banner>
  }
  if (data.migration?.code === "restore_pending") return <Banner tone="warn"><RecoveryActions /></Banner>
  if (data.state === "migration_pending" && data.migration?.blocking) return <Banner tone="warn">{t("page.memory.waiting")}</Banner>
  if (data.state === "migration_pending" && data.migration?.action_required) return <Banner tone="warn"><div className="memory-recovery">{t("page.memory.actionRequired")}<RecoveryActions /></div></Banner>
  if (data.state === "migration_pending") return <Banner tone="warn">{t("page.memory.migrationPending")}</Banner>
  if (own) return own
  if (data.ready && workerRetrying(data)) return <Banner tone="warn">{t("page.memory.workerRetrying")}</Banner>
  if (data.ready && !workerActive(data)) return <Banner tone="warn">{t("page.memory.workerIdle")}</Banner>
  return null
}
