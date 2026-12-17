/**
 * Cliente y orquestador de la parada coordinada del Hub (`/api/internal/hub-stop`) para una actualización o un cierre de la
 * persona. Core lleva los plazos; aquí sólo se crea la parada, se sondea, se adquiere el lease cuando está `ready` y se hace
 * commit. Sin Electron: la red, el reloj y los procesos son inyectables.
 */
import type { UpdateReason, UpdateStopReport } from "./update-report.js"
import { CORE_EXIT_WAIT_MS, CoreDidNotExit, DRAIN_SECRET_HEADER, DrainLeaseLost, LEASE_SAFETY_MS, LEASE_TTL_MAX_MS, type DrainLease } from "./update-lease.js"

export type HubStopReason = "update" | "quit"
export type HubStopState = "requested" | "notifying" | "waiting_confirmations" | "waiting_members" | "stopping_fleet" | "ready" | "applied" | "resumed" | "postponed" | "cancelled"
export type HubStopAction = "retry" | "cancel" | "commit"

const STATES: readonly HubStopState[] = ["requested", "notifying", "waiting_confirmations", "waiting_members", "stopping_fleet", "ready", "applied", "resumed", "postponed", "cancelled"]

export interface HubStopView {
  stopId: string
  sourceId: string
  /** Sólo en una actualización aplicada: la transacción que el core nuevo debe admitir. */
  transactionId: string | null
  targetVersion: string | null
  reason: HubStopReason
  state: HubStopState
  deadlineAt: string | null
  forceAt: string | null
  graceStartedAt: string | null
  /** Después de un `postponed`, hasta cuándo el backend devuelve esa misma parada en vez de crear otra. */
  retryNotBefore: string | null
  backupPending: boolean
  ready: boolean
  forced: boolean
  waitingFor: { coordinators: string[]; leadersInTurn: string[]; members: string[] }
  error: { code: string; detail: string | null; actions: HubStopAction[] } | null
}

export type HubStopDrain =
  | { kind: "lease"; lease: DrainLease }
  | { kind: "converging"; reasons: string[] }
  | { kind: "refused"; reasons: string[] }
  | { kind: "unavailable" }

export interface HubStopClientDeps {
  call: (path: string, init: { method: "GET" | "POST"; headers: Record<string, string>; body?: string }) => Promise<Response>
  secret: string
  log: (line: string) => void
  now?: () => number
}

const text = (value: unknown): string | null => typeof value === "string" && value ? value : null
const list = (value: unknown): string[] => Array.isArray(value) ? value.filter((item): item is string => typeof item === "string") : []

/** Valida lo mínimo que el desktop usa de la vista; cualquier otra forma se descarta como no confiable. */
export function parseStopView(body: unknown): HubStopView | null {
  const view = body as Record<string, any> | null
  const stopId = text(view?.stop_id)
  const sourceId = text(view?.source_id)
  // El contrato del backend siempre trae source_id: una vista sin él (o vacío, o de otro tipo) no se puede interpretar.
  if (!view || !stopId || !sourceId || (view.reason !== "update" && view.reason !== "quit") || !STATES.includes(view.state)) return null
  const waiting = view.waiting_for ?? {}
  const error = view.error && typeof view.error === "object" ? view.error as Record<string, any> : null
  const actions = list(error?.actions).filter((action): action is HubStopAction => action === "retry" || action === "cancel" || action === "commit")
  return {
    stopId, sourceId, transactionId: text(view.transaction_id), targetVersion: text(view.target_version), reason: view.reason, state: view.state,
    deadlineAt: text(view.deadline_at), forceAt: text(view.force_at), graceStartedAt: text(view.grace_started_at), retryNotBefore: text(view.retry_not_before),
    backupPending: view.backup_pending === true,
    ready: view.ready === true, forced: view.forced === true,
    waitingFor: {
      coordinators: list(waiting.coordinators), leadersInTurn: list(waiting.leaders_in_turn),
      members: Array.isArray(waiting.members) ? waiting.members.flatMap((member: any) => text(member?.member_id) ? [member.member_id as string] : []) : [],
    },
    error: error && text(error.code) ? { code: error.code, detail: text(error.detail), actions } : null,
  }
}

export class HubStopClient {
  private readonly now: () => number

