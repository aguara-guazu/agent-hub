import { EventEmitter } from 'node:events'
import { spawn as nodeSpawn } from 'node:child_process'
import { setTimeout as delay } from 'node:timers/promises'
import { killTree } from '@agenthub/gateway/platform'

/**
 * Supervisor del core HTTP local.
 *
 * El proceso principal de Electron inicia el core en loopback y lo mantiene
 * vivo mientras la app esté corriendo. Al salir explícitamente (Quit) el
 * supervisor detiene el core de forma ordenada (SIGTERM y, si no responde,
 * SIGKILL; en Windows, EOF en stdin y, si no responde, taskkill del árbol). Cerrar la
 * ventana NO detiene el core: eso lo decide el main.
 *
 * El módulo no importa Electron para poder probarse con Node puro; la función
 * de spawn es inyectable.
 */

export type SupervisorState = 'stopped' | 'starting' | 'running' | 'restarting' | 'stopping' | 'failed'

export interface SpawnedProcess {
  readonly pid: number | undefined
  /** Línea de vida: el hijo se apaga de forma ordenada al ver EOF. */
  readonly stdin?: NodeJS.WritableStream | null
  /** Salidas del hijo; el supervisor las emite como eventos `log` línea por línea. */
  readonly stdout?: NodeJS.ReadableStream | null
  readonly stderr?: NodeJS.ReadableStream | null
  kill(signal?: NodeJS.Signals): boolean
  once(event: 'exit', listener: (code: number | null, signal: NodeJS.Signals | null) => void): void
  once(event: 'error', listener: (err: Error) => void): void
}

export type SpawnFn = (command: string, args: readonly string[], env: NodeJS.ProcessEnv) => SpawnedProcess

export interface SupervisorOptions {
  /** Ejecutable Node que corre el entrypoint del core. */
  command: string
  /** Argumentos: normalmente [entrypointDelCore, ...]. */
  args: readonly string[]
  /** Variables de entorno adicionales (p. ej. AGENTHUB_* y el puerto de loopback). */
  env?: NodeJS.ProcessEnv
  /** Máximo de reinicios automáticos ante caídas inesperadas. */
  maxRestarts?: number
  /** Ventana en ms para contabilizar reinicios; fuera de ella el contador se reinicia. */
  restartWindowMs?: number
  /** Backoff base entre reinicios. */
  restartBackoffMs?: number
  /** Tiempo de gracia antes del SIGKILL al detener. */
  stopGraceMs?: number
  /** Inyectable para pruebas. */
  spawnFn?: SpawnFn
  /** Inyectable para pruebas: espera ms. */
  sleepFn?: (ms: number) => Promise<void>
}

interface SupervisorEvents {
  state: (state: SupervisorState) => void
  exit: (code: number | null, signal: NodeJS.Signals | null) => void
  log: (line: string) => void
  error: (err: Error) => void
}

const defaultSpawn: SpawnFn = (command, args, env) => {
  // stdin queda abierto como línea de vida: si este proceso muere sin poder detener al
  // hijo (Forzar salida, SIGKILL), el hijo ve el EOF y se apaga solo. Sin esto quedaban
  // core y daemon huérfanos ocupando el puerto, y el siguiente arranque fallaba.
  const child = nodeSpawn(command, [...args], {
    env: { ...env, AGENTHUB_STDIN_LIFELINE: '1' },
    stdio: ['pipe', 'pipe', 'pipe'],
    windowsHide: true,
  })
  return child as unknown as SpawnedProcess
}

export class CoreSupervisor extends EventEmitter {
  private proc: SpawnedProcess | null = null
  private stateValue: SupervisorState = 'stopped'
  private restarts = 0
  private windowStart = 0
  private stopping = false
  private stopPromise: Promise<void> | null = null
  private holds = 0
  private restartPending = false
  private readonly opts: {
    command: string
    args: readonly string[]
    env: NodeJS.ProcessEnv | undefined
    maxRestarts: number
    restartWindowMs: number
    restartBackoffMs: number
    stopGraceMs: number
    spawnFn: SpawnFn
    sleepFn: (ms: number) => Promise<void>
  }

  constructor(options: SupervisorOptions) {
    super()
    this.opts = {
      command: options.command,
      args: options.args,
      env: options.env,
      maxRestarts: options.maxRestarts ?? 5,
      restartWindowMs: options.restartWindowMs ?? 60_000,
      restartBackoffMs: options.restartBackoffMs ?? 500,
      stopGraceMs: options.stopGraceMs ?? 5_000,
      spawnFn: options.spawnFn ?? defaultSpawn,
      sleepFn: options.sleepFn ?? ((ms) => delay(ms)),
    }
  }

  override on<E extends keyof SupervisorEvents>(event: E, listener: SupervisorEvents[E]): this {
    return super.on(event, listener)
  }

  override emit<E extends keyof SupervisorEvents>(event: E, ...args: Parameters<SupervisorEvents[E]>): boolean {
    return super.emit(event, ...args)
  }

  get state(): SupervisorState {
    return this.stateValue
  }

  get pid(): number | undefined {
    return this.proc?.pid
  }

