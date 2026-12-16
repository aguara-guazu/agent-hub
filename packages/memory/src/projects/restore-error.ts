import { MemoryError } from "../contracts.js"
import { backupError } from "./backup-space.js"

export function restoreError(error: unknown): unknown {
  if (!(error instanceof Error) || error instanceof MemoryError) return error
  const { message } = error
  const code = (error as NodeJS.ErrnoException).code
  if (message === "snapshot_insufficient_space" || backupError(error) instanceof MemoryError)
    return new MemoryError(507, "No hay espacio suficiente para restaurar el respaldo. Liberá espacio y volvé a intentarlo.", false, "snapshot_insufficient_space")
  if (message === "snapshot_auth_confirmation_required")
    return new MemoryError(409, "No hay una clave local para comprobar el origen del respaldo.", false, message)
  if (message === "snapshot_auth_invalid")
    return new MemoryError(422, "La firma del respaldo no coincide con las claves de este equipo. Elegí otro respaldo.", false, message)
  if (/^(backup_(auth_key|keychain|local_key)_|snapshot_auth_key_)/.test(message))
    return new MemoryError(503, "No se pudo acceder a la clave del respaldo. Revisá el acceso al llavero y volvé a intentarlo.", true, "snapshot_auth_key_unavailable")
  if (message === "snapshot_restore_pending")
    return new MemoryError(409, "Ya hay una restauración pendiente. Reiniciá Agent Hub para completarla.", false, message)
  if (message === "snapshot_lock_timeout" || message.endsWith("_busy") || code === "EBUSY")
    return new MemoryError(409, "Los datos están en uso. Esperá unos segundos y volvé a intentarlo.", true, "snapshot_restore_busy")
  if (code === "ENOENT" || code === "ENOTDIR")
    return new MemoryError(404, "No se encontró el archivo del respaldo. Revisá la ruta.", false, "snapshot_not_found")
  if (code === "EACCES" || code === "EPERM" || code === "EROFS")
    return new MemoryError(403, "Revisá los permisos de lectura del respaldo y de escritura de la carpeta de datos.", false, "snapshot_access_denied")
  if (message === "snapshot_entry_too_large" || message === "snapshot_too_large")
    return new MemoryError(422, "El respaldo supera el tamaño que se puede restaurar.", false, "snapshot_too_large")
  if (message.startsWith("snapshot_") || error instanceof SyntaxError || code === "EISDIR" || code === "Z_DATA_ERROR")
    return new MemoryError(422, "El respaldo está dañado o tiene un formato incompatible. Elegí otro archivo .ahb.", false, "snapshot_invalid")
  return error
}
