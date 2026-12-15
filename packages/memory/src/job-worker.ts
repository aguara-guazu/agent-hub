import type { MemoryService } from "./service.js"
import { migrateLegacyMemory, migrationDue, needsMigration, verifyPublishedMigrationIfPending } from "./legacy-postgres.js"

/** Job execution shares the core's MemoryService and its single SQLite writer. */
const MAX_PARALLEL_JOBS = 10
const RECOVERY_MS = 10 * 60_000
const MIN_WAIT_MS = 1_000
const SHARING_JOB_KINDS = new Set(["process", "describe_source", "tidy_memory", "dedupe_people", "sync", "gmail", "google_document", "google_repair", "media", "recording"])

export interface MemoryJobLoopStatus {
  state: "starting" | "idle" | "running" | "stopped"
  running_jobs: number
  generation: number
  next_wake_at: string | null
  last_schedule_at: string | null
  last_claim_at: string | null
  last_error: string | null
}

export class MemoryJobLoop {
  private readonly controller = new AbortController()
  private readonly running = new Set<Promise<void>>()
  private started = false
  private stopped = false
  private finished: Promise<void> = Promise.resolve()
  private generation = 0
  private observedGeneration = 0
  private wake: (() => void) | undefined
  private nextScheduleAt = 0
  private nextLeaseAt: number | null = null
  private nextWakeAt: number | null = null
  private lastScheduleAt: number | null = null
  private lastClaimAt: number | null = null
  private lastError: string | null = null

  constructor(private readonly service: MemoryService, private readonly directory: string) {}

  start() {
    if (this.started) return
    this.started = true
    this.finished = this.loop()
  }

  /** Every committed change advances the generation; a waiter installed before or after the kick rechecks it. */
  kick() {
    this.generation++
    this.wake?.()
  }

  status(): MemoryJobLoopStatus {
    return {
      state: this.stopped ? "stopped" : !this.started ? "starting" : this.running.size ? "running" : "idle",
      running_jobs: this.running.size,
      generation: this.generation,
      next_wake_at: this.nextWakeAt === null ? null : new Date(this.nextWakeAt).toISOString(),
      last_schedule_at: this.lastScheduleAt === null ? null : new Date(this.lastScheduleAt).toISOString(),
      last_claim_at: this.lastClaimAt === null ? null : new Date(this.lastClaimAt).toISOString(),
      last_error: this.lastError,
    }
  }

  async stop() {
    if (this.stopped) return this.finished
    this.stopped = true
    this.controller.abort()
    this.wake?.()
    return this.finished
  }

  private wait(ms: number, expectedGeneration = this.generation, interruptible = true): Promise<void> {
    const signal = this.controller.signal
    if (signal.aborted) return Promise.resolve()
    return new Promise(resolve => {
      let settled = false
      const done = () => {
        if (settled) return
        settled = true
        clearTimeout(timer)
        signal.removeEventListener("abort", done)
        if (this.wake === done) this.wake = undefined
        this.nextWakeAt = null
        resolve()
      }
      const timer = setTimeout(done, Math.max(0, ms))
      timer.unref?.()
      signal.addEventListener("abort", done, { once: true })
      if (interruptible) this.wake = done
      this.nextWakeAt = Date.now() + Math.max(0, ms)
      if (signal.aborted || (interruptible && expectedGeneration !== this.generation)) done()
    })
  }

  private async loop() {
    const signal = this.controller.signal
    while (!signal.aborted) {
      try {
        // A pending publication is verified before any PostgreSQL decision, and
        // a missing destination is never reimported over.
        await verifyPublishedMigrationIfPending(this.directory)
        // The legacy import runs before MemoryService can open its database; HTTP reports the same migration state.
        if (needsMigration(this.directory, this.service.vault)) {
          if (migrationDue(this.directory)) await migrateLegacyMemory(this.directory, this.service.vault, signal)
          else await this.wait(2_000, this.observedGeneration, false)
          continue
        }
        const { runner } = await this.service.get()
        const now = Date.now()
        const leaseDue = this.nextLeaseAt !== null && now >= this.nextLeaseAt
        if (this.observedGeneration !== this.generation || now >= this.nextScheduleAt || leaseDue) {
          this.observedGeneration = this.generation
          this.nextLeaseAt = null
          const next = await runner.schedule()
          this.lastScheduleAt = Date.now()
          const recovered = this.lastError !== null
          this.lastError = null
          if (recovered) this.service.notifyRevision()
          this.nextScheduleAt = next === null ? now + RECOVERY_MS : Math.min(next, now + RECOVERY_MS)
        }
        while (!signal.aborted && this.running.size < MAX_PARALLEL_JOBS) {
          const job = await runner.claim()
          if (signal.aborted) {
            if (job) await runner.requeueClaimed(job)
            break
          }
          if (!job) break
          this.lastClaimAt = Date.now()
          const task: Promise<void> = runner.run(job, signal).then(() => undefined, () => undefined).finally(() => {
            this.running.delete(task)
            // A finished job may have created sources, entities or connector cursors that need discovery.
            this.kick()
            this.service.notifyRevision()
            if (SHARING_JOB_KINDS.has(String(job.kind)) && !job.payload?.index_only) this.service.markSharingDirty()
          })
          this.running.add(task)
        }
        if (signal.aborted) break
        // Changes committed during scheduling or claiming are handled before installing a new wait.
        if (this.observedGeneration !== this.generation) continue
        const current = Date.now()
        const untilSchedule = Math.max(0, this.nextScheduleAt - current)
        const [nextJob, nextLease] = await Promise.all([runner.nextJobAt(), runner.nextLeaseAt()])
        this.nextLeaseAt = nextLease
        // A past job that was not claimed is blocked by a running job; its lease or completion wakes us.
        const untilJob = nextJob === null ? Number.POSITIVE_INFINITY : Math.max(0, nextJob - current)
        const untilLease = nextLease === null ? Number.POSITIVE_INFINITY : Math.max(0, nextLease - current)
        const wait = untilLease === 0 ? 0 : Math.max(MIN_WAIT_MS, Math.min(untilSchedule, untilJob, untilLease, RECOVERY_MS))
        await this.wait(wait, this.observedGeneration)
      } catch (error) {
        const message = error instanceof Error ? error.message : "No se pudo ejecutar el bucle de trabajos"
        if (this.lastError !== message) {
          this.lastError = message
          this.service.notifyRevision()
        }
        if (!signal.aborted) await this.wait(10_000, this.observedGeneration, false)
      }
    }
    await Promise.allSettled(this.running)
  }
}