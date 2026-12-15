import { Button } from "../../components/ui"
import { useT } from "../../i18n/useT"
import { useOfflineBackups, useRestoreOffline, useRetryMigration } from "./memory-view"

/** Las dos salidas cuando falta la memoria local. Restaurar un respaldo es la preferida: no depende de PostgreSQL ni de abrir la base. */
export function RecoveryActions() {
  const { t } = useT("memory")
  const backups = useOfflineBackups(), restore = useRestoreOffline(), retry = useRetryMigration()
  const newest = backups.data?.items?.[0]
  return <>
    {newest && <Button small variant="primary" disabled={restore.isPending} onClick={() => restore.mutate(newest.id)}>{t("gate.restoreBackup")}</Button>}
    <Button small variant={newest ? undefined : "primary"} disabled={retry.isPending} onClick={() => retry.mutate()}>{t("gate.importAgain")}</Button>
  </>
}
