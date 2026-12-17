/**
 * Confirmación de salud de la versión recién aplicada. Sin Electron: procesos, disco y reloj son inyectables. El vigía y la
 * recuperación del arranque son de `update-watchdog.ts` y `update-recovery.ts`; aquí sólo se decide cuándo una versión nueva está sana.
 */
import { execFile } from "node:child_process"
import { promisify } from "node:util"
import { existsSync } from "node:fs"
import { settled } from "./update-watchdog.js"
import { crossesMemoryUpgrade, hasIncomingRemnants, inspectSides, rollbackRequestFile, validateLayout, advancePhase, clearTransactionFiles, healthyFile, readTransaction, startedFile, writeJsonDurable, type UpdateTransaction } from "./update-transaction.js"

/** Arranque de core y sesión del escritorio: igual a `SESSION_TIMEOUT_MS` de main.ts. */
export const HEALTH_STARTUP_MS = 60_000
/** Core, daemon, sesión y sonda MCP deben mantenerse sanos este tiempo seguido antes de confirmar. */
export const HEALTH_STABLE_MS = 30_000
/** Tope de una sonda `tools/list`. */
export const HEALTH_PROBE_TIMEOUT_MS = 15_000
/** Holgura para planificación, E/S y reintentos de la sonda. */
export const HEALTH_MARGIN_MS = 75_000
/** Plazo que tiene la versión nueva para confirmar salud antes de volver a la anterior: arranque + ventana estable + sonda + holgura (180 s). */
export const HEALTH_DEADLINE_MS = HEALTH_STARTUP_MS + HEALTH_STABLE_MS + HEALTH_PROBE_TIMEOUT_MS + HEALTH_MARGIN_MS

/** Hora de inicio de un proceso (`ps -o lstart=`); junto con el PID identifica al proceso aunque el PID se recicle. */
export async function processStartTime(pid: number): Promise<string | null> {
  try {
    const { stdout } = await promisify(execFile)("/bin/ps", ["-o", "lstart=", "-p", String(pid)], { timeout: 5_000, windowsHide: true })
    return String(stdout).trim() || null
  } catch {
    return null
  }
}

/** Resultado de inspeccionar un PID: `unknown` cuando `ps` falla o vence, que no equivale a que el proceso no exista. */
export type ProcessProbe = { kind: "alive"; start: string } | { kind: "absent" } | { kind: "unknown" }

/** `ps -p` termina con código 1 y sin salida cuando el PID no existe; cualquier otro fallo o el tiempo agotado es `unknown`. */
export async function probeProcessStart(pid: number): Promise<ProcessProbe> {
  try {
    const { stdout } = await promisify(execFile)("/bin/ps", ["-o", "lstart=", "-p", String(pid)], { timeout: 5_000, windowsHide: true })
    const start = String(stdout).trim()
    return start ? { kind: "alive", start } : { kind: "absent" }
  } catch (error) {
    const failure = error as { code?: unknown; killed?: boolean; stdout?: unknown }
    return failure.code === 1 && !failure.killed && !String(failure.stdout ?? "").trim() ? { kind: "absent" } : { kind: "unknown" }
  }
}

export interface StableHealth {
  /** `true` cuando core, daemon, sesión y la sonda MCP están sanos. Sólo lee: no cambia ningún estado. */
  healthy: () => boolean | Promise<boolean>
  now?: () => number
  pollMs?: number
  stableMs?: number
  /** Tras este tiempo sin lograrlo se deja de intentar. */
  giveUpMs?: number
}

/** Observa sin mutar nada y avisa una sola vez cuando la salud se mantiene durante la ventana estable. Devuelve la función que lo detiene. */
export function whenStablyHealthy(deps: StableHealth, onHealthy: () => void | Promise<void>): () => void {
  const now = deps.now ?? Date.now
  const startedAt = now()
  let healthySince: number | null = null
  let done = false
  let busy = false
  const tick = async (): Promise<void> => {
    const current = now()
    if (current - startedAt > (deps.giveUpMs ?? 5 * 60_000)) { stop(); return }
    const sane = await Promise.resolve(deps.healthy()).catch(() => false)
    if (done) return
    if (!sane) { healthySince = null; return }
    healthySince ??= now()
    if (now() - healthySince < (deps.stableMs ?? HEALTH_STABLE_MS)) return
    done = true
    stop()
    await onHealthy()
  }
  // Una sola evaluación a la vez: una sonda lenta no se solapa con la siguiente.
  const timer = setInterval(() => {
    if (done || busy) return
    busy = true
    void tick().catch(() => undefined).finally(() => { busy = false })
  }, deps.pollMs ?? 2_000)
  timer.unref()
  function stop(): void { clearInterval(timer) }
  return stop
}

export interface HealthDeps extends StableHealth {
  /** `<stateDir>/update`. */
  updateDir: string
  transaction: UpdateTransaction
  pid: number
  startTime: string
  /** Borra el respaldo de forma durable (rechaza si algo quedó o el fsync falla). */
  discardBackup: () => Promise<void>
  /** Persists trust and other state before health is declared. */
  onConfirmed?: () => void
  /** Runs only after healthy/done and transaction cleanup are durable. */
  onCompleted?: () => void
  log: (line: string) => void
}

/**
 * Se arma al arrancar la versión recién instalada. Registra su PID y hora de inicio (`started-<id>.json`, fase `launched`) y,
 * con core, daemon y sesión sanos durante la ventana estable: persiste lo que traía, escribe `healthy-<id>.json`, avanza a
 * `healthy`, borra el respaldo de forma durable y recién entonces cierra la transacción. Cada paso es repetible; si algo falla no
 * se declara sana, se conserva el respaldo y el vigía revierte al vencer su plazo.
 */
