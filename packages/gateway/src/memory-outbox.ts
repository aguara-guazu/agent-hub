/** Durable local delivery. Only memory writes and Jira reads can be replayed; never Jira mutations. */
import { randomUUID, createHash } from "node:crypto"
import { mkdir, readFile, readdir, rename, rm, stat, writeFile } from "node:fs/promises"
import { join } from "node:path"
import { watch, type FSWatcher } from "node:fs"
import type { SnapshotView } from "./policy.js"
import { type ConnectionPool, resultText } from "./runtime.js"
import { isMemorySpec, issuesIn, JIRA_REREADS, siteFromResources } from "./memory-bridge.js"
import { renameRetry } from "./platform.js"

export interface MemoryDelivery {
  operation: "sync_tasks" | "finish_notes"
  args: Record<string, unknown>
  meta: Record<string, unknown>
  reread?: { server: string; tool: string; args: Record<string, unknown> }
  siteLookup?: { server: string; tool: string; cloudId: string }
}
interface Entry extends MemoryDelivery {
  id: string
  attempts: number
  available_at: number
  /** Policy snapshot that made this entry undeliverable; a changed snapshot retries before the backstop. */
  blocked_hash?: string | undefined
}
export const integrationDirectory = (stateDir: string, agentId: string) => join(stateDir, "memory-delivery", createHash("sha256").update(agentId).digest("hex"))

const BLOCKED_BACKSTOP_MS = 5 * 60_000
const LOCK_BACKOFF_MAX_MS = 30_000
const EMPTY_SNAPSHOT = "<empty>"

export class MemoryOutbox {
  private running: Promise<void> | undefined
  private watcher: FSWatcher | null = null
  private watchClosed = false
  private watchTimer: ReturnType<typeof setTimeout> | undefined
  private watchCallback: (() => void) | undefined
  private watchRetries = 0
  private lockRetryAt = 0
  private lockFailures = 0
  constructor(readonly directory: string) {}

  /** Keeps watching after a transient watcher error and rereads on every event, including unnamed ones. */
  async watch(onChange: () => void): Promise<void> {
    this.closeWatch()
    this.watchClosed = false
    this.watchCallback = onChange
    await this.openWatcher()
  }

  private async openWatcher(): Promise<void> {
    if (this.watchClosed) return
    try {
      await mkdir(this.directory, { recursive: true, mode: 0o700 })
      if (this.watchClosed) return
      const watcher = watch(this.directory, { persistent: false }, (_event, name) => {
        if (name === null || name.endsWith(".json")) this.watchCallback?.()
      })
      this.watcher = watcher
      this.watchRetries = 0
      let reopened = false
      const reopen = () => {
        if (this.watchClosed || reopened) return
        reopened = true
        if (this.watcher === watcher) this.watcher = null
        watcher.close()
        this.scheduleWatchReopen()
      }
      // Windows reports EPERM when the watched folder is deleted; without a listener that is an uncaught exception.
      watcher.on("error", reopen)
      watcher.on("close", reopen)
    } catch {
      this.scheduleWatchReopen()
    }
  }

  private scheduleWatchReopen() {
    if (this.watchClosed || this.watchTimer) return
    const delay = Math.min(30_000, 1_000 * 2 ** Math.min(this.watchRetries++, 5))
    this.watchTimer = setTimeout(() => {
      this.watchTimer = undefined
      void this.openWatcher().then(() => { if (!this.watchClosed) this.watchCallback?.() }).catch(() => this.scheduleWatchReopen())
    }, delay)
    this.watchTimer.unref?.()
  }

  closeWatch() {
    this.watchClosed = true
    this.watchCallback = undefined
    clearTimeout(this.watchTimer)
    const watcher = this.watcher
    this.watcher = null
    watcher?.close()
  }

  async enqueue(delivery: MemoryDelivery): Promise<string> {
    await mkdir(this.directory, { recursive: true, mode: 0o700 })
    const entry: Entry = { ...delivery, id: randomUUID(), attempts: 0, available_at: 0 }
    await this.save(entry)
    return entry.id
  }

  private async save(entry: Entry) {
    const path = join(this.directory, `${entry.id}.json`), temp = `${path}.${randomUUID()}.tmp`
    await writeFile(temp, JSON.stringify(entry), { mode: 0o600 })
    await renameRetry(temp, path).catch(async (error: unknown) => { await rm(temp, { force: true }); throw error })
  }

  async pending(): Promise<number> { return (await readdir(this.directory).catch(() => [])).filter(n => /^[\da-f-]{36}\.json$/.test(n)).length }

  /** Earliest retry time of a queued delivery, or null when the outbox is empty. */
  async nextAvailable(): Promise<number | null> {
    const names = (await readdir(this.directory).catch(() => [])).filter(n => /^[\da-f-]{36}\.json$/.test(n))
    let next: number | null = null
    for (const name of names) {
      try {
        const entry = JSON.parse(await readFile(join(this.directory, name), "utf8")) as Entry
        const at = Number(entry.available_at) || 0
        next = next === null ? at : Math.min(next, at)
      } catch {
        // Malformed entries are due now so the drain can take its error path.
        next = next === null ? 0 : Math.min(next, 0)
      }
    }
    if (next !== null && this.lockRetryAt > Date.now()) next = Math.max(next, this.lockRetryAt)
    return next
  }

  async has(id: string): Promise<boolean> { return readFile(join(this.directory, `${id}.json`)).then(() => true, () => false) }

