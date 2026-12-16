import { useEffect, useRef, useState } from "react"
import { Link } from "react-router-dom"
import { useMutation, useQueryClient } from "@tanstack/react-query"
import { Button, Chip, ConfirmDialog, Row, SkeletonRows, useToast } from "../../components/ui"
import { useFormat, useT } from "../../i18n"
import { api } from "../../lib/api"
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
  useEffect(() => {
    if (!ref.current || !visible || !warn || acknowledged || retiring || typeof IntersectionObserver === "undefined") return
    const observer = new IntersectionObserver(entries => {
      if (!entries.some(entry => entry.isIntersecting && entry.intersectionRatio >= 0.5)) return
      observer.disconnect()
      void api.post(previousPath + "/notice", { attempt }).then(() => cache.invalidateQueries({ queryKey: previousKey }))
        .catch(() => { /* Sin acuse se posterga el borrado. */ })
    }, { threshold: 0.5 })
    observer.observe(ref.current)
    return () => observer.disconnect()
  }, [visible, warn, acknowledged, retiring, attempt, cache, delete_at])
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
  const remove = useMutation({
    mutationFn: (attempt: string) => api.post(previousPath + "/retire", { attempt }),
    onSuccess: () => {
      cache.setQueryData(previousKey, null)
      toast.success(t("system.previous.deleted"))
    },
    onError: () => toast.error(t("system.previous.failed"), t("system.previous.retry")),
    onSettled: () => { setConfirm(null); void cache.invalidateQueries({ queryKey: previousKey }) },
  })
  if (!enabled) return null
  if (query.isPending) return <SkeletonRows count={1} avatar={false} />
  if (query.isError) return <SettingRow label={t("system.previous.failed")} hint={t("system.previous.retry")}>
    <Button small onClick={() => void query.refetch()}>{common("actions.retry")}</Button>
  </SettingRow>
  const backup = query.data
  if (!backup) return null
  if (backup.migration_failed) return <SettingRow label={t("system.previous.importFailed")} hint={t("system.previous.preserved")}>
    <Chip tone="warn">{t("system.previous.notImported")}</Chip>
  </SettingRow>
  const large = backup.bytes >= 1024 ** 3
  const size = format.number(backup.bytes / (large ? 1024 ** 3 : 1024 ** 2), { maximumFractionDigits: 2 }) + (large ? " GiB" : " MiB")
  return <>
    <SettingRow label={t("system.previous.label")} hint={<>{size} · {backup.retiring ? t("system.previous.retiring") : <Deadline backup={backup} />}</>}>
      {backup.warn && !backup.retiring && <Chip tone="warn">{t("system.previous.soon")}</Chip>}
      <Button small disabled={remove.isPending} onClick={() => setConfirm(backup.attempt)}>{t("system.previous.remove")}</Button>
    </SettingRow>
    <ConfirmDialog open={confirm === backup.attempt} title={t("system.previous.confirm")} message={t("system.previous.loss")}
      confirmLabel={t("system.previous.remove")} busy={remove.isPending} onClose={() => setConfirm(null)}
      onConfirm={() => remove.mutate(backup.attempt)} />
  </>
}
