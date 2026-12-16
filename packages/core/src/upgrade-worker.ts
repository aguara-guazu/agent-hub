import { parentPort, workerData } from "node:worker_threads"
import { Vault, recoverSnapshotsAtStartup, upgradeMemory } from "@agenthub/memory"

const { directory, databasePath } = workerData
const vault = new Vault(directory)
try {
  recoverSnapshotsAtStartup(directory, vault, { hubDatabase: databasePath, desktopRecordings: process.env.AGENTHUB_RECORDINGS_DIR, consumer: "core" })
  await upgradeMemory(directory, vault, (phase, progress, work) => parentPort!.postMessage({ phase, progress, work }))
  parentPort!.postMessage({ done: true })
} catch (error) {
  const failure = error as { status?: number; code?: string; detail?: string; message?: string }
  const space = failure.code === "snapshot_insufficient_space" || failure.code === "ENOSPC" || failure.detail === "upgrade_space"
  const reason = failure.detail ?? failure.message ?? ""
  const code = /^[a-z_]{1,80}$/.test(reason) ? reason : "upgrade_failed"
  const message = space ? failure.code === "snapshot_insufficient_space" ? failure.message :
    "No hay espacio suficiente. Liberá espacio y volvé a intentarlo." :
    code === "upgrade_lock_timeout" ?
      "Otro proceso no liberó los datos en 10 minutos. Cerrá ese proceso y elegí Reintentar." :
    code === "upgrade_proc_unavailable" ?
      "No se pudo comprobar si tus datos están en uso. Revisá el acceso a /proc. Para identificar archivos abiertos, instalá lsof (paquete lsof)." :
    code === "upgrade_runtime_unconfirmed" ?
      "No se pudo comprobar el acceso exclusivo a tus datos. Revisá los permisos y volvé a intentarlo." :
    code === "upgrade_legacy_busy" ?
      "Tus datos están en uso. Cerrá el proceso que los está usando y volvé a intentarlo." :
    process.platform === "linux" && code === "backup_local_key_unavailable" ?
      "No se pudo guardar la clave del respaldo. Revisá los permisos de tu carpeta de datos o instalá secret-tool (paquete libsecret-tools) y habilitá el servicio de secretos." :
      `No se pudieron actualizar tus datos (${code}). La base anterior se conserva.`
  const retryable = ["upgrade_runtime_unconfirmed", "upgrade_legacy_busy", "snapshot_cut_timeout",
    "snapshot_lock_timeout", "desktop_recordings_pause_unconfirmed"].includes(code)
  parentPort!.postMessage({ error: message, retryable, status: space ? 507 : 503 })
}