  constructor(private readonly deps: HubStopClientDeps) {
    this.now = deps.now ?? (() => performance.now())
  }

  private headers(json: boolean): Record<string, string> {
    return { [DRAIN_SECRET_HEADER]: this.deps.secret, ...(json ? { "Content-Type": "application/json" } : {}) }
  }

  /** `body`: `view` (una parada válida), `null` (JSON null explícito: no hay parada), `invalid` (200 que no se puede interpretar) o `error` (no es 2xx). */
  private async view(path: string, method: "GET" | "POST", body?: Record<string, unknown>): Promise<{ view: HubStopView | null; status: number | null; body: "view" | "null" | "invalid" | "error" }> {
    try {
      const response = await this.deps.call(path, { method, headers: this.headers(body !== undefined), ...(body ? { body: JSON.stringify(body) } : {}) })
      if (!response.ok) { await response.body?.cancel().catch(() => undefined); return { view: null, status: response.status, body: "error" } }
      let parsed: unknown
      try { parsed = JSON.parse(await response.text()) } catch { return { view: null, status: response.status, body: "invalid" } }
      if (parsed === null) return { view: null, status: response.status, body: "null" }
      const view = parseStopView(parsed)
      return view ? { view, status: response.status, body: "view" } : { view: null, status: response.status, body: "invalid" }
    } catch (error) {
      this.deps.log(`[hub-stop] ${path}: ${error instanceof Error ? error.message : String(error)}`)
      return { view: null, status: null, body: "error" }
    }
  }

  /** Crea o reutiliza la parada de este `sourceId`. */
  request(sourceId: string, reason: HubStopReason, targetVersion?: string) {
    return this.view("/api/internal/hub-stop", "POST", { source_id: sourceId, reason, ...(targetVersion ? { target_version: targetVersion } : {}) })
  }
  /** Sin `stopId`, la parada activa que tenga el backend. */
  status(stopId?: string) { return this.view(stopId ? `/api/internal/hub-stop/status?stop_id=${encodeURIComponent(stopId)}` : "/api/internal/hub-stop/status", "GET") }
  retry(stopId: string) { return this.view("/api/internal/hub-stop/retry", "POST", { stop_id: stopId }) }
  cancel(stopId: string, reason: string) { return this.view("/api/internal/hub-stop/cancel", "POST", { stop_id: stopId, reason }) }
  commit(stopId: string, transactionId?: string) {
    return this.view("/api/internal/hub-stop/commit", "POST", { stop_id: stopId, ...(transactionId ? { transaction_id: transactionId } : {}) })
  }

  /** Con la parada `ready`: adquiere el lease de no-MCP. Un 409 con razones convergentes se repite; otro 409 vuelve a esperar. */
  async drain(stopId: string): Promise<HubStopDrain> {
    try {
      const requestedAt = this.now()
      const response = await this.deps.call("/api/internal/hub-stop/drain", { method: "POST", headers: this.headers(true), body: JSON.stringify({ stop_id: stopId }) })
      const body = await response.json().catch(() => null) as Record<string, unknown> | null
      if (response.ok) {
        const expires = body?.expires_in_ms
        const valid = typeof body?.lease === "string" && body.lease.length > 0 && Number.isSafeInteger(body.generation) && (body.generation as number) >= 0
          && typeof body.boot_id === "string" && body.boot_id.length > 0 && Number.isSafeInteger(expires) && (expires as number) > LEASE_SAFETY_MS && (expires as number) <= LEASE_TTL_MAX_MS
        if (!valid) { this.deps.log("[hub-stop] lease inválido; se cancela la parada"); return { kind: "unavailable" } }
        return { kind: "lease", lease: { lease: body!.lease as string, generation: body!.generation as number, bootId: body!.boot_id as string, deadline: requestedAt + (expires as number) - LEASE_SAFETY_MS } }
      }
      const reasons = Array.isArray(body?.reasons) ? (body.reasons as unknown[]).flatMap((entry) => text((entry as { code?: unknown } | null)?.code) ?? []) : []
      if (response.status === 409 && reasons.length) return { kind: reasons.every((code) => code === "jobs_nonresumable" || code === "mcp_inflight") ? "converging" : "refused", reasons }
      if (response.status === 409) return { kind: "refused", reasons: [] }
    } catch (error) {
      this.deps.log(`[hub-stop] drain: ${error instanceof Error ? error.message : String(error)}`)
    }
    return { kind: "unavailable" }
  }
}

