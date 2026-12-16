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
    ["upgrade_legacy_busy", "upgrade_runtime_unconfirmed"].includes(code) ?
      "Cerrá la versión anterior de Agent Hub y volvé a intentarlo." :
      `No se pudieron actualizar tus datos (${code}). La base anterior se conserva.`
  const retryable = ["upgrade_runtime_unconfirmed", "upgrade_legacy_busy", "snapshot_cut_timeout",
    "snapshot_lock_timeout", "desktop_recordings_pause_unconfirmed"].includes(code)
  parentPort!.postMessage({ error: message, retryable, status: space ? 507 : 503 })
}
