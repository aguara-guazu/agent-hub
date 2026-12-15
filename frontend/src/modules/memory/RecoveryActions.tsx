import { useState } from "react"
import { Button, ConfirmDialog } from "../../components/ui"
import { useT } from "../../i18n/useT"
import { useMemoryStatus } from "../../lib/memory"
import { useOfflineBackups, useRecoverCopy, useRestoreOffline, useRestorePrepared } from "./memory-view"

/**
 * Las salidas cuando falta la memoria local, una a la vez y solo cuando existen: recuperar la copia importada,
 * o restaurar la última copia de seguridad verificada. No hay botón de importar: PostgreSQL no se toca.
 */
export function RecoveryActions() {
  const { t } = useT("memory")
  const status = useMemoryStatus()
  const code = status.data?.migration?.code
  const surviving = code === "legacy_surviving_copy"
  const prepared = useRestorePrepared()
  const backups = useOfflineBackups(!surviving && !prepared)
  const restore = useRestoreOffline(), recover = useRecoverCopy()
  const [confirm, setConfirm] = useState(false)
  const busy = restore.isPending || recover.isPending
  if (prepared) return <span className="xs" role="status">{t("gate.restartNotice")}</span>
  if (code === "legacy_link_unsupported") return <span className="xs" role="status">{t("gate.linkUnsupported")}</span>
  if (surviving) return <Button small variant="primary" disabled={busy} onClick={() => recover.mutate()}>{t("gate.recoverCopy")}</Button>
  if (backups.isPending) return <span className="xs t3" role="status">{t("gate.lookingForBackups")}</span>
  if (backups.error) return <span className="xs t3" role="status">{t("gate.backupsFailed", { reason: backups.error instanceof Error ? backups.error.message : "" })}</span>
  const latest = backups.data.items.filter(item => item.verified).sort((a, b) => b.created_at.localeCompare(a.created_at))[0]
  if (!latest) return <span className="xs t3" role="status">{t("gate.noBackup", { code: code ?? status.data?.code ?? "legacy_evidence" })}</span>
  const date = new Date(latest.created_at).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" })
  return <>
    <Button small variant="primary" disabled={busy} onClick={() => setConfirm(true)}>{t("gate.restoreBackup")}</Button>
    <ConfirmDialog open={confirm} title={t("gate.restoreTitle", { date })} message={t("gate.restoreMessage")} confirmLabel={t("gate.restoreConfirm")}
      busy={restore.isPending} onClose={() => { if (!restore.isPending) setConfirm(false) }}
      onConfirm={() => restore.mutate(latest.id, { onSettled: () => setConfirm(false) })} />
  </>
}