export type HubStopOutcome =
  | { kind: "committed"; stopId: string; pid: number; start: string }
  | { kind: "postponed"; view: HubStopView }
  | { kind: "cancelled"; view: HubStopView | null }
  /** `uncertain`: no se sabe en qué estado quedó la parada; no se inicia enfriamiento ni se abandona el source_id. */
  | { kind: "failed"; code: string; view: HubStopView | null; uncertain?: boolean }

export interface HubStopRunDeps {
  client: HubStopClient
  core: { readonly pid: number | undefined; readonly state: string }
  /** `string`: vive con esa hora de inicio; `null`: se comprobó que no existe; `undefined`: no se pudo inspeccionar (no prueba nada). */
  startTimeOf: (pid: number) => Promise<string | null | undefined>
  log: (line: string) => void
  now?: () => number
  sleep?: (ms: number) => Promise<void>
  pollMs?: number
  exitWaitMs?: number
  /** Fallos de red seguidos que se toleran sondeando antes de rendirse. */
  maxUnreachable?: number
  /** Reintentos del commit mientras core responde que el cierre todavía no quedó programado. */
  maxCommitAttempts?: number
  /** Vueltas de sondeo con el commit sin confirmar (red o 5xx) antes de rendirse. */
  maxCommitRounds?: number
  /** Intentos de cancelar (hasta observar `cancelled`) y de tomar la identidad de core con el lease concedido. */
  maxCancelAttempts?: number
  maxIdentityFailures?: number
  /** Retiene a core mientras se tiene el lease (no se relanza solo); devuelve la función que lo libera. */
  holdCore?: () => () => void
}

export interface HubStopRunInput {
  sourceId: string
  reason: HubStopReason
  targetVersion?: string
  /** Obligatorio para actualizaciones: identifica la transacción que se admite al volver a arrancar. */
  transactionId?: string
  onView?: (view: HubStopView) => void
  /** Último paso antes del commit (con el lease ya tomado). Si lanza, la parada se cancela y no se hace commit. */
  beforeCommit?: () => Promise<void>
}

/** Una ejecución de la parada. `cancel()` y `retry()` valen mientras no haya commit; después sólo se espera la salida de core. */
export class HubStopRun {
  private readonly sleep: (ms: number) => Promise<void>
  private stopId: string | null = null
  private cancelRequested: string | null = null
  private committing = false
  private release: (() => void) | null = null
  private identity: { pid: number; start: string } | null = null
  private commitRounds = 0
  private cancelAttempts = 0
  private identityFailures = 0
  private leased = false
  private beforeCommitDone = false
  private wake: (() => void) | null = null
  readonly done: Promise<HubStopOutcome>

  get reason(): HubStopReason { return this.input.reason }

  /** Id de la parada una vez creada; `null` si el backend no llegó a devolverla. */
  get currentStopId(): string | null { return this.stopId }

  constructor(private readonly deps: HubStopRunDeps, private readonly input: HubStopRunInput) {
    this.sleep = deps.sleep ?? ((ms) => new Promise<void>((resolve) => { const timer = setTimeout(resolve, ms); this.wake = () => { clearTimeout(timer); resolve() } }))
    this.done = this.run().then((outcome) => { if (outcome.kind !== "committed") this.releaseCore(); return outcome }).catch((error): HubStopOutcome => {
      this.releaseCore()
      this.deps.log(`[hub-stop] ${error instanceof Error ? error.message : String(error)}`)
      return error instanceof CoreDidNotExit ? { kind: "failed", code: "core_did_not_exit", view: null, uncertain: true } : { kind: "failed", code: error instanceof DrainLeaseLost ? "drain_lease_lost" : "unexpected", view: null }
    })
  }

  private releaseCore(): void {
    const release = this.release
    this.release = null
    release?.()
  }

  /** Pide cancelar. Devuelve false si el commit ya empezó: desde ahí no se puede volver atrás. */
  cancel(reason = "cancelled_by_user"): boolean {
    if (this.committing) return false
    this.cancelRequested = reason
    this.wake?.()
    return true
  }

