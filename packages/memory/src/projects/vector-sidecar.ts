import { spawn, type ChildProcessByStdio } from "node:child_process"
import { existsSync } from "node:fs"
import { fileURLToPath } from "node:url"
import type { Readable, Writable } from "node:stream"

type Child = ChildProcessByStdio<Writable, Readable, null>
type Payload = { width: number; scales: Float32Array; values: Int8Array }
const packaged = import.meta.url.match(/^(.*\/Resources)\/app\/(?:packages|node_modules\/@agenthub)\/memory\/dist\/projects\/vector-sidecar\.js$/)
const binary = process.platform === "darwin" && process.arch === "arm64" && packaged
  ? fileURLToPath(new URL(packaged[1] + "/bin/agenthub-vectors")) : ""
const bytes = (view: ArrayBufferView) => Buffer.from(view.buffer, view.byteOffset, view.byteLength)

// Only dense u32 slots cross the pipe. SQLite IDs and all visibility decisions stay on the read snapshot.
export class VectorSidecar {
  private child?: Child | undefined
  private loaded = new Map<number, Payload>()
  private failures = 0
  private retryAt = 0
  private idle?: NodeJS.Timeout
  private pending?: ((error: Error) => void) | undefined
  private queue = Promise.resolve()

  constructor(private readonly path = binary) {}

  score(tag: number, index: Payload, query: Int8Array, slots: Uint32Array) {
    const next = this.queue.then(() => this.request(tag, index, query, slots))
    this.queue = next.then(() => undefined, () => undefined)
    return next
  }

  close() {
    clearTimeout(this.idle)
    const child = this.child
    this.child = undefined
    this.loaded.clear()
    this.pending?.(new Error("vector_sidecar_closed"))
    child?.stdin.end()
    child?.kill()
  }

  private async request(tag: number, index: Payload, query: Int8Array, slots: Uint32Array) {
    if (Date.now() < this.retryAt || !existsSync(this.path)) return
    clearTimeout(this.idle)
    try {
      if (!this.child) {
        const worker = spawn(this.path, [], { stdio: ["pipe", "pipe", "ignore"], env: {}, windowsHide: true })
        this.child = worker
        const fail = () => { if (worker === this.child) this.close() }
        worker.once("error", fail)
        worker.once("exit", fail)
        worker.stdin.on("error", fail)
        worker.stdout.on("error", fail)
      }
      const child = this.child
      const upload = this.loaded.get(tag) !== index
      if (upload && !index.values.length) {
        this.idle = setTimeout(() => this.close(), 90_000).unref()
        return
      }
      const header = Buffer.alloc(13)
      header[0] = tag
      header.writeUInt32LE(index.width, 1)
      header.writeUInt32LE(upload ? index.scales.length : 0, 5)
      header.writeUInt32LE(slots.length, 9)
      const scores = new Float32Array(slots.length)
      await new Promise<void>((resolve, reject) => {
        let offset = 0
        const timer = setTimeout(() => finish(new Error("vector_sidecar_timeout")), upload ? 30_000 : 3000)
        const finish = (error?: Error) => {
          clearTimeout(timer)
          this.pending = undefined
          child.stdout.off("data", consume)
          if (error) reject(error)
          else resolve()
        }
        const consume = (chunk: Buffer) => {
          if (offset + chunk.length > scores.byteLength) return finish(new Error("vector_sidecar_size"))
          bytes(scores).set(chunk, offset)
          offset += chunk.length
          if (offset === scores.byteLength) finish()
        }
        this.pending = finish
        child.stdout.on("data", consume)
        child.stdin.write(header)
        if (upload) {
          child.stdin.write(bytes(index.values))
          child.stdin.write(bytes(index.scales))
        }
        child.stdin.write(bytes(query))
        child.stdin.write(bytes(slots))
      })
      if (this.child !== child || !scores.every(Number.isFinite)) throw new Error("vector_sidecar_invalid")
      this.loaded.set(tag, index)
      index.values = new Int8Array()
      this.failures = 0
      this.idle = setTimeout(() => this.close(), 90_000).unref()
      return scores
    } catch {
      this.close()
      this.retryAt = Date.now() + Math.min(60_000, 1000 * 2 ** this.failures++)
      return
    }
  }
}

const accelerators = new WeakMap<object, VectorSidecar>()

export function accelerator(db: object) {
  let worker = accelerators.get(db)
  if (!worker) {
    worker = new VectorSidecar()
    accelerators.set(db, worker)
  }
  return worker
}

export function closeAccelerator(db: object) {
  accelerators.get(db)?.close()
  accelerators.delete(db)
}
