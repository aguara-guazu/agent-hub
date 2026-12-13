import type { MemoryService } from './service.js'
import { migrateLegacyMemory, migrationDue, needsMigration } from './legacy-postgres.js'

/** Job execution shares the core's MemoryService and its single SQLite writer. */
const MAX_PARALLEL_JOBS = 10
const FULL_RECONCILE_MS = 10 * 60_000
const MIN_WAIT_MS = 1_000
const SHARING_JOB_KINDS = new Set(['process', 'describe_source', 'tidy_memory', 'dedupe_people', 'sync', 'gmail', 'google_document', 'google_repair', 'media', 'recording'])

export class MemoryJobLoop {
  private readonly controller = new AbortController()
  private readonly running = new Set<Promise<void>>()
  private started = false
  private stopped = false
  private finished: Promise<void> = Promise.resolve()
  private wakeRequested = false
  private wake: (() => void) | undefined
  private nextScheduleAt = 0

  constructor(private readonly service: MemoryService, private readonly directory: string) {}

  start() {
    if (this.started) return
    this.started = true
    this.finished = this.loop()
  }

  kick() {
    this.wakeRequested = true
    this.wake?.()
  }

  async stop() {
    if (this.stopped) return this.finished
    this.stopped = true
    this.controller.abort()
    this.wake?.()
    return this.finished
  }

  private wait(ms: number): Promise<void> {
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
        resolve()
      }
      const timer = setTimeout(done, Math.max(0, ms))
      timer.unref?.()
      signal.addEventListener("abort", done, { once: true })
      this.wake = done
    })
  }

  private async loop() {
    const signal = this.controller.signal
    while (!signal.aborted) {
      try {
        // The legacy import runs before MemoryService can open its database; HTTP reports the same migration state.
        if (needsMigration(this.directory, this.service.vault)) {
          if (migrationDue(this.directory)) await migrateLegacyMemory(this.directory, this.service.vault, signal)
          else await this.wait(2_000)
          continue
        }
        const { runner } = await this.service.get()
        const now = Date.now()
        if (this.wakeRequested || now >= this.nextScheduleAt) {
          this.wakeRequested = false
          const next = await runner.schedule()
          this.nextScheduleAt = next === null ? now + FULL_RECONCILE_MS : Math.max(next, now + MIN_WAIT_MS)
        }
        while (this.running.size < MAX_PARALLEL_JOBS) {
          const job = await runner.claim()
          if (!job) break
          const task: Promise<void> = runner.run(job, signal).then(() => undefined, () => undefined).finally(() => {
            this.running.delete(task)
            // A finished job may have created sources, entities or connector cursors that need discovery.
            this.wakeRequested = true
            if (SHARING_JOB_KINDS.has(String(job.kind)) && !job.payload?.index_only) this.service.markSharingDirty()
            this.wake?.()
          })
          this.running.add(task)
        }
        const untilSchedule = Math.max(0, this.nextScheduleAt - Date.now())
        if (this.running.size) {
          await Promise.race([this.wait(untilSchedule), ...this.running])
        } else {
          const nextJob = await runner.nextJobAt()
          const untilJob = nextJob === null ? untilSchedule : Math.max(0, nextJob - Date.now())
          await this.wait(Math.max(MIN_WAIT_MS, Math.min(untilSchedule, untilJob)))
        }
      } catch {
        if (!signal.aborted) await this.wait(10_000)
      }
    }
    await Promise.allSettled(this.running)
  }
}