  async retry(): Promise<void> {
    if (this.stopId && !this.committing) await this.deps.client.retry(this.stopId)
    this.wake?.()
  }

  private async run(): Promise<HubStopOutcome> {
    const { client } = this.deps
    const pollMs = this.deps.pollMs ?? 2_000
    // Un cierre de la persona no espera más de unos 35 s a un core inaccesible; una actualización sigue tolerando más.
    const maxUnreachable = this.deps.maxUnreachable ?? (this.input.reason === "quit" ? 5 : 30)
    let unreachable = 0
    let last: HubStopView | null = null
    let first = await client.request(this.input.sourceId, this.input.reason, this.input.targetVersion)
    for (let attempt = 0; !first.view && attempt < 3; attempt++) { await this.sleep(pollMs); first = await client.request(this.input.sourceId, this.input.reason, this.input.targetVersion) }
    if (!first.view) return { kind: "failed", code: "stop_not_created", view: null, uncertain: true }
    this.stopId = first.view.stopId
    let current: HubStopView | null = first.view
    for (;;) {
      if (current) {
        unreachable = 0
        last = current
        this.input.onView?.(current)
        if (current.state === "postponed") return { kind: "postponed", view: current }
        if (current.state === "cancelled") return { kind: "cancelled", view: current }
        if (current.state === "resumed") return { kind: "failed", code: "stop_resumed", view: current }
      } else if (++unreachable >= maxUnreachable) {
        return { kind: "failed", code: "core_unreachable", view: last, uncertain: true }
      }
      if (this.cancelRequested) {
        // Sólo un estado `cancelled` observado confirma la cancelación; red, 5xx, 409 o un estado activo se reintentan.
        const cancelled = await client.cancel(this.stopId, this.cancelRequested)
        if (cancelled.view?.state === "cancelled") { this.input.onView?.(cancelled.view); return { kind: "cancelled", view: cancelled.view } }
        if (++this.cancelAttempts >= (this.deps.maxCancelAttempts ?? 30)) return { kind: "failed", code: "cancel_unconfirmed", view: current ?? last, uncertain: true }
      } else if (current && (current.state === "ready" || current.state === "applied" || current.error?.actions.includes("commit"))) {
        const committed = await this.finish(current)
        if (committed) return committed
      }
      await this.sleep(pollMs)
      current = (await client.status(this.stopId)).view
    }
  }