export function confirmWhenHealthy(deps: HealthDeps): () => void {
  const now = deps.now ?? Date.now
  const { updateDir, transaction: tx } = deps
  writeJsonDurable(startedFile(updateDir, tx.transaction_id), { transaction_id: tx.transaction_id, version: tx.to.version, pid: deps.pid, start: deps.startTime })
  const current = readTransaction(updateDir)
  if (current.kind !== "ok" || current.tx.transaction_id !== tx.transaction_id) throw new Error("la transacción cambió antes de registrar la app nueva")
  const identity = { new_app: { pid: deps.pid, start: deps.startTime } }
  if (current.tx.phase === "swapped") advancePhase(updateDir, tx.transaction_id, "launched", identity)
  else if (["launched", "admitting", "admitted"].includes(current.tx.phase)) advancePhase(updateDir, tx.transaction_id, current.tx.phase, identity)
  else throw new Error(`la fase ${current.tx.phase} no admite una app nueva`)
  return whenStablyHealthy(deps, async () => {
    try {
      deps.onConfirmed?.()
      writeJsonDurable(healthyFile(updateDir, tx.transaction_id), { transaction_id: tx.transaction_id, version: tx.to.version, at: new Date(now()).toISOString() })
      advancePhase(updateDir, tx.transaction_id, "healthy")
      await deps.discardBackup()
      advancePhase(updateDir, tx.transaction_id, "done")
      clearTransactionFiles(updateDir, tx.transaction_id)
      deps.onCompleted?.()
      deps.log(`[updater] v${tx.to.version}: actualización confirmada (${tx.transaction_id})`)
    } catch (error) {
      deps.log(`[updater] no se confirmó la actualización; se conserva el respaldo y la evidencia: ${error instanceof Error ? error.message : String(error)}`)
    }
  })
}

/**
 * El vigía de 0.15 sólo entiende el marcador de salud. Antes de cambiar datos
 * cerramos su ventana de reversión. La admisión, el journal y el respaldo
 * siguen pendientes hasta que confirmWhenHealthy complete sus comprobaciones.
 */
export async function closeLegacyRollback(options: {
  updateDir: string
  stateDir: string
  installed: string | null
  version: string
  expectedId: string | undefined
  runtimeReady: (installed: string) => Promise<boolean>
}): Promise<boolean> {
  const { updateDir, installed, version, expectedId } = options
  const failure = new Error("No se pudo confirmar la instalación de Agent Hub antes de actualizar la memoria.")
  const initial = readTransaction(updateDir)
  if (initial.kind !== "ok") {
    if (expectedId || initial.kind === "corrupt" || (installed && hasIncomingRemnants(installed))) throw failure
    return false
  }
  const { transaction_id: id, watchdog } = initial.tx
  if (expectedId && expectedId !== id) throw failure
  if (!crossesMemoryUpgrade(initial.tx)) return false
  if (initial.tx.to.version !== version || initial.tx.paths.installed !== installed) throw failure
  validateLayout(initial.tx, options.stateDir)
  if (["healthy", "done"].includes(initial.tx.phase)) return false
  if (!watchdog) throw failure

  const current = () => {
    const read = readTransaction(updateDir)
    if (read.kind !== "ok") throw failure
    const { tx } = read
    if (tx.transaction_id !== id || tx.to.version !== version || tx.from.version !== initial.tx.from.version ||
        tx.paths.installed !== installed || tx.watchdog?.pid !== watchdog.pid || tx.watchdog.start !== watchdog.start ||
        existsSync(rollbackRequestFile(updateDir, id))) throw failure
    validateLayout(tx, options.stateDir)
    return tx
  }
  const deadline = Date.now() + 15_000
  const pause = async () => {
    if (Date.now() >= deadline) throw failure
    await new Promise(resolve => setTimeout(resolve, 100))
  }
  const watchdogAlive = async () => {
    const probe = await probeProcessStart(watchdog.pid)
    if (probe.kind === "unknown") throw failure
    return probe.kind === "alive" && probe.start === watchdog.start
  }
  // El proceso puede arrancar antes de que el vigía registre su PID.
  while (["swap_intent", "swapped"].includes(current().phase) && await watchdogAlive()) await pause()
  const tx = current()
  if (!["swap_intent", "swapped", "launched", "admitting", "admitted"].includes(tx.phase)) throw failure
  const confirmed = settled(updateDir, id) === "healthy"
  if (!confirmed && await watchdogAlive()) {
    if (tx.phase !== "launched" || tx.new_app?.pid !== process.pid ||
        tx.new_app.start !== await processStartTime(process.pid)) throw failure
  }
  if (!await options.runtimeReady(tx.paths.installed) || inspectSides(current()) !== "swapped") throw failure
  // Un relanzamiento por cambio de puerto conserva el marcador del primer proceso.
  if (!confirmed) {
    if (tx.phase === "swap_intent") advancePhase(updateDir, id, "swapped")
    writeJsonDurable(healthyFile(updateDir, id), { transaction_id: id, version, at: new Date().toISOString() })
  }
  // Si el vigía ya había tomado su última decisión, el marcador solo no basta.
  while (await watchdogAlive()) await pause()
  if (inspectSides(current()) !== "swapped" || settled(updateDir, id) !== "healthy") throw failure
  return true
}
