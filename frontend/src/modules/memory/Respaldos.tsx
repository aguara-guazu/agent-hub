import { useRef, useState } from "react"
import { useMutation, useQueryClient } from "@tanstack/react-query"
import { Button, ConfirmDialog, Input, List, SkeletonRows, useToast } from "../../components/ui"
import { useT } from "../../i18n"
import { api, ApiError, pickSaveFile, type SaveFileHandle } from "../../lib/api"
import { useMemoryStatus } from "../../lib/memory"
import { SettingRow, SettingsSection, useErrorDetail } from "../../pages/settings/SettingRow"
import { useMemoryAction } from "../../pages/settings/memory"

type SnapshotReceipt = { id: string; generation: string; bytes: number; retention?: { excess: number } }

/**
 * Respaldos locales: snapshot autenticado del conjunto (bases, originales y grabaciones) con rotación de tres.
 * La restauración se prepara por ruta local y se aplica al reiniciar, con el Hub detenido.
 */
export default function Respaldos() {
  const { t } = useT("settings")
  const toast = useToast()
  const detail = useErrorDetail()
  const cache = useQueryClient()
  const status = useMemoryStatus()
  const ready = status.data?.ready === true
  const [restorePath, setRestorePath] = useState("")
  const [legacyPath, setLegacyPath] = useState("")
  const [pending, setPending] = useState<string | null>(null)
  const [authPending, setAuthPending] = useState<string | null>(null)
  const [legacyPending, setLegacyPending] = useState<string | null>(null)
  const saveTarget = useRef<SaveFileHandle | null>(null)
  const backup = useMemoryAction<SnapshotReceipt>("export_backup", t("backups.createFailed"), async result => {
    try {
      const target = saveTarget.current
      saveTarget.current = null
      if (!target) throw new Error(t("backups.downloadFailed"))
      await api.downloadTo(`/memory/backups/${result.id}/download`, `agenthub-snapshot-${result.id}.ahb`, target)
      toast.success(t("backups.created"))
    } catch (error) {
      toast.error(t("backups.downloadFailed"), detail(error))
    }
  })
  const createBackup = () => {
    void pickSaveFile("agenthub-snapshot.ahb").then(target => {
      saveTarget.current = target
      backup.mutate({})
    }).catch(error => {
      if (error?.name === "AbortError") return
      if (error instanceof ApiError && error.code === "save_picker_unavailable") {
        toast.error(t("backups.pickerUnavailable"))
        return
      }
      toast.error(t("backups.pickerFailed"), detail(error))
    })
  }
  const restore = useMutation({
    mutationFn: ({ path, allowUnauthenticated }: { path: string; allowUnauthenticated?: boolean }) => api.post("/memory/restore", { path, allow_unauthenticated: allowUnauthenticated === true }),
    onSuccess: () => { setPending(null); setAuthPending(null); void cache.invalidateQueries(); toast.success(t("backups.restorePrepared")) },
    onError: (error, input) => {
      if (!input.allowUnauthenticated && error instanceof ApiError && error.code === "snapshot_auth_confirmation_required") {
        setPending(null)
        setAuthPending(input.path)
        return
      }
      setPending(null)
      toast.error(t("backups.restoreFailed"), detail(error))
    },
  })
  const legacy = useMutation({
    mutationFn: (path: string) => api.post("/memory/restore/legacy", { path }),
    onSuccess: () => { setLegacyPath(""); setLegacyPending(null); void cache.invalidateQueries(); toast.success(t("backups.legacy.imported")) },
    onError: error => { setLegacyPending(null); toast.error(t("backups.legacy.failed"), detail(error)) },
  })
  return (
    <SettingsSection title={t("sections.respaldos")}>
      {status.isPending ? <SkeletonRows count={3} avatar={false} /> : (
        <List>
          <SettingRow label={t("backups.memory.label")} hint={t("backups.memory.hint")}>
            <Button small disabled={!ready || backup.isPending} onClick={createBackup}>{backup.isPending ? t("backups.creating") : t("backups.create")}</Button>
          </SettingRow>
          <SettingRow label={t("backups.restore.label")} hint={t("backups.restore.hint")} htmlFor="restore-snapshot-path">
            <Input id="restore-snapshot-path" mono value={restorePath} onChange={event => setRestorePath(event.target.value)}
              placeholder={t("backups.restore.placeholder")} style={{ width: 280 }} />
            <Button small variant="danger" disabled={!ready || !restorePath.trim() || restore.isPending} onClick={() => setPending(restorePath.trim())}>
              {t("backups.restore.action")}
            </Button>
          </SettingRow>
          <SettingRow label={t("backups.legacy.label")} hint={t("backups.legacy.hint")} htmlFor="legacy-backup-path">
            <Input id="legacy-backup-path" mono value={legacyPath} onChange={event => setLegacyPath(event.target.value)}
              placeholder={t("backups.legacy.placeholder")} style={{ width: 280 }} />
            <Button small disabled={!ready || !legacyPath.trim() || legacy.isPending} onClick={() => setLegacyPending(legacyPath.trim())}>
              {t("backups.legacy.action")}
            </Button>
          </SettingRow>
        </List>
      )}
      <ConfirmDialog
        open={pending !== null}
        title={t("backups.restore.title", { file: pending ?? "" })}
        message={t("backups.restore.message")}
        confirmLabel={t("backups.restore.confirm")}
        destructive
        busy={restore.isPending}
        onClose={() => { if (!restore.isPending) setPending(null) }}
        onConfirm={() => { if (pending) restore.mutate({ path: pending }) }}
      />
      <ConfirmDialog
        open={authPending !== null}
        title={t("backups.restore.unauthenticatedTitle")}
        message={t("backups.restore.unauthenticatedMessage")}
        confirmLabel={t("backups.restore.unauthenticatedConfirm")}
        destructive
        busy={restore.isPending}
        onClose={() => { if (!restore.isPending) setAuthPending(null) }}
        onConfirm={() => {
          if (authPending) restore.mutate({ path: authPending, allowUnauthenticated: true })
          setAuthPending(null)
        }}
      />
    <ConfirmDialog
        open={legacyPending !== null}
        title={t("backups.legacy.confirmTitle")}
        message={t("backups.legacy.confirmMessage")}
        confirmLabel={t("backups.legacy.confirm")}
        destructive
        busy={legacy.isPending}
        onClose={() => { if (!legacy.isPending) setLegacyPending(null) }}
        onConfirm={() => { if (legacyPending) legacy.mutate(legacyPending) }}
      />
    </SettingsSection>
  )
}