  /** Desde `ready`: lease, identidad de core y commit. Devuelve el resultado final o null para seguir sondeando. */
  private async finish(view: HubStopView): Promise<HubStopOutcome | null> {
    const { client, core } = this.deps
    const stopId = view.stopId
    // Tras el primer commit enviado no se vuelve a adquirir el lease ni a tomar la identidad de core: se repite el mismo commit.
    if (!this.committing) {
      // Con el lease concedido no se vuelve a /drain aunque falle momentáneamente la identidad de core.
      if (!this.leased && view.state !== "applied" && !view.error?.actions.includes("commit")) {
        if (this.input.reason === "update" && !this.input.transactionId) return { kind: "failed", code: "transaction_required", view }
        const drained = await client.drain(stopId)
        if (drained.kind === "converging") return null
        if (drained.kind === "lease" && !this.release) this.release = this.deps.holdCore?.() ?? null
        if (drained.kind !== "lease") { this.deps.log(`[hub-stop] drain ${drained.kind}${"reasons" in drained && drained.reasons.length ? `: ${drained.reasons.join(",")}` : ""}`); return null }
        this.leased = true
      }
      // La identidad de core se toma antes del commit: la salida se espera de ese mismo proceso (PID e inicio).
      if (!this.identity) {
        const pid = core.pid
        const start = pid ? await this.deps.startTimeOf(pid) : null
        if (!pid || !start || core.state !== "running") {
          this.deps.log("[hub-stop] core no está corriendo bajo la parada")
          // Un cierre de la persona no puede quedar esperando una identidad que no llega: tras 3 intentos se sigue (y se cancela la parada
          // con core_identity_unavailable). Una actualización sigue fail-closed: sin identidad no hay commit.
          if (++this.identityFailures < (this.deps.maxIdentityFailures ?? (this.input.reason === "quit" ? 3 : 30))) return null
          const released = await client.cancel(stopId, "core_identity_unavailable")
          return { kind: "failed", code: "core_identity_unavailable", view, uncertain: released.view?.state !== "cancelled" }
        }
        this.identity = { pid, start }
      }
      if (this.cancelRequested) return null
      if (this.input.beforeCommit && !this.beforeCommitDone) {
        try { await this.input.beforeCommit(); this.beforeCommitDone = true } catch (error) {
          this.deps.log(`[hub-stop] antes del commit: ${error instanceof Error ? error.message : String(error)}`)
          const released = await client.cancel(stopId, "before_commit_failed")
          return { kind: "failed", code: "before_commit_failed", view, uncertain: released.view?.state !== "cancelled" }
        }
      }
      // Una cancelación pedida mientras corría beforeCommit gana: todavía no se envió el primer commit.
      if (this.cancelRequested) return null
    }
    const { pid, start } = this.identity!
    // Con el primer commit enviado el servidor pudo comprometer el drenaje: sólo un 4xx explícito devuelve la posibilidad de cancelar.
    this.committing = true
    const maxAttempts = this.deps.maxCommitAttempts ?? 5
    let result = await client.commit(stopId, this.input.transactionId)
    for (let attempt = 1; !result.view && result.status !== null && result.status >= 500 && attempt < maxAttempts; attempt++) {
      await this.sleep(this.deps.pollMs ?? 2_000)
      result = await client.commit(stopId, this.input.transactionId)
    }
    if (!result.view) {
      this.deps.log(`[hub-stop] commit no aceptado (HTTP ${result.status ?? "red"})`)
      if (result.status !== null && result.status < 500) {
        this.committing = false
        this.identity = null
        return { kind: "failed", code: "commit_refused", view }
      }
      // Red o 5xx: el mismo commit se repite en la próxima vuelta (es idempotente), con un tope.
      if (++this.commitRounds >= (this.deps.maxCommitRounds ?? 30)) return { kind: "failed", code: "commit_unconfirmed", view, uncertain: true }
      return null
    }
    this.input.onView?.(result.view)
    // Salió si el supervisor ya no lo da por corriendo, si la inspección prueba que no existe (null) o si el PID ahora es otro proceso
    // (otra hora de inicio). Una inspección que no se pudo hacer (undefined) no prueba nada. El plazo es de reloj, no una suma de esperas.
    const clock = this.deps.now ?? Date.now
    const deadlineAt = clock() + (this.deps.exitWaitMs ?? CORE_EXIT_WAIT_MS)
    const exited = async (): Promise<boolean> => {
      if (core.state !== "running") return true
      const live = await this.deps.startTimeOf(pid)
      return live === null || (typeof live === "string" && live !== start)
    }
    while (!await exited()) {
      // Nunca se mata a core: si no salió solo, se informa y no se intercambia nada.
      if (clock() >= deadlineAt) throw new CoreDidNotExit()
      await this.sleep(250)
    }
    return { kind: "committed", stopId, pid, start }
  }
}

/** Lo que la consola ve de la parada: estado, plazos y a quién se espera. */
export function stopReportOf(view: HubStopView): UpdateStopReport {
  return {
    state: view.state,
    ...(view.deadlineAt ? { deadlineAt: view.deadlineAt } : {}),
    ...(view.forceAt ? { forceAt: view.forceAt } : {}),
    ...(view.graceStartedAt ? { graceStartedAt: view.graceStartedAt } : {}),
    waiting: { coordinators: view.waitingFor.coordinators.length, leadersInTurn: view.waitingFor.leadersInTurn.length, members: view.waitingFor.members.length },
    ...(view.error ? { errorCode: view.error.code, actions: view.error.actions } : {}),
  }
}

/** El backend deja la cantidad de sesiones heredadas en el detalle del error como JSON `{"count":N}`. */
function withCount(code: string, detail: string | null): UpdateReason {
  try {
    const count = (JSON.parse(detail ?? "null") as { count?: unknown } | null)?.count
    if (typeof count === "number" && Number.isSafeInteger(count) && count >= 0) return { code, count }
  } catch { /* detalle sin formato: se muestra sin cantidad */ }
  return { code }
}

