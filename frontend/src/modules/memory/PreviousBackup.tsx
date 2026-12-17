import { useLayoutEffect, useRef, useState } from "react"
import { Link } from "react-router-dom"
import { useMutation, useQueryClient } from "@tanstack/react-query"
import { Button, Chip, ConfirmDialog, Row, SkeletonRows, useToast } from "../../components/ui"
import { useFormat, useT } from "../../i18n"
import { api, ApiError } from "../../lib/api"
import { useDocumentVisible } from "../../lib/visibility"
import { SettingRow } from "../../pages/settings/SettingRow"
import { useModules } from "../state"
import { previousKey, previousPath, usePreviousData, type PreviousBackup } from "./previousData"

// Consultar el contador de Inicio o abrir una ventana oculta no constituye aviso.
function Deadline({ backup, compact = false }: { backup: PreviousBackup; compact?: boolean }) {
  const { t } = useT("settings")
  const format = useFormat()
  const cache = useQueryClient()
  const visible = useDocumentVisible()
  const ref = useRef<HTMLSpanElement>(null)
  const { attempt, warn, acknowledged, retiring, delete_at } = backup
  useLayoutEffect(() => {
    const element = ref.current
    if (!delete_at || !element || !visible || !warn || acknowledged || retiring || typeof IntersectionObserver === "undefined") return
    const controller = new AbortController()
    const { signal } = controller
    let revision = 0
    const observer = new IntersectionObserver(entries => {
      const entry = entries.at(-1)
      const current = ++revision
      if (signal.aborted || !entry?.isIntersecting || entry.intersectionRatio < 0.5) return
      const notify = async () => {
        const shown = await (window.agentHub?.getWindowVisibility?.() ?? true)
        if (signal.aborted || current !== revision || !element.isConnected || !shown || document.visibilityState !== "visible") return
        observer.disconnect()
        await api.post(previousPath + "/notice", { attempt }, signal)
        if (!signal.aborted) await cache.invalidateQueries({ queryKey: previousKey })
      }
      void notify().catch(error => {
        if (!signal.aborted && error instanceof ApiError && error.code === "upgrade_attempt_changed")
          void cache.invalidateQueries({ queryKey: previousKey })
      })
    }, { threshold: 0.5 })
    observer.observe(element)
    return () => { controller.abort(); observer.disconnect() }
  }, [visible, warn, acknowledged, retiring, attempt, cache, delete_at])
  if (!delete_at) return null
  const date = format.date(delete_at)
  return <span ref={ref} title={date}>{t("system.previous.deadline", { when: compact ? format.relative(delete_at) : date })}</span>
}

export function PreviousBackupNotice({ backup }: { backup: PreviousBackup }) {
  const { t } = useT("settings")
  return <Row title={t("system.previous.label")} sub={<Deadline backup={backup} compact />}
    meta={<Chip tone="warn">{t("system.previous.soon")}</Chip>}
    action={<Link className="btn btn-sm" to="/settings?section=sistema">{t("system.previous.review")}</Link>} />
}

export function PreviousBackupSetting({ ready }: { ready: boolean }) {
  const { t } = useT("settings")
  const { t: common } = useT("common")
  const format = useFormat()
  const enabled = useModules().data?.memory === true && ready
  const query = usePreviousData(enabled)
  const toast = useToast()
  const cache = useQueryClient()
  const [confirm, setConfirm] = useState<string | null>(null)
  const detail = (error: unknown) => {
    const code = error instanceof ApiError ? error.code : undefined
    switch (code) {
      case "upgrade_legacy_busy": return t("system.previous.busy")
      case "upgrade_attempt_changed": return t("system.previous.stale")
      case "upgrade_disk_full": return t("system.previous.full")
      case "upgrade_permission_denied": return t("system.previous.permissions")
      case "upgrade_disk_io": return t("system.previous.disk")
      case "upgrade_retirement_blocked": return t("system.previous.blocked")
      case "upgrade_access_unknown": return t("system.previous.unknown")
      case "upgrade_data_changed": return t("system.previous.changed")
      default: return t("system.previous.retry")
    }
  }
  const remove = useMutation({
    mutationFn: ({ attempt, confirmation }: PreviousBackup) => api.post(previousPath + "/retire", { attempt, confirmation }),
    onSuccess: (_, backup) => {
      cache.setQueryData(previousKey, backup.cleanup_pending ? { cleanup_pending: true, migration_failed: false, can_retire: false } : null)
      toast.success(t(backup.cleanup_pending ? "system.previous.partialDelete" : "system.previous.deleted"))
    },
    onError: error => toast.error(t("system.previous.failed"), detail(error)),
    onSettled: () => { setConfirm(null); void cache.invalidateQueries({ queryKey: previousKey }) },
  })
  if (!enabled) return null
  if (query.isPending) return <SkeletonRows count={1} avatar={false} />
  if (query.isError) return <SettingRow label={t("system.previous.failed")} hint={detail(query.error)}>
    <Button small onClick={() => void query.refetch()}>{common("actions.retry")}</Button>
  </SettingRow>
  const backup = query.data
  if (!backup) return null
  const failed = backup.migration_failed && <SettingRow label={t("system.previous.importFailed")} hint={t("system.previous.preserved")}>
    <Chip tone="warn">{t("system.previous.notImported")}</Chip>
  </SettingRow>
  const pending = backup.cleanup_pending && <SettingRow label={t("system.previous.cleanup")} hint={t("system.previous.cleanupRetry")}>
    <Chip tone="warn">{t("system.previous.pending")}</Chip>
  </SettingRow>
  if (!("attempt" in backup) || backup.can_retire === false) return <>{failed}{pending}</>
  const confirmation = backup.confirmation ?? backup.attempt
  const large = backup.bytes >= 1024 ** 3
  const size = format.number(backup.bytes / (large ? 1024 ** 3 : 1024 ** 2), { maximumFractionDigits: 2 }) + (large ? " GiB" : " MiB")
  const unchecked = backup.unverified && !backup.migration_failed
  const hint = backup.retiring ? t("system.previous.retiring")
    : unchecked ? t("system.previous.onHold")
    : backup.cleanup_pending ? t("system.previous.paused") : <Deadline backup={backup} />
  const loss = t(backup.migration_failed ? "system.previous.failedLoss" : unchecked ? "system.previous.unverifiedLoss" : "system.previous.loss")
  return <>
    {failed}
    {pending}
    <SettingRow label={t(unchecked ? "system.previous.unverified" : "system.previous.label")} hint={<>{size} · {hint}</>}>
      {backup.warn && !backup.retiring && <Chip tone="warn">{t("system.previous.soon")}</Chip>}
      <Button small disabled={remove.isPending} onClick={() => setConfirm(confirmation)}>{t("system.previous.remove")}</Button>
    </SettingRow>
    <ConfirmDialog open={confirm === confirmation} title={t("system.previous.confirm")}
      message={backup.cleanup_pending ? loss + " " + t("system.previous.keepPending") : loss}
      confirmLabel={t("system.previous.remove")} busy={remove.isPending} onClose={() => setConfirm(null)}
      onConfirm={() => remove.mutate(backup)} />
  </>
}
