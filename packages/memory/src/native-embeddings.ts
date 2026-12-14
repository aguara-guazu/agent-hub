import { fork, type ChildProcess } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import { mkdirSync, readFileSync, writeFileSync, statSync, rmSync } from 'node:fs'
import { join } from 'node:path'
import { renameRetrySync } from '@agenthub/gateway/platform'
import { isSpeechProfile, modelProfile, type InferenceProfile, type MediaEmbedding, type SpeechResult } from './transcriptions/media-models.js'
import { MemoryError } from './contracts.js'

export class NativeEmbeddings {
  private worker: ChildProcess | undefined
  private idle?: NodeJS.Timeout
  private pending: { resolve: (value: any) => void; reject: (error: Error) => void; timer: NodeJS.Timeout } | undefined
  private queue: Promise<unknown> = Promise.resolve()
  private installing = false
  private installCancelled = false
  private loaded = false
  private closed = false
  private stalled: NodeJS.Timeout | undefined
  private error: string | undefined
  private progress: { file?: string; loaded?: number; total?: number; percent?: number } = {}
  readonly cache: string
  private readonly marker: string
  constructor(directory: string, readonly profile: InferenceProfile = 'text') {
    this.cache = join(directory, 'memory', 'models', modelProfile(profile).id)
    this.marker = join(this.cache, profile === 'text' ? 'ready.json' : `ready-${profile}.json`)
  }
  installed() {
    try {
      const marker = JSON.parse(readFileSync(this.marker, 'utf8'))
      const model = modelProfile(this.profile)
      return marker.revision === model.revision && model.files.every(file => statSync(join(this.cache, model.repository, model.revision, file)).size > 0)
    } catch { return false }
  }
  status() { return { model: modelProfile(this.profile).id, state: this.installing ? 'downloading' : this.installed() ? 'ready' : this.error ? 'error' : 'missing',
    loaded: this.loaded, active_requests: this.requests, idle_ms: NATIVE_EMBEDDING_IDLE_MS,
    ...this.progress, error: this.error } }
  install() {
    if (this.closed) throw new MemoryError(503, 'El motor de embeddings está cerrado')
    if (this.installing || this.installed()) return this.status()
    this.installing = true; this.installCancelled = false; this.error = undefined; this.progress = {}
    void this.exclusive(async () => {
      try {
        if (this.installCancelled) throw new Error('Descarga cancelada. Podés reintentar.')
        await this.start(true)
        mkdirSync(this.cache, { recursive: true })
        writeFileSync(`${this.marker}.tmp`, JSON.stringify({ revision: modelProfile(this.profile).revision }))
        try { renameRetrySync(`${this.marker}.tmp`, this.marker) } catch (error) { rmSync(`${this.marker}.tmp`, { force: true }); throw error }
      } catch (error) { this.error = error instanceof Error ? error.message : 'Falló la descarga del modelo' }
      finally { this.installing = false; await this.stop() }
    }).catch(error => { this.installing = false; this.error = error instanceof Error ? error.message : 'Falló la descarga del modelo' })
    return this.status()
  }
  async cancelInstall() { if (this.installing) { this.installCancelled = true; this.error = 'Descarga cancelada. Podés reintentar.'; await this.stop(new Error(this.error)); await this.queue }; return this.status() }
  private exclusive<T>(action: () => Promise<T>): Promise<T> {
    const next = this.queue.then(() => { if (this.closed) throw new MemoryError(503, 'El motor de embeddings está cerrado'); return action() })
    this.queue = next.catch(() => undefined)
    return next
  }
  private wait(timeout: number): Promise<any> {
    return new Promise((resolve, reject) => {
      this.pending = { resolve, reject, timer: setTimeout(() => { void this.stop(new Error('EmbeddingGemma 2 no respondió a tiempo. Reintentá desde Ajustes.')) }, timeout) }
    })
  }
  private async start(install = false) {
    if (this.loaded) return
    const ready = this.wait(install ? 60 * 60_000 : 180_000)
    try {
      const touch = () => {
        clearTimeout(this.stalled)
        if (install) this.stalled = setTimeout(() => { void this.stop(new Error('La descarga no avanzó durante 90 segundos. Revisá la conexión y reintentá.')) }, 90_000)
      }
      touch()
      this.worker = fork(fileURLToPath(new URL('./embedding-worker.js', import.meta.url)), [], {
        env: { ...process.env, ELECTRON_RUN_AS_NODE: '1', AGENTHUB_EMBEDDING_WORKER_DATA: JSON.stringify({ cache: this.cache, install, profile: this.profile }) },
        execArgv: ['--max-old-space-size=192'],
        stdio: ['ignore', 'ignore', 'ignore', 'ipc'],
      })
      this.worker.on('message', (message: any) => {
        if (message.type === 'progress') {
          touch()
          const p = message.progress
          if (p.file) this.progress = { file: p.file, loaded: p.loaded, total: p.total, percent: p.progress }
          return
        }
        if (message.type === 'validating') { clearTimeout(this.stalled); this.progress = { file: 'Comprobando el módulo local…' }; return }
        if (message.type === 'error') { void this.stop(new Error(message.error)); return }
        if (message.type === 'ready') { this.loaded = true; clearTimeout(this.stalled) }
        if (this.pending) { clearTimeout(this.pending.timer); this.pending.resolve(message.result ?? message.vectors); this.pending = undefined }
      })
      this.worker.on('error', error => { void this.stop(error) })
      this.worker.on('exit', code => { if (this.pending) void this.stop(new Error(`El motor de embeddings se cerró (${code})`)) })
    } catch (error) { await this.stop(error as Error) }
    await ready
  }
  /** Requests waiting for or running on this engine. */
  get load() { return this.requests }
  private requests = 0
  private async request(payload: object, signal?: AbortSignal): Promise<any> {
    this.requests++
    try { return await this.serialRequest(payload, signal) } finally { this.requests-- }
  }
  private serialRequest(payload: object, signal?: AbortSignal): Promise<any> {
    return this.exclusive(async () => {
      signal?.throwIfAborted()
      if (!this.installed()) throw new MemoryError(409, 'Descargá el módulo local desde Memoria → Fuentes y ajustes')
      clearTimeout(this.idle)
      const abort = () => { void this.stop(new Error('Generación de embeddings cancelada')) }
      signal?.addEventListener('abort', abort, { once: true })
      try {
        try { await this.start() } catch (error) {
          if (!signal?.aborted) { rmSync(this.marker, { force: true }); this.error = error instanceof Error ? error.message : 'No se pudo cargar el módulo. Reintentá su descarga.' }
          throw error
        }
        signal?.throwIfAborted()
        const result = this.wait(isSpeechProfile(this.profile) ? 10 * 60_000 : 180_000)
        this.worker!.send(payload)
        return await result
      } finally {
        signal?.removeEventListener('abort', abort)
        this.idle = setTimeout(() => { void this.stop() }, NATIVE_EMBEDDING_IDLE_MS)
        this.idle.unref()
      }
    })
  }
  async embed(texts: string[], query: boolean, signal?: AbortSignal): Promise<number[][]> {
    const vectors = await this.request({ texts, query }, signal) as number[][]
    if (vectors.length !== texts.length || vectors.some(v => v.length !== 768 || !v.every(Number.isFinite))) throw new Error('EmbeddingGemma 2 devolvió vectores inválidos')
    return vectors
  }
  async embedMedia(media: MediaEmbedding, signal: AbortSignal): Promise<number[]> {
    const vectors = await this.request({ media }, signal) as number[][]
    const vector = vectors[0]
    if (vectors.length !== 1 || !vector || vector.length !== 768 || !vector.every(Number.isFinite)) throw new Error('Embedding multimedia inválido')
    return vector
  }
  transcribe(audio: Float32Array, signal: AbortSignal, language = 'es'): Promise<SpeechResult> { return this.request({ audio, language }, signal) }
  async unload() { await this.queue; await this.stop() }
  private async stop(error = new Error('El motor de embeddings se cerró')) {
    clearTimeout(this.idle)
    clearTimeout(this.stalled)
    const worker = this.worker, graceful = this.loaded && !this.pending; this.worker = undefined; this.loaded = false
    if (this.pending) { clearTimeout(this.pending.timer); this.pending.reject(error); this.pending = undefined }
    if (worker) {
      worker.removeAllListeners()
      // Release ONNX sessions before terminating an idle worker. Forced cancellation stays immediate.
      if (graceful) await new Promise<void>(resolve => {
        const finish = () => { clearTimeout(timer); resolve() }
        const timer = setTimeout(finish, 5000)
        worker.once('error', finish); worker.once('exit', finish)
        worker.on('message', (message: any) => { if (message.type === 'stopped') finish() })
        try { worker.send({ shutdown: true }) } catch { finish() }
      })
      worker.removeAllListeners(); worker.kill()
    }
  }
  async close() { this.closed = true; await this.stop(); await this.queue }
}

/** Un único motor de embeddings carga el modelo bajo demanda y lo descarga tras inactividad. */
export const NATIVE_EMBEDDING_ENGINES = 1
export const NATIVE_EMBEDDING_IDLE_MS = 30_000
export type TextEmbeddings = Pick<NativeEmbeddings, 'embed'>

/** Text embeddings spread over several engines that share one model cache; installation and status go through the first engine. */
export class NativeEmbeddingPool {
  private readonly engines: NativeEmbeddings[]
  constructor(directory: string, size = NATIVE_EMBEDDING_ENGINES) {
    this.engines = Array.from({ length: Math.max(1, size) }, () => new NativeEmbeddings(directory))
  }
  private get primary() { return this.engines[0]! }
  installed() { return this.primary.installed() }
  status() { return this.primary.status() }
  install() { return this.primary.install() }
  cancelInstall() { return this.primary.cancelInstall() }
  embed(texts: string[], query: boolean, signal?: AbortSignal): Promise<number[][]> {
    return this.engines.reduce((best, engine) => engine.load < best.load ? engine : best).embed(texts, query, signal)
  }
  async unload() { await Promise.all(this.engines.map(engine => engine.unload())) }
  async close() { await Promise.all(this.engines.map(engine => engine.close())) }
}