/** Razones estables, con el mismo formato que las del drenaje, para el texto de «pospuesta». */
export function stopReasons(view: HubStopView): UpdateReason[] {
  const reasons: UpdateReason[] = []
  if (view.backupPending) reasons.push({ code: "backup_pending" })
  if (view.error) reasons.push(view.error.code === "legacy_gateways" ? withCount(view.error.code, view.error.detail) : { code: view.error.code })
  if (view.waitingFor.leadersInTurn.length) reasons.push({ code: "stop_waiting_leaders", count: view.waitingFor.leadersInTurn.length })
  if (view.waitingFor.coordinators.length) reasons.push({ code: "stop_waiting_coordinators", count: view.waitingFor.coordinators.length })
  if (view.waitingFor.members.length) reasons.push({ code: "stop_waiting_members", count: view.waitingFor.members.length })
  return reasons.length ? reasons : [{ code: `stop_state_${view.state}` }]
}

export type QuitPhase = { phase: "waiting" | "grace" | "forced" | "closing"; remainingMs: number | null }

/** Fase visible de un cierre de la persona: espera, gracia con cuenta regresiva, cierre forzado o cierre en curso. */
export function quitPhaseOf(view: HubStopView, now: number): QuitPhase {
  const remaining = (iso: string | null): number | null => {
    const at = iso ? Date.parse(iso) : NaN
    return Number.isFinite(at) ? Math.max(0, at - now) : null
  }
  if (view.forced) return { phase: "forced", remainingMs: 0 }
  if (view.state === "stopping_fleet" || view.state === "ready" || view.state === "applied") return { phase: "closing", remainingMs: null }
  if (view.graceStartedAt) return { phase: "grace", remainingMs: remaining(view.forceAt) }
  return { phase: "waiting", remainingMs: remaining(view.deadlineAt) }
}

/** mm:ss para la cuenta regresiva; sin dato, un guion. */
export function formatCountdown(ms: number | null): string {
  if (ms === null) return "--:--"
  const total = Math.ceil(ms / 1000)
  return `${String(Math.floor(total / 60)).padStart(2, "0")}:${String(total % 60).padStart(2, "0")}`
}

/** Un estado del que la parada ya no sale sola: se puede dar por resuelta. */
export function isTerminalStop(view: HubStopView | null | undefined): boolean {
  return Boolean(view && ["applied", "resumed", "postponed", "cancelled"].includes(view.state))
}

export interface QuitReconcileDeps {
  client: HubStopClient
  intent: { source_id: string; stop_id?: string }
  coreRunning: () => boolean
  clearIntent: () => void
  log: (line: string) => void
  attempts?: number
  sleep?: (ms: number) => Promise<void>
}

/**
 * Cierra una parada de cierre que quedó de una vida anterior de la app: se cancela, y la intención sólo se borra al observar un
 * estado terminal (un 409 del cancel es ambiguo) o al comprobar que el backend ya no tiene esa parada activa. Si sigue activa o
 * el estado es incierto, se conserva y se reintenta.
 */
export async function reconcileQuitStop(deps: QuitReconcileDeps): Promise<"cleared" | "kept"> {
  const sleep = deps.sleep ?? ((ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms)))
  for (let attempt = 0; attempt < (deps.attempts ?? 10); attempt++) {
    if (deps.coreRunning()) {
      const known = await deps.client.status(deps.intent.stop_id)
      const view = known.view
      // 200 sin parada, o una parada ajena: la de este cierre ya no existe.
      // Sólo la ausencia explícita (404, o JSON null) o una parada ajena permiten borrar; una respuesta 200 que no se puede interpretar se conserva.
      if (known.status === 404 || known.body === "null" || (view && (view.reason !== "quit" || view.sourceId !== deps.intent.source_id))) { deps.clearIntent(); return "cleared" }
      if (view && isTerminalStop(view)) { deps.clearIntent(); return "cleared" }
      if (view) {
        const cancelled = await deps.client.cancel(view.stopId, "desktop_restarted")
        if (isTerminalStop(cancelled.view) || isTerminalStop((await deps.client.status(view.stopId)).view)) {
          deps.clearIntent()
          deps.log("[quit] se canceló la parada de un cierre anterior")
          return "cleared"
        }
      }
    }
    await sleep(3_000)
  }
  deps.log("[quit] la parada de un cierre anterior sigue sin resolverse; la intención se conserva")
  return "kept"
}