  private setState(next: SupervisorState): void {
    if (this.stateValue === next) return
    this.stateValue = next
    this.emit('state', next)
  }

  /** Arranca el core si no está corriendo. */
  start(): void {
    if (this.proc || this.stateValue === "starting" || this.stopPromise) return
    this.stopping = false
    this.windowStart = Date.now()
    this.restarts = 0
    this.spawnOnce()
  }

  private spawnOnce(): void {
    this.setState(this.restarts > 0 ? 'restarting' : 'starting')
    let child: SpawnedProcess
    try {
      child = this.opts.spawnFn(this.opts.command, this.opts.args, { ...process.env, ...this.opts.env })
    } catch (err) {
      this.setState('failed')
      this.emit('error', err instanceof Error ? err : new Error(String(err)))
      return
    }
    this.proc = child
    this.setState('running')
    // Leer siempre las dos salidas: un pipe sin lector se llena y bloquea al hijo.
    for (const stream of [child.stdout, child.stderr]) if (stream) this.emitLines(stream)

    child.once('error', (err) => {
      // ENOENT/EACCES during spawn emits error and close, but no exit. Do not leave a phantom running core.
      if (child.pid === undefined && this.proc === child) {
        this.proc = null
        this.setState(this.stopping ? 'stopped' : 'failed')
      }
      this.emit('error', err)
    })
    child.once('exit', (code, signal) => {
      this.proc = null
      this.emit('exit', code, signal)
      if (this.stopping) {
        this.setState('stopped')
        return
      }
      void this.handleUnexpectedExit()
    })
  }

  private emitLines(stream: NodeJS.ReadableStream): void {
    let rest = ''
    stream.setEncoding('utf8')
    stream.on('data', (chunk: string) => {
      const lines = (rest + chunk).split(/\r?\n/)
      rest = lines.pop() ?? ''
      if (rest.length > 64_000) { lines.push(rest); rest = '' }
      for (const line of lines) if (line.trim()) this.emit('log', line)
    })
    stream.on('end', () => {
      if (rest.trim()) this.emit('log', rest)
      rest = ''
    })
  }

  /**
   * Mientras haya una retención, una caída inesperada no reinicia el proceso por su cuenta: quien la pidió (un lease de
   * actualización) lo trata como perdido y la libera, y recién entonces se reinicia. Devuelve la función que libera.
   */
  hold(): () => void {
    this.holds++
    let released = false
    return () => {
      if (released) return
      released = true
      this.holds--
      if (this.holds === 0 && this.restartPending) {
        this.restartPending = false
        if (!this.stopping) void this.handleUnexpectedExit()
      }
    }
  }

  private async handleUnexpectedExit(): Promise<void> {
    if (this.holds > 0) {
      this.restartPending = true
      this.setState('restarting')
      this.emit('log', '[supervisor] el proceso terminó con una retención activa; no se reinicia hasta liberarla')
      return
    }
    const now = Date.now()
    if (now - this.windowStart > this.opts.restartWindowMs) {
      this.windowStart = now
      this.restarts = 0
    }
    this.restarts += 1
    if (this.restarts > this.opts.maxRestarts) {
      this.setState('failed')
      this.emit('error', new Error(`core excedió ${this.opts.maxRestarts} reinicios en la ventana`))
      return
    }
    const backoff = this.opts.restartBackoffMs * this.restarts
    this.setState('restarting')
    await this.opts.sleepFn(backoff)
    if (this.stopping) {
      this.setState('stopped')
      return
    }
    this.spawnOnce()
  }

  /**
   * Detiene el core de forma ordenada: SIGTERM y, si no responde, SIGKILL. En Windows
   * `kill()` es TerminateProcess con cualquier señal y ningún manejador corre, así que el
   * pedido ordenado es cerrar stdin; si no responde, se mata el árbol (core y worker de
   * memoria) mientras la raíz todavía existe.
   */
  async stop(graceMs = this.opts.stopGraceMs): Promise<void> {
    if (this.stopPromise) return this.stopPromise
    const run = this.stopProcess(graceMs)
    this.stopPromise = run
    try { await run } finally { if (this.stopPromise === run) this.stopPromise = null }
  }

  private async stopProcess(graceMs: number): Promise<void> {
    const child = this.proc
    this.stopping = true
    if (!child) {
      this.setState('stopped')
      return
    }
    this.setState('stopping')
    const exited = new Promise<void>((resolve) => {
      child.once('exit', () => resolve())
    })
    const windows = process.platform === 'win32'
    if (windows && child.stdin) child.stdin.end()
    else child.kill('SIGTERM')
    const timeout = this.opts.sleepFn(graceMs).then(() => "timeout" as const)
    const result = await Promise.race([exited.then(() => "exited" as const), timeout])
    if (result === "timeout" && this.proc) {
      if (windows && this.proc.pid) killTree(this.proc.pid, 'SIGKILL')
      else this.proc.kill('SIGKILL')
      await Promise.race([exited, this.opts.sleepFn(graceMs)])
    }
    this.proc = null
    this.setState('stopped')
  }
}