  flush(view: () => SnapshotView, pool: ConnectionPool): Promise<void> {
    this.running ??= this.drain(view, pool).finally(() => { this.running = undefined })
    return this.running
  }

  private async defer(entry: Entry, snapshotHash: string) {
    entry.blocked_hash = snapshotHash || EMPTY_SNAPSHOT
    entry.available_at = Date.now() + BLOCKED_BACKSTOP_MS
    await this.save(entry).catch(() => undefined)
  }

  private async drain(view: () => SnapshotView, pool: ConnectionPool) {
    const names = (await readdir(this.directory).catch(() => [])).filter(n => /^[\da-f-]{36}\.json$/.test(n)).sort()
    for (const name of names) {
      const path = join(this.directory, name), lock = `${path}.lock`
      try { await mkdir(lock); await writeFile(join(lock, "pid"), String(process.pid), { mode: 0o600 }) }
      catch {
        // Another gateway or the daemon owns this delivery. Back off instead of spinning on its lock.
        this.lockFailures++
        this.lockRetryAt = Date.now() + Math.min(LOCK_BACKOFF_MAX_MS, 1_000 * 2 ** Math.min(this.lockFailures - 1, 5))
        // Recover only after that process exits, or when the lock is far older than any delivery.
        try {
          const pid = Number(await readFile(join(lock, "pid"), "utf8"))
          if (Number.isInteger(pid) && pid > 0) {
            try { process.kill(pid, 0) } catch (error) { if ((error as NodeJS.ErrnoException).code === "ESRCH") await rm(lock, { recursive: true, force: true }) }
            const info = await stat(lock).catch(() => undefined)
            if (info && Date.now() - info.mtimeMs > 15 * 60_000) await rm(lock, { recursive: true, force: true })
          }
        } catch {
          // A crash between mkdir and writing pid must not strand the delivery forever.
          const info = await stat(lock).catch(() => undefined)
          if (info && Date.now() - info.mtimeMs > 60_000) await rm(lock, { recursive: true, force: true })
        }
        continue
      }
      this.lockFailures = 0
      let entry: Entry | undefined
      try {
        entry = JSON.parse(await readFile(path, "utf8")) as Entry
        const current = view()
        if (entry.available_at > Date.now() && (!entry.blocked_hash || entry.blocked_hash === (current.snapshotHash || EMPTY_SNAPSHOT))) continue
        const memory = current.upstreams().find(isMemorySpec)
        if (!memory || !current.tools.some(t => t.serverSlug === memory.slug && t.toolName === entry!.operation)) {
          await this.defer(entry, current.snapshotHash)
          continue
        }
        if (!["sync_tasks", "finish_notes"].includes(entry.operation)) {
          await this.defer(entry, current.snapshotHash)
          continue
        }
        const args = { ...entry.args }
        if (entry.siteLookup) {
          const lookup = entry.siteLookup
          if (lookup.tool.toLowerCase() !== "getaccessibleatlassianresources") {
            await this.defer(entry, current.snapshotHash)
            continue
          }
          const spec = current.upstreams().find(s => s.slug === lookup.server)
          if (!spec || !current.tools.some(t => t.serverSlug === lookup.server && t.toolName === lookup.tool)) {
            await this.defer(entry, current.snapshotHash)
            continue
          }
          const resources = await pool.callTool(current.agentInstanceId, spec, lookup.tool, {})
          const site = siteFromResources(resources, lookup.cloudId)
          if (resources.is_error || !site) throw new Error("jira_site")
          args["site_url"] = site
        }
        if (entry.reread) {
          const read = entry.reread
          if (!JIRA_REREADS.includes(read.tool.toLowerCase())) {
            await this.defer(entry, current.snapshotHash)
            continue
          }
          const spec = current.upstreams().find(s => s.slug === read.server)
          if (!spec || !current.tools.some(t => t.serverSlug === read.server && t.toolName === read.tool)) {
            await this.defer(entry, current.snapshotHash)
            continue
          }
          const fresh = await pool.callTool(current.agentInstanceId, spec, read.tool, read.args)
          const issues = issuesIn(fresh)
          if (fresh.is_error || !issues.length) throw new Error("jira_read")
          args["issues"] = issues
        }
        const result = await pool.callTool(current.agentInstanceId, memory, entry.operation, args, entry.meta)
        if (result.is_error) throw new Error("memory_write")
        if (entry.operation === "sync_tasks") {
          const summary = result.structured_content ?? JSON.parse(resultText(result)) as Record<string, unknown>
          if (Number(summary["invalid"]) > 0 || (Array.isArray(summary["unmatched"]) && summary["unmatched"].length)) throw new Error("unmatched")
        }
        await rm(path, { force: true })
      } catch {
        if (entry) {
          entry.attempts++
          entry.blocked_hash = undefined
          entry.available_at = Date.now() + Math.min(300_000, 5_000 * 2 ** Math.min(entry.attempts - 1, 6))
          await this.save(entry).catch(() => undefined)
        } else {
          // A malformed entry cannot be retried as a delivery; isolate it without deleting it.
          const quarantine = join(this.directory, "quarantine")
          await mkdir(quarantine, { recursive: true, mode: 0o700 }).catch(() => undefined)
          await rename(path, join(quarantine, name)).catch(() => undefined)
        }
      } finally { await rm(lock, { recursive: true, force: true }) }
    }
  }
}