export interface QuitFlowDeps {
  /** Parada de update en curso, si la hay: se cancela antes de pedir la del cierre. */
  activeUpdate: HubStopRun | null
  /** Crea y arranca la parada del cierre (guarda la intención y engancha la vista). */
  startQuit: () => HubStopRun
  /** Señal del sistema (fin de sesión, SIGTERM, SIGINT): no se espera a nadie. */
  forced: () => boolean
  client: HubStopClient
  clearIntent: () => void
  log: (line: string) => void
  capMs?: number
  forcedPollMs?: number
  /** Para que el llamador (tray) sepa qué parada de cierre está en curso. */
  onRun?: (run: HubStopRun | null) => void
}

/**
 * Espera de un cierre de la persona. Toda espera respeta una señal del sistema (se cancela con `system_signal` y se sigue con un
 * tope corto). Si la parada termina sin commit, se intenta cancelarla en el backend y la intención sólo se borra si se confirmó.
 */
export async function runQuitFlow(deps: QuitFlowDeps): Promise<"proceed" | "cancelled"> {
  const cap = deps.capMs ?? 3_000
  let watcher: ReturnType<typeof setInterval> | undefined
  const system = new Promise<"system">((resolve) => { watcher = setInterval(() => { if (deps.forced()) resolve("system") }, deps.forcedPollMs ?? 250) })
  const timer = <T>(value: T): Promise<T> => new Promise<T>((resolve) => { setTimeout(() => resolve(value), cap).unref() })
  const cancelForSignal = async (run: HubStopRun): Promise<"proceed"> => {
    deps.log("[quit] señal del sistema: se cancela la parada coordinada (system_signal) y se cierra sin esperar a los líderes")
    run.cancel("system_signal")
    await Promise.race([run.done, timer(null)])
    return "proceed"
  }
  try {
    if (deps.activeUpdate) {
      deps.activeUpdate.cancel("superseded_by_quit")
      if (await Promise.race([deps.activeUpdate.done, system]) === "system") return await cancelForSignal(deps.activeUpdate)
    }
    // A system shutdown or local installer can signal us before a user quit exists.
    // Starting a new stop here can leave a drain behind when the process is replaced.
    if (deps.forced()) return "proceed"
    const run = deps.startQuit()
    deps.onRun?.(run)
    const result = await Promise.race([run.done, system])
    if (result === "system") {
      const proceed = await cancelForSignal(run)
      deps.clearIntent()
      return proceed
    }
    if (result.kind === "cancelled") { deps.clearIntent(); return "cancelled" }
    if (result.kind === "committed") return "proceed"
    deps.log(`[quit] la parada coordinada terminó ${result.kind}${result.kind === "failed" ? ` (${result.code})` : ""}; se cierra igual`)
    const stopId = (result.kind === "failed" ? result.view?.stopId : null) ?? run.currentStopId
    // El 409 del cancel es ambiguo (la parada ya es terminal, o la reapertura no se confirmó y sigue activa): sólo un estado terminal
    // observado, en la vista del cancel o en un status posterior, permite borrar la intención.
    let settled = false
    if (stopId) {
      const outcome = await Promise.race([deps.client.cancel(stopId, "desktop_quit_failed"), timer(null)])
      settled = isTerminalStop(outcome?.view)
      if (!settled) settled = isTerminalStop((await Promise.race([deps.client.status(stopId), timer(null)]))?.view)
    }
    if (settled) deps.clearIntent()
    else deps.log("[quit] no se confirmó la cancelación de la parada; se reintenta al próximo arranque")
    return "proceed"
  } finally {
    clearInterval(watcher)
    deps.onRun?.(null)
  }
}

/** La parada de un cierre nunca puede dejar la app sin poder cerrarse: si lanza, se registra y el cierre sigue como si no hubiera nada que esperar. */
export async function guardedQuitStop(run: () => Promise<"proceed" | "cancelled">, log: (line: string) => void): Promise<"proceed" | "cancelled"> {
  try { return await run() } catch (error) {
    log(`[quit] quit_stop_failed: ${error instanceof Error ? error.message : String(error)}; se cierra sin esperar la parada`)
    return "proceed"
  }
}
