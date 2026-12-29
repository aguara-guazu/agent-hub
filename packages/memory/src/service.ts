import { publicationPending, pendingUpgrade, previousData } from "./upgrade.js"
import { resumeSequences } from "./sharing/sequences.js"
import { cleanOrphanExports } from "./projects/export-lease.js"
import { randomUUID } from "node:crypto"
import type { ModuleEnabled } from '@agenthub/shared/modules'
import { hubLog } from "./report.js"
import { sweepIssueDrafts } from "./diagnostic-report.js"
import { unavailableActivity, type FleetActivity } from './agents/fleet-activity.js'
import { SharedNetwork } from './sharing/network.js'
import { UpdateHints } from './sharing/update-hint.js'
import { observeReceipts } from './sharing/events.js'
import { createInterhubServices } from './interhub/services.js'
import { MemoryDefaults, DEFAULTS_KEY } from './defaults.js'
import { MediaRuntime } from './transcriptions/media-runtime.js'
import { NativeEmbeddingPool } from './native-embeddings.js'
import { NATIVE_EMBEDDING_MODEL } from './embedding-model.js'
import { z } from 'zod'
import { MemoryDatabase, openMemoryDatabase } from "./database.js"
import { runQuickCheckChild } from "./quick-check-runner.js"
import { MIGRATION_QUICK_CHECK_SETTING } from "./migration-state.js"
import { Vault, defaultAI, localUrl, type AIConfig } from './config.js'
import { MemoryStore } from './store.js'
import { MemoryOperations } from './operations.js'
import { MemoryAI } from './ai.js'
import { GoogleAuth } from './connectors/google-auth.js'
import { OpenCodeRuntime } from './opencode.js'
import { CliExtractionRuntime, extractionClis, isExtractionCli, validCliModel } from './cli-extraction.js'
import { TeamCatalog } from './agents/team-catalog.js'
import { HubTeamRuntime } from './agents/team-hub.js'
import { JobRunner } from './jobs.js'
import { MemoryJobLoop } from "./job-worker.js"
import { AdmissionGate, ADMISSION_SETTING } from "./admission-gate.js"
import { check, MemoryError, parse } from './contracts.js'
import { databaseFile, inspectDataFile, migrationBlockers, migrationDiagnosis, migrationState, needsMigration, singleDatabase, recoverPublication, recoverSurvivingCopy } from "./legacy-postgres.js"
import { restoreStateBlock } from "./restore-state.js"
import { reasoningEffortSchema } from './reasoning.js'
import { ScheduleStore } from './schedules/schedule-store.js'
import { ScheduleAdmin } from './schedules/schedule-admin.js'
import { ScheduleRuntime } from './schedules/schedule-runtime.js'
import { EngineSynthesizer } from './schedules/schedule-synthesizer.js'
import { scheduleDeps } from './schedules/schedule-deps.js'
import type { ActionTickResult, AttentionReaders, ScheduleAutomation } from './schedules/schedule-contract.js'
import './schedules/schedule-templates.js'
import './daily-templates.js'
import { createFleetRecovery } from './agents/fleet-recovery.js'
import { HubStopCoordinator } from "./hub-stop.js"
import { SnapshotStore, recoverSnapshotsAtStartup, visibleRestoreWarnings, markRestoreWarningsLogged, acknowledgeRestoreWarnings as ackRestoreWarnings, type SnapshotReceipt } from "./snapshot.js"
import { admissionError, dataAdmissionForFile, acquireDataOpenPermit, acquireFileLocks, openDatabaseWithGate } from "./file-lock.js"
import { recoverLegacyImports, closeLegacyImportCleanup } from "./legacy-import.js"
import { refreshProjectTasks } from "./projects/tasks.js"
import { backfillLinks } from "./agents/usage-consumption/links.js"

const REPLY_TICK_MS = 60_000
const ACTION_TICK = 'action_tick', ACTION_TICK_MS = 30_000
const QUICK_CHECK_DELAY_MS = 120_000
const QUICK_CHECK_IDLE_RETRY_MS = 5_000
/**
 * The fleet sweep decides a resume from the restart incidents the clock writes when it starts, so it must run after them: a sweep that came first would
 * skip every member and nothing would trigger it again once the quota was already back.
 */
export async function startClockThenRecover(runtime: { start(): Promise<void> }, recovery: { recover(): Promise<unknown> } | undefined) {
  await runtime.start().catch(error => console.error('[schedules]', error instanceof Error ? error.message : 'falló'))
  await recovery?.recover().catch(error => console.error('[fleet-recovery]', error instanceof Error ? error.message : 'falló'))
}
/** Counts and error names only; a cycle without activity leaves no event. */
export function summarizeReplyTick(result: unknown): Record<string, unknown> | null { return summarizeTick(result, ['expired', 'consumed', 'rejected']) }
/** The action dispatcher leaves an event only when it attempted something or failed; a skipped or empty cycle leaves none. */
export function summarizeActionTick(result: ActionTickResult | undefined): Record<string, unknown> | null {
  if (!result || 'skipped' in result || !(result.attempted > 0 || (result.errors ?? 0) > 0)) return null
  return { attempted: result.attempted, succeeded: result.succeeded, rejected: result.rejected, uncertain: result.uncertain, ...(result.errors ? { errors: result.errors } : {}) }
}
function summarizeTick(result: unknown, outcomes: string[]): Record<string, unknown> | null {
  if (!result || typeof result !== 'object') return null
  const summary: Record<string, unknown> = {}, errors: string[] = []
  // Only outcomes count: a request left open makes every cycle inspect, which is not activity.
  const outcome = (key: string) => outcomes.includes(key)
  const listed = (result as { errors?: unknown }).errors
  if (Array.isArray(listed)) for (const item of listed) if (typeof item === 'string') errors.push(item.slice(0, 60))
  for (const [key, value] of Object.entries(result as Record<string, unknown>)) {
    if (typeof value === 'number' && value > 0 && outcome(key)) summary[key] = value
    else if (value && typeof value === 'object') {
      const counts: Record<string, number> = {}
      for (const [name, count] of Object.entries(value)) {
        if (!outcome(name)) continue
        // `rejected` arrives as {reason: n}; its total is the count.
        const total = typeof count === 'number' ? count : count && typeof count === 'object' ? Object.values(count).reduce<number>((sum, n) => sum + (typeof n === 'number' ? n : 0), 0) : 0
        if (total > 0) counts[name] = total
      }
      const error = (value as { error?: unknown }).error
      if (typeof error === 'string') errors.push(`${key}:${error.slice(0, 60)}`)
      if (Object.keys(counts).length) summary[key] = counts
    }
  }
  if (errors.length) summary.errors = errors
  return Object.keys(summary).length ? summary : null
}

export const aiConfigSchema = z.object({ extraction: z.enum(['disabled','deepseek','ollama','opencode', ...extractionClis]), extraction_model: z.string().max(200),
  extraction_reasoning_effort: reasoningEffortSchema,
  embeddings_enabled: z.boolean(), embedding_model: z.string().min(1).max(200), ollama_url: z.url(), remote_processing_enabled: z.boolean(),
  identity_auto_merge: z.boolean().default(true), project_auto_assign: z.boolean().default(true) }).strict().refine(
    config => config.extraction !== 'opencode' || (!config.extraction_model && !config.remote_processing_enabled) || /^[^/\s]+\/\S+$/.test(config.extraction_model),
    { message: 'Elegí un modelo de OpenCode con formato proveedor/modelo', path: ['extraction_model'] }).refine(
    config => !isExtractionCli(config.extraction) || (!config.extraction_model && !config.remote_processing_enabled) || validCliModel(config.extraction_model),
    { message: 'Elegí un nombre de modelo válido para la CLI', path: ['extraction_model'] }).refine(
    config => config.extraction === 'disabled' || !config.remote_processing_enabled || !!config.extraction_model.trim(),
    { message: 'Elegí un modelo antes de habilitar el procesamiento', path: ['extraction_model'] })
/** The engine the person chose: while the integrated model is still downloading for a saved selection, it is reported instead of the engine still in use. */
function selectedAI(ai: AIConfig, defaults: { target?: string; embedding_state?: string } | undefined): AIConfig {
  const pending = defaults?.target === NATIVE_EMBEDDING_MODEL && ['pending', 'downloading'].includes(defaults.embedding_state ?? '')
  return pending ? { ...ai, embedding_model: NATIVE_EMBEDDING_MODEL, embeddings_enabled: true } : ai
}
export class MemoryService {
  moduleEnabled: ModuleEnabled = () => true
  usageEnabled:(agentId:string)=>boolean = ()=>true
  readonly defaults = new MemoryDefaults(this)
  readonly media: MediaRuntime
  readonly nativeEmbeddings: NativeEmbeddingPool
  readonly vault: Vault
  readonly google: GoogleAuth
  /** Closed by the silent update for the duration of its drain lease (`admission.close()`); `nonMcpBlockers()` waits for the worker publication. */
  readonly admission = new AdmissionGate(state => this.publishAdmission(state))
  get admissionGate(): AdmissionGate { return this.admission }
  readonly openCode: OpenCodeRuntime
  readonly cliExtraction: CliExtractionRuntime
  /** Login evidence from work outside the fleet; set once the fleet session exists. */
  claudeLogin: (state: 'required' | 'working', source: 'processing' | 'assistant') => void = () => {}
  private current: { db: MemoryDatabase; store: MemoryStore; snapshots: SnapshotStore; ai: MemoryAI; operations: MemoryOperations; runner: JobRunner; network: SharedNetwork; hints: UpdateHints; stop: HubStopCoordinator; schedules?: { store: ScheduleStore; admin: ScheduleAdmin; runtime: ScheduleRuntime; attention: () => AttentionReaders } } | null = null
  private initializing: Promise<NonNullable<MemoryService['current']>> | null = null
  private admissionDb: MemoryDatabase | null = null
  private admittedAt = 0
  private maintenanceTimer: ReturnType<typeof setTimeout> | null = null
  private jobs: MemoryJobLoop | null = null
  private sharingChanged: (() => void) | undefined
  private reconciling = false
  private revision = 1
  private readonly revisionWaiters = new Set<() => void>()
  private readonly revisionLog: Array<{ revision: number; resources: string[] }> = []
  constructor(readonly directory: string, redirectUrl: string, private fetcher: typeof fetch = fetch,
    readonly jiraMcp?: import('./projects/tasks.js').JiraTaskReader, private orchestrationOwner = false, private collaborationEnabled: () => boolean = () => true,
    private automation: ScheduleAutomation = { enabled: () => true }, private startupTransaction?: string,
    private legacyGateways?: () => Promise<import("./update-drain.js").LegacyGatewayScan>, private agentHubPriorityEnabled: () => boolean = () => true) {
    this.nativeEmbeddings = new NativeEmbeddingPool(directory)
    this.media = new MediaRuntime(directory)
    this.openCode = new OpenCodeRuntime(directory)
    this.vault = new Vault(directory)
    this.cliExtraction = new CliExtractionRuntime(directory, { kiroApiKey: () => this.vault.read<{ api_key: string }>('kiro')?.api_key,
      claudeSession: state => this.claudeLogin(state, 'processing') })
    this.google = new GoogleAuth(this.vault, redirectUrl, fetcher)
  }
  /** Refreshes one project's Jira mirror with the same connector or MCP reader as sync_tasks. */
  async refreshJiraTasks(projectId: string, sinceMinutes?: number) {
    const { store } = await this.get()
    return refreshProjectTasks(store, this.vault, projectId, 'assistant', { fetcher: this.fetcher, jiraMcp: this.jiraMcp, sinceMinutes })
  }
  checkAdmission() {
    if (this.admissionDb) return this.admissionDb.checkAdmission()
    const status = dataAdmissionForFile(databaseFile(this.directory))
    if (status !== "open") throw admissionError(status)
  }

  async get(): Promise<NonNullable<MemoryService["current"]>> {
    if (this.current) return this.current
    this.initializing ??= this.initialize().catch(async error => {
      await this.closeAdmissionDb().catch(() => undefined)
      throw error
    }).finally(() => { this.initializing = null })
    return this.initializing
  }
  /** Starts the in-process job loop; the old worker child duplicated MemoryService and its SQLite writer. */
  startJobs() {
    this.jobs ??= new MemoryJobLoop(this, this.directory)
    this.jobs.start()
  }
  kickJobs() { this.jobs?.kick() }
  markSharingDirty() { this.sharingChanged?.() }
  notifyRevision() { this.noteRevision("memory-status") }
  private noteRevision(resources: string | string[] = "memory") {
    this.revision++
    this.revisionLog.push({ revision: this.revision, resources: Array.isArray(resources) ? resources : [resources] })
    if (this.revisionLog.length > 500) this.revisionLog.splice(0, this.revisionLog.length - 500)
    for (const wake of this.revisionWaiters) wake()
    this.revisionWaiters.clear()
  }
  /** Resources changed after a revision; unknown or expired ranges fall back to a full refresh. */
  revisionResourcesSince(since: number): string[] {
    const oldest = this.revisionLog[0]?.revision ?? this.revision + 1
    if (since !== 0 && since < oldest - 1) return ["memory", "memory-status", "local-overview", "schedules", "schedule-runs", "automations"]
    const resources = new Set<string>()
    for (const entry of this.revisionLog) if (entry.revision > since) for (const resource of entry.resources) resources.add(resource)
    return [...resources]
  }
  /** Long-poll for committed memory changes; the timeout is a ceiling, not the normal cadence. */
  async waitForRevision(since: number, timeoutMs = 25_000): Promise<number> {
    // A first request starts at zero: return the current revision immediately instead of waiting for a change.
    if (since === 0) return this.revision
    if (this.revision === since) {
      await new Promise<void>(resolve => {
        const timer = setTimeout(() => done(), Math.max(0, timeoutMs))
        const done = () => { clearTimeout(timer); this.revisionWaiters.delete(done); resolve() }
        this.revisionWaiters.add(done)
      })
    }
    return this.revision
  }
  /** Before listening, only the persisted update gate matters. Full startup also needs the SQLite writer. */
  async startupUpdateTransaction(): Promise<string | null> {
    const file = databaseFile(this.directory)
    this.recoverRestoredSnapshots()
    // The local schema child closes admission while publishing. Join that startup instead of racing its lock.
    if (this.initializing) await this.initializing.catch(() => undefined)
    try {
      if (!this.current) {
        if (publicationPending(this.directory)) throw new MemoryError(503, "La actualización de tus datos está pendiente")
        if (!singleDatabase(this.directory)) await recoverPublication(this.directory)
      }
    } catch (error) {
      // A data file in conflict leaves the memory unavailable with its code; the Hub still listens to report it.
      const code = (error as { code?: string }).code
      if (code === "legacy_publication_unresolved" || code === "legacy_import_conflict" || code === "memory_aux_present") return null
      throw error
    }
    if (this.current) {
      const [stop] = await this.current.db.queryWriter("SELECT apply_transaction_id FROM hub_stops WHERE reason='update' AND state='applied' LIMIT 1")
      if (!stop) return null
      if (typeof stop.apply_transaction_id !== "string" || !stop.apply_transaction_id) throw new MemoryError(503, "La actualización aplicada no tiene una transacción válida")
      return stop.apply_transaction_id
    }
    const permit = acquireDataOpenPermit(file)
    try {
      // Absence proven by a strict lstat inside the shared permit, so a restore cannot complete between the
      // check and the decision: there is no SQLite stop to consult and the memory waits for the import.
      if (inspectDataFile(this.directory) !== "database" && !restoreStateBlock(file)) return null
      const gated = openDatabaseWithGate(file, { readOnly: true, timeout: 250 })
      try {
        const reader = gated.db
        if (reader.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='hub_stops'").get()) {
          const stop = reader.prepare("SELECT apply_transaction_id FROM hub_stops WHERE reason='update' AND state='applied' LIMIT 1").get()
          if (!stop) return null
          if (typeof stop.apply_transaction_id !== "string" || !stop.apply_transaction_id) throw new MemoryError(503, "La actualización aplicada no tiene una transacción válida")
          return stop.apply_transaction_id
        }
      } finally {
        gated.release()
      }
    } finally {
      permit()
    }
    // Older databases need their normal migrations before the stop evidence can be checked. The shared
    // permit is already released: the migration child asks for the exclusive and the parent waits for it.
    return (await this.get()).stop.appliedTransaction()
  }
  /** Completes or rolls back a staged restore. Idempotent; only the orchestration owner reports its outcome. */
  private recoverRestoredSnapshots(): void {
    if (this.orchestrationOwner) {
      const recovery = recoverSnapshotsAtStartup(this.directory, this.vault, { hubDatabase: process.env.AGENTHUB_DATABASE_PATH, desktopRecordings: process.env.AGENTHUB_RECORDINGS_DIR, consumer: "memory" })
      const toLog: string[] = []
      for (const warning of recovery.warnings ?? []) {
        if (warning.logged_at) continue
        if (warning.id) toLog.push(warning.id)
        try {
          hubLog(this.directory).event("backup", "restore_warning", {
            id: warning.id ?? null,
            code: warning.code,
            generation: warning.generation ?? null,
            database: warning.database ?? null,
            component: warning.component ?? null,
            source: warning.source ?? null,
            quarantine_path: warning.quarantine_path ?? null,
            bytes: warning.bytes ?? null,
            sha256: warning.sha256 ?? null,
            status: warning.status,
          })
        } catch { /* diagnostics are best effort */ }
      }
      markRestoreWarningsLogged(this.directory, toLog)
      if (recovery.action === "rolled_back") hubLog(this.directory).event("backup", "restore_rolled_back", { error: recovery.error ?? null })
      else if (recovery.action === "restored") hubLog(this.directory).event("backup", "restore_applied", {})
    }
  }
  private async initialize(): Promise<NonNullable<MemoryService["current"]>> {
    const upgrade = pendingUpgrade(this.directory, this.vault)
    if (upgrade) await upgrade
    // Start the probe worker synchronously while Fastify is still registering routes.
    if (!singleDatabase(this.directory)) {
      try { await recoverPublication(this.directory) } catch (error) {
        const code = (error as { code?: string }).code
        throw new MemoryError(503, error instanceof Error ? error.message : "No se pudo comprobar la base de memoria local", false, code)
      }
      if (needsMigration(this.directory, this.vault)) {
        const migration = migrationState(this.directory)
        throw new MemoryError(503, migration?.state === "failed" ? `La migración de la memoria está pendiente: ${migration.error}` : "La memoria se está migrando a su nuevo formato")
      }
    }
    let db: MemoryDatabase
    try {
      db = await openMemoryDatabase(databaseFile(this.directory))
      this.admissionDb = db
      this.admittedAt = Date.now()
    } catch (error) {
      const code = (error as { code?: string }).code
      if (code === "memory_migration_failed" || code === "memory_schema_newer" || code === "database_hardlink_unsupported") throw error
      throw new MemoryError(503, "No se pudo abrir la base de memoria local")
    }
    try {
      await recoverLegacyImports(db, this.directory)
    } catch (error) {
      await db.close().catch(() => undefined)
      throw new MemoryError(503, `No se pudo recuperar la importación heredada: ${error instanceof Error ? error.message : String(error)}`)
    }
    try { await db.transaction(sql => resumeSequences(sql, this.vault)) } catch (error) {
      await db.close().catch(() => undefined)
      throw error
    }
    // Consumption links are best effort: a failed backfill must not keep the memory from opening.
    await backfillLinks(db).catch(error => hubLog(this.directory).event("service", "consumption_backfill_failed", { error: error instanceof Error ? error.name : "unknown" }))
    const store = new MemoryStore(db, this.directory, (resource = "memory") => { this.jobs?.kick(); this.sharingChanged?.(); this.noteRevision(resource) })
    const snapshots = new SnapshotStore(this.directory, this.vault, {
      store,
      hubDatabase: process.env.AGENTHUB_DATABASE_PATH,
      appVersion: "1.0.2",
      desktopRecordings: process.env.AGENTHUB_RECORDINGS_DIR,
    })
    const ai = new MemoryAI(() => this.aiSettings(), this.vault, this.fetcher, this.openCode, undefined, undefined, undefined, this.cliExtraction, this.nativeEmbeddings)
    const operations = new MemoryOperations(store, ai, this.google, this.vault, this.fetcher, this.jiraMcp, this.media,
      { catalog: new TeamCatalog(this.cliExtraction), orca: chat => new HubTeamRuntime(chat,this.directory,this.collaborationEnabled,{ admission: this.admission }) }, this.collaborationEnabled, this.agentHubPriorityEnabled)
    if (operations.fleet instanceof HubTeamRuntime) {
      const session = operations.fleet.session
      this.claudeLogin = (state, source) => {
        if (state === 'working') void session.confirm(source)
        else if (source === 'assistant') session.requireAssistant()
        else session.requireProcessing()
      }
    }
    this.sharingChanged = () => operations.sharing.markDirty()
    operations.jobsChanged = () => this.jobs?.kick()
    operations.onChanged = () => this.noteRevision()
    operations.moduleEnabled = id => this.moduleEnabled(id)
    operations.networkGate = () => !this.vault.read("p2p-reconcile-pending")
    operations.admission = this.admission
    operations.setBackupHandler(() => this.createSnapshot())
    operations.chat.usageEnabled=this.usageEnabled
    const stop: HubStopCoordinator = new HubStopCoordinator({ db, chat: operations.chat,
      ...(operations.fleet instanceof HubTeamRuntime ? { fleet: operations.fleet } : {}), admission: this.admission,
      confirmUpdate: id => snapshots.confirmUpdate(id),
      backup: async (reason, signal) => {
        // Pending desktop recordings may exist before any memory rows are written.
        signal?.throwIfAborted()
        return snapshots.create({ ...(reason ? { reason } : {}), barrier: () => {
          // A timed-out backup may still have been waiting for the snapshot lock.
          signal?.throwIfAborted()
          return this.snapshotBarrier(false)
        } })
      },
      log: hubLog(this.directory), ...(this.startupTransaction ? { startupTransaction: this.startupTransaction } : {}),
      ...(this.legacyGateways ? { legacyGateways: this.legacyGateways } : {}) })
    if (this.orchestrationOwner) {
      operations.hubStop = stop
      await stop.initialize()
      await operations.teams?.initialize()
    }
    const runner = new JobRunner(store, ai, this.vault, this.google, () => this.aiSettings(), this.fetcher, this.media, id => this.moduleEnabled(id))
    const sharingEnabled = () => this.reconciling
      ? this.moduleEnabled("memory") && this.moduleEnabled("sharing") : operations.sharingEnabled()
    const network = new SharedNetwork(operations.sharing, sharingEnabled)
    // Inter-hub channels ride the same P2P network; the tools reach it through these services.
    operations.interhub = createInterhubServices(store, { network, events: operations.chat.events, enabled: sharingEnabled })
    operations.setSharedPaused = async (projectId, paused) => {
      await operations.sharing.get(projectId)
      await db.query("UPDATE shared_projects SET enabled=$2 WHERE id=$1", [projectId, !paused])
      await network.tick()
      if (!paused) await operations.interhub.reconcileProjects()
      return { paused }
    }
    // Peer update hints are observed where the network runs; they only wake the desktop's own check of the official feed.
    const hints = new UpdateHints(db, operations.sharing, async () => { await network.refresh() }, line => { process.stderr.write(`${line}\n`) })
    // Only the orchestration owner (core) evaluates hints: it serves the long-poll, and a second evaluator in the worker would race on the same limits.
    if (this.orchestrationOwner) observeReceipts(store, message => hints.observe(message))
    // The service is published only after the project backfill settled, so the first read already sees repaired channels.
    await operations.interhub.ready
    const current: NonNullable<MemoryService["current"]> = { db, store, snapshots, ai, operations, runner, network, hints, stop }
    if (this.orchestrationOwner) current.schedules = this.createSchedules(db, store, ai, operations)
    this.current = current
    if (this.orchestrationOwner) {
      const retire = () => {
        if (this.current !== current || !this.moduleEnabled("memory")) return
        void this.admission.track("backup", () => previousData(this.directory, { kind: "automatic" }))
          .catch(() => hubLog(this.directory).event("upgrade", "retirement_deferred"))
      }
      retire()
      this.retirementTimer = setInterval(retire, 3_600_000).unref()
      this.startupMaintenance = setTimeout(() => this.afterFirstMcp(), 30_000).unref()
    }
    void this.scheduleMaintenanceQuickCheck()
    return current
  }
  private retirementTimer?: NodeJS.Timeout
  private startupMaintenance: NodeJS.Timeout | null = null
  afterFirstMcp() {
    if (!this.startupMaintenance || !this.current) return
    clearTimeout(this.startupMaintenance)
    this.startupMaintenance = null
    void cleanOrphanExports(this.directory).catch(() => undefined)
    void this.current.hints.sweep().catch(() => undefined)
    try {
      hubLog(this.directory).event("service", "start", { pid: process.pid, node: process.version })
      sweepIssueDrafts(this.directory)
    } catch { /* Diagnostics cannot abort an admitted request. */ }
  }
  /** Arms the one-shot post-migration integrity check; it runs only when the marker exists. */
  private scheduleMaintenanceQuickCheck(): void {
    this.armMaintenanceQuickCheck(this.admittedAt + QUICK_CHECK_DELAY_MS - Date.now())
  }

  private armMaintenanceQuickCheck(delayMs: number): void {
    if (this.maintenanceTimer) clearTimeout(this.maintenanceTimer)
    const timer = setTimeout(() => {
      this.maintenanceTimer = null
      const current = this.current
      if (current) void this.runMaintenanceQuickCheck(current.db)
    }, Math.max(0, delayMs))
    timer.unref()
    this.maintenanceTimer = timer
  }

  private maintenanceIdle(): boolean {
    if (this.admission.isClosed() || !this.current) return false
    if ((this.jobs?.status().running_jobs ?? 0) > 0) return false
    const busy = this.current.schedules?.runtime.busy()
    return !busy || (busy.runs === 0 && busy.periodic === 0)
  }

  private async runMaintenanceQuickCheck(db: MemoryDatabase): Promise<void> {
    try {
      // The marker read is deferred to the maintenance window; hot admission does no extra work.
      const pending = await db.queryWriter<{ value: unknown }>("SELECT value FROM settings WHERE key=$1", [MIGRATION_QUICK_CHECK_SETTING])
      if (!pending.length) return
      if (!this.maintenanceIdle()) {
        this.armMaintenanceQuickCheck(QUICK_CHECK_IDLE_RETRY_MS)
        return
      }
      const prior = pending[0]!.value as { state?: string; owner?: number; started?: number; claim?: string }
      if (prior.state === "failed") return
      if (prior.state === "claimed" && prior.owner && prior.claim) {
        let dead = prior.owner === process.pid && prior.started !== performance.timeOrigin
        try { process.kill(prior.owner, 0) } catch (error) { dead = (error as NodeJS.ErrnoException).code === "ESRCH" }
        if (dead) await db.queryWriter(`UPDATE settings SET value=json_set(value,'$.until',0)
          WHERE key=$1 AND json_extract(value,'$.claim')=$2`, [MIGRATION_QUICK_CHECK_SETTING, prior.claim])
      }
      const claim = randomUUID()
      const claimed = await db.queryWriter<{ attempts: number }>(`UPDATE settings SET value=json_set(value,
        '$.state','claimed','$.owner',$2,'$.started',$3,'$.claim',$4,'$.until',$5,
        '$.attempts',coalesce(json_extract(value,'$.attempts'),0)+1)
        WHERE key=$1 AND coalesce(json_extract(value,'$.state'),'pending')!='failed'
        AND coalesce(json_extract(value,'$.until'),0)<$6 AND coalesce(json_extract(value,'$.attempts'),0)<3
        RETURNING json_extract(value,'$.attempts') AS attempts`,
      [MIGRATION_QUICK_CHECK_SETTING, process.pid, performance.timeOrigin, claim, Date.now() + 660_000, Date.now()])
      if (!claimed.length) {
        await db.queryWriter(`UPDATE settings SET value=json_set(value,'$.state','failed','$.error','memory_quick_check_failed')
          WHERE key=$1 AND json_extract(value,'$.state')='claimed' AND json_extract(value,'$.attempts')>=3
          AND json_extract(value,'$.until')<$2`, [MIGRATION_QUICK_CHECK_SETTING, Date.now()])
        const waiting = await db.queryWriter<{ until: number }>(`SELECT json_extract(value,'$.until') AS until FROM settings
          WHERE key=$1 AND json_extract(value,'$.state')='claimed'`, [MIGRATION_QUICK_CHECK_SETTING])
        if (waiting[0]) this.armMaintenanceQuickCheck(Math.max(QUICK_CHECK_IDLE_RETRY_MS, waiting[0].until - Date.now() + 1))
        return
      }
      let interrupted = false
      const started = Date.now()
      let result = ""
      let failure: string | null = null
      try {
        if (db.file === ":memory:") {
          const rows = await db.queryReader<Record<string, unknown>>("PRAGMA quick_check")
          result = rows.map(row => String(row.quick_check ?? Object.values(row)[0] ?? "")).join("; ")
          if (rows.length !== 1 || result !== "ok") failure = result || "quick_check_failed"
        } else {
          const rows = await runQuickCheckChild(db.file)
          result = rows.join("; ")
          if (rows.length !== 1 || result !== "ok") failure = result || "quick_check_failed"
          await db.shrinkMemory().catch(() => undefined)
        }
      } catch (error) {
        interrupted = true
        failure = error instanceof Error ? error.message : String(error)
        result = failure
      }
      if (failure === null) {
        await db.queryWriter("DELETE FROM settings WHERE key=$1 AND json_extract(value,'$.claim')=$2", [MIGRATION_QUICK_CHECK_SETTING, claim])
      } else {
        const retry = interrupted && claimed[0]!.attempts < 3
        await db.queryWriter(`UPDATE settings SET value=json_set(value,'$.state',$3,'$.until',0,
          '$.error','memory_quick_check_failed','$.detail',$4) WHERE key=$1 AND json_extract(value,'$.claim')=$2`,
        [MIGRATION_QUICK_CHECK_SETTING, claim, retry ? "pending" : "failed", failure.slice(0, 500)])
        if (retry) this.armMaintenanceQuickCheck(QUICK_CHECK_DELAY_MS)
      }
      hubLog(this.directory).event("database", "quick_check", {
        state: failure ? "failed" : "ok",
        result: result.slice(0, 500),
        duration_ms: Date.now() - started,
        ...(failure ? { error_code: "memory_quick_check_failed", reason: "post_migration" } : {}),
      })
    } catch {
      // Maintenance is best effort; the marker remains for the next admission when the claim failed.
    }
  }

  /** Clock and admission of schedules; they live only where the orchestration owner runs. */
  private createSchedules(db: MemoryDatabase, store: MemoryStore, ai: MemoryAI, operations: MemoryOperations) {
    const schedules = new ScheduleStore(db), automation = this.automation
    // Readers of this area; the decision store readers come through `automation.effects` and those of the project automation from its service, both resolved on each run.
    const own: AttentionReaders = {
      uncertain_deliveries: async () => (await schedules.uncertainDeliveries()).map(row => ({ ref: String(row.id), summary: `Entrega ${row.target} incierta`, at: String(row.updated_at), ...(row.project_id ? { project_id: String(row.project_id) } : {}) })),
      overdue_close: async () => (await schedules.overdueCloses()).map(row => ({ ref: String(row.id), summary: 'Cierre del día no ejecutado', at: String(row.scheduled_for) })),
    }
    const runtime = new ScheduleRuntime({ store: schedules, db, memory: store, automation, admission: this.admission, usage: operations.usage, signals: operations.chat.events, deps: () => scheduleDeps(own, operations.projectAutomation, automation),
      synthesizer: new EngineSynthesizer({ settings: () => this.aiSettings(), cli: this.cliExtraction, ai }),
      ...(operations.teams ? { derivedPlans: { closeAll: (reason: string) => operations.teams!.closeAllDerived(reason) } } : {}) })
    const unavailable = { available: false, reason: 'not_connected' }
    const admin = new ScheduleAdmin({ store: schedules, db, automationsEnabled: () => automation.enabled(), wake: () => runtime.kick(), stopRun: id => runtime.stopRun(id),
      deliveryAvailability: async () => automation.effects ? await automation.effects.deliveries.available().catch(() => ({ gmail_self: unavailable, slack_self: unavailable })) : { gmail_self: unavailable, slack_self: unavailable } })
    operations.schedules = admin
    // Reading channel replies and expiring requests ride the scheduler clock; the effects are injected later by the core, so they are read at each call.
    runtime.addPeriodic('reply_tick', async () => {
      const result = await automation.effects?.replyTick?.()
      const summary = summarizeReplyTick(result)
      if (summary) await schedules.addEvent({ type: "replies.processed", actor_kind: "system", payload: summary })
    }, REPLY_TICK_MS)
    // Approved intentions are executed by the core, never by a model; B owns the claim, the generation and the uncertain state, A owns when it runs.
    runtime.addPeriodic(ACTION_TICK, async () => {
      const summary = summarizeActionTick(await automation.effects?.actionTick?.())
      if (summary) await schedules.addEvent({ type: "action.receipt", actor_kind: "system", payload: summary })
    }, ACTION_TICK_MS)
    return { store: schedules, admin, runtime, attention: () => scheduleDeps(own, operations.projectAutomation, automation).attention! }
  }
  /** Runs the action dispatcher now, right after a decision was consumed, unless it is already running. */
  async kickActions() { (await this.get()).schedules?.runtime.kickPeriodic(ACTION_TICK) }
  refreshWorkerModules() { this.current?.runner.refreshModules(); this.jobs?.kick() }
  /** False while a restored P2P log waits for sequence and gap reconciliation. */
  networkAllowed(): boolean { return this.current?.operations.sharingEnabled() ?? false }
  /** Explicit user override after a restore: tries the local reconciliation, then releases the network gate. */
  async resumeNetwork(): Promise<{ resumed: true }> {
    const current = await this.get()
    this.reconciling = true
    try {
      await current.operations.interhub.reconcileProjectsStrict()
      current.operations.interhub.reconcileTransport()
      // Every new authenticated connection repeats the exchange, including peers offline during restore.
      const online = await current.network.reconcile()
      if (!online) hubLog(this.directory).event("backup", "p2p_reconcile_offline", {})
      this.vault.delete("p2p-reconcile-pending")
    } catch (error) {
      await current.network.stop()
      throw error
    } finally { this.reconciling = false }
    await this.refreshSharingNetwork()
    return { resumed: true }
  }
  private async reconcileRestoredNetwork() {
    if (!this.vault.read("p2p-reconcile-pending")) return
    if (this.moduleEnabled("memory") && this.moduleEnabled("sharing")) await this.resumeNetwork()
  }
  async refreshSharingNetwork() {
    const current = this.current ?? await this.initializing?.catch(() => null)
    if (!current) return
    if (!this.reconciling && this.moduleEnabled("sharing") && this.moduleEnabled("memory") && this.vault.read("p2p-reconcile-pending")) {
      await this.resumeNetwork()
      return
    }
    if (current.operations.sharingEnabled()) {
      await current.operations.interhub.reconcileProjects()
      await current.network.resume()
    } else await current.network.stop()
  }
  async refreshModuleSchedules() {
    const current = this.current ?? await this.initializing?.catch(() => null)
    current?.schedules?.runtime.modulesChanged()
  }
  /** Applies an automations switch change now instead of at the next tick. */
  async kickSchedules() { (await this.get()).schedules?.runtime.kick() }
  /** Starts the clock, independent of the collaboration switch, and then looks at members that stopped on an exhausted quota while the Hub was down. */
  async startSchedules() {
    await this.reconcileRestoredNetwork()
    const { schedules, db, operations } = await this.get()
    if (!schedules) return
    await startClockThenRecover(schedules.runtime, this.moduleEnabled("agents") ? createFleetRecovery(db, operations.usage, operations.fleet, operations.usageNotices, operations.teams ? { restart: input => operations.teams!.continueMemberFresh(input.member_id, input.generation) } : undefined) : undefined)
  }
  /**
   * Native copies that can be restored while the memory is waiting for an import. The SnapshotStore used here
   * never opens the SQLite: it lists and stages files, and the restore is applied by the startup recovery.
   */
  private offlineSnapshots(): SnapshotStore {
    let migrating = false
    try { migrating = needsMigration(this.directory, this.vault) } catch (error) {
      // Only auxiliary files, or a name that is not a regular file: a typed conflict, and the files stay.
      throw new MemoryError(409, error instanceof Error ? error.message : "La carpeta de datos está en conflicto", false, (error as { code?: string }).code ?? "legacy_import_conflict")
    }
    if (!migrating) throw new MemoryError(409, "La memoria local está disponible: no hace falta restaurar desde acá.", false, "restore_not_needed")
    return new SnapshotStore(this.directory, this.vault, { hubDatabase: process.env.AGENTHUB_DATABASE_PATH, appVersion: "1.0.2", desktopRecordings: process.env.AGENTHUB_RECORDINGS_DIR })
  }
  private async listOffline(snapshots: SnapshotStore) {
    try { return await snapshots.list() } catch {
      throw new MemoryError(409, "No se pudieron leer los respaldos. Revisá la carpeta y volvé a intentar.", false, "restore_list_failed")
    }
  }
  /** Every native copy with its verification result, newest first; the interface offers the latest verified one. */
  async offlineBackups() {
    const items = await this.listOffline(this.offlineSnapshots())
    return items.filter(backup => backup.header_valid).sort((a, b) => b.created_at.localeCompare(a.created_at))
      .map(backup => ({ id: backup.id, created_at: backup.created_at, bytes: backup.bytes, verified: backup.verified }))
  }
  /**
   * Restore, decided under the data exclusive at this moment: still no memory.sqlite and no auxiliary files,
   * no activity of another importer, and the copy verified. Every refusal is a 409 with its type.
   */
  async prepareOfflineRestore(backupId: string) {
    const snapshots = this.offlineSnapshots()
    let release: (() => Promise<void>) | null = null
    try { release = await acquireFileLocks([databaseFile(this.directory)], { timeoutMs: 15_000 }) } catch {
      throw new MemoryError(409, "La carpeta de datos está en uso; esperá unos segundos y volvé a intentar.", false, "memory_busy")
    }
    let path: string
    try {
      let state: string
      try { state = inspectDataFile(this.directory) } catch (error) { throw new MemoryError(409, error instanceof Error ? error.message : "Conflicto en la carpeta de datos", false, (error as { code?: string }).code ?? "legacy_import_conflict") }
      if (state === "database") throw new MemoryError(409, "La memoria local ya existe: no se restaura encima.", false, "memory_present")
      if (migrationBlockers(this.directory).length) throw new MemoryError(409, "Hay otra importación en curso o no se pudo comprobar. Cerrá la versión anterior de Agent Hub y esperá unos minutos.", false, "migration_activity")
      const backup = (await this.listOffline(snapshots)).find(item => item.id === backupId && item.verified)
      if (!backup?.header_valid || !backup.verified) throw new MemoryError(409, "El respaldo no se pudo verificar.", false, "restore_backup_invalid")
      path = backup.path
    } finally { await release().catch(() => undefined) }
    // The same checks run again under the exclusive SnapshotStore takes, right before it writes anything.
    const precondition = () => {
      let state: string
      try { state = inspectDataFile(this.directory) } catch (error) { throw new MemoryError(409, error instanceof Error ? error.message : "Conflicto en la carpeta de datos", false, (error as { code?: string }).code ?? "memory_aux_present") }
      if (state === "database") throw new MemoryError(409, "La memoria local ya existe: no se restaura encima.", false, "memory_present")
      if (migrationBlockers(this.directory).length) throw new MemoryError(409, "Hay otra importación en curso o no se pudo comprobar. Cerrá la versión anterior de Agent Hub y esperá unos minutos.", false, "migration_activity")
    }
    try { return await snapshots.prepareRestore(path, { precondition, expectedId: backupId }) } catch (error) {
      if (error instanceof MemoryError) throw error
      throw new MemoryError(409, error instanceof Error ? error.message : "No se pudo preparar la restauración", false, "restore_backup_invalid")
    }
  }
  /** Publishes the surviving sealed copy now. Every refusal is a 409 with its type, never a 500. */
  async recoverSurvivingCopy(): Promise<void> {
    try { await recoverSurvivingCopy(this.directory) } catch (error) {
      const code = (error as { code?: string }).code ?? "legacy_copy_conflict"
      throw new MemoryError(409, error instanceof Error ? error.message : "No se pudo recuperar la copia importada", false, code)
    }
  }
  async status() {
    const restoreWarnings = visibleRestoreWarnings(this.directory)
    const configuration = { database_configured: true, google_client_configured: this.vault.has("google-client"),
      deepseek_configured: this.vault.has("deepseek"), google_redirect_url: this.google.redirectUrl }
    let migrating: boolean
    try { migrating = needsMigration(this.directory, this.vault) } catch (error) {
      const code = (error as { code?: string }).code
      return { ready: false, state: "unavailable" as const, ...configuration, counts: {}, pending_jobs: 0,
        ai: defaultAI, ...(code ? { code } : {}),
        detail: error instanceof Error ? error.message : "La memoria local no está disponible",
        warnings: restoreWarnings, restore_warnings: restoreWarnings }
    }
    if (migrating) {
      const migration = migrationDiagnosis(this.directory)
      return { ready: false, state: migration?.state === "failed" ? "migration_pending" as const : "migrating" as const, ...configuration, counts: {}, pending_jobs: 0,
        ai: defaultAI, migration, detail: migration?.state === "failed" ? migration.error : "La memoria se está migrando a su nuevo formato", warnings: restoreWarnings, restore_warnings: restoreWarnings }
    }
    try {
      const { db } = await this.get()
      const [integrity] = await db.query<{ detail: string }>(`SELECT json_extract(value,'$.detail') AS detail FROM settings
        WHERE key=$1 AND json_extract(value,'$.state')='failed'`, [MIGRATION_QUICK_CHECK_SETTING])
      const counts = await db.query("SELECT kind,count(*) AS count FROM entities GROUP BY kind")
      const loop = this.jobs?.status()
      const worker = { ...((await db.query("SELECT value FROM settings WHERE key='worker'"))[0]?.value ?? {}),
        state: loop?.state ?? "stopped", running_jobs: loop?.running_jobs ?? 0, next_wake_at: loop?.next_wake_at ?? null,
        last_schedule_at: loop?.last_schedule_at ?? null, last_claim_at: loop?.last_claim_at ?? null,
        last_error: loop?.last_error ?? null }
      const [sources] = await db.query('SELECT count(*) AS count,max(synced_at) AS last_import FROM sources')
      const [pending] = await db.query("SELECT count(*) AS count FROM jobs WHERE state IN ('queued','running','waiting')")
      const defaults = await this.defaults.status()
      return { ready: true, state: "ready" as const, ...configuration, ...(integrity ? { code: "memory_quick_check_failed", detail: integrity.detail } : {}), counts: Object.fromEntries(counts.map(r => [r.kind, r.count])), sources, pending_jobs: pending?.count ?? 0,
        worker, ai: selectedAI(await this.aiSettings(), defaults), defaults, warnings: restoreWarnings, restore_warnings: restoreWarnings }
    } catch (error) {
      if ((error as { code?: string }).code === "restart_required") throw error
      return { ready: false, state: "unavailable" as const, ...configuration, counts: {}, pending_jobs: 0, ai: defaultAI,
        ...(error instanceof MemoryError && error.code ? { code: error.code } : {}),
        detail: error instanceof MemoryError ? error.message : "La memoria local no está disponible", warnings: restoreWarnings, restore_warnings: restoreWarnings }
    }
  }
  /** Explicit, idempotent acknowledgement for restore warnings (). */
  acknowledgeRestoreWarnings(ids: readonly string[]): { acknowledged: string[]; already_acknowledged: string[] } {
    return ackRestoreWarnings(this.directory, ids)
  }
  async aiSettings(): Promise<AIConfig> {
    const { db } = await this.get()
    const row = (await db.query("SELECT value FROM settings WHERE key='ai'"))[0]
    return { ...defaultAI, ...row?.value }
  }
  async saveAI(raw: unknown, signal?: AbortSignal) {
    const config = parse(aiConfigSchema, raw)
    // Choosing the integrated model before its download finishes keeps the current engine; MemoryDefaults switches and reindexes once it is ready.
    const deferred = config.embeddings_enabled && config.embedding_model === NATIVE_EMBEDDING_MODEL && !this.nativeEmbeddings.installed()
    localUrl(config.ollama_url)
    check(new URL(config.ollama_url).protocol === 'http:' || new URL(config.ollama_url).protocol === 'https:', 'URL de Ollama inválida')
    if (config.extraction === 'opencode' && config.remote_processing_enabled) {
      await this.openCode.test(config.extraction_model, signal, config.extraction_reasoning_effort)
    }
    if (isExtractionCli(config.extraction) && config.remote_processing_enabled) await this.cliExtraction.test(config.extraction, config.extraction_model, signal, config.extraction_reasoning_effort)
    signal?.throwIfAborted()
    const { db } = await this.get()
    await db.transaction(async sql => {
      const previous = (await sql.query("SELECT value FROM settings WHERE key='ai'"))[0]?.value
      const stored = deferred ? { ...config, embedding_model: previous?.embedding_model ?? config.embedding_model, embeddings_enabled: previous?.embeddings_enabled ?? false } : config
      const changedEmbedding = !!previous && (previous.embedding_model !== stored.embedding_model || previous.embeddings_enabled !== stored.embeddings_enabled)
      if (deferred) {
        await sql.query(`INSERT INTO settings(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET value=json_set(value,'$.target',$3,'$.embedding_state','pending')`,
          [DEFAULTS_KEY, JSON.stringify({ target: NATIVE_EMBEDDING_MODEL, embedding_state: 'pending', previous_ai: previous ?? null, provider_state: 'preserved' }), NATIVE_EMBEDDING_MODEL])
      } else if (changedEmbedding || config.embedding_model !== NATIVE_EMBEDDING_MODEL) {
        await sql.query("UPDATE settings SET value=json_set(value,'$.embedding_state','custom') WHERE key=$1", [DEFAULTS_KEY])
      }
      await sql.query("UPDATE settings SET value=json_set(value,'$.provider_state','preserved') WHERE key=$1", [DEFAULTS_KEY])
      await sql.query("INSERT INTO settings(key,value) VALUES('ai',$1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [JSON.stringify(stored)])
    })
    this.jobs?.kick()
    if (deferred) void this.defaults.tick().catch(() => {})
    return config
  }
  async closeResidentTeams() {
    const current = this.current ?? await this.initializing?.catch(() => null)
    if (!current && (restoreStateBlock(databaseFile(this.directory)) || needsMigration(this.directory, this.vault))) return
    await (current ?? await this.get()).operations.teams?.closeResidentTeams()
  }
  async suspendFleet() { await this.initializing?.catch(() => null); await this.current?.operations.fleet?.suspend?.() }
  async wakeFleet(sessionId:string,text:string) {
    const fleet=(await this.get()).operations.fleet
    return fleet instanceof HubTeamRuntime ? fleet.wake(sessionId,text) : false
  }
  async fleetReadiness(sessionId:string) {
    const fleet=(await this.get()).operations.fleet
    return fleet instanceof HubTeamRuntime ? fleet.readiness(sessionId) : 'unowned' as const
  }
  async fleetLiveCount() {
    const fleet=(await this.get()).operations.fleet
    return fleet instanceof HubTeamRuntime ? fleet.liveCount() : 0
  }
  /** Mirrors the gate into `settings` so the in-process job loop refuses claims inside the statement that would take a job. */
  private async publishAdmission(state: { token: string; until: number } | null): Promise<void> {
    const db = this.admissionDb ?? (await this.get()).db
    if (state) await db.query("INSERT INTO settings(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [ADMISSION_SETTING, JSON.stringify(state)])
    else await db.query("DELETE FROM settings WHERE key=$1", [ADMISSION_SETTING])
    this.jobs?.kick()
  }
  /**
   * Work a stop would lose or repeat, outside the MCP path. Conservative on purpose: every `running` job counts (a lease can
   * lapse during a macOS sleep while the job still runs), live Hub workers are the union of children and launches in
   * preparation, and schedule runs and periodic dispatch count while claimed or in progress.
   */
  async nonMcpBlockers(excludeBackup = false): Promise<{ fleet_live: number; jobs_nonresumable: number }> {
    // The worker must already refuse claims before any counter is read; a failed publication rejects (blockers_unknown).
    await this.admission.flush()
    const { db, schedules } = await this.get()
    const count = async (sql: string) => Number((await db.query<{ n: number | string }>(sql))[0]?.n ?? 0)
    const jobs = await count("SELECT COUNT(*) AS n FROM jobs WHERE state='running'")
    const runs = await count("SELECT COUNT(*) AS n FROM schedule_runs WHERE state='running'")
    const busy = schedules?.runtime.busy() ?? { runs: 0, periodic: 0 }
    const tracked = this.admission.active() - (excludeBackup ? this.admission.active("backup") : 0)
    return { fleet_live: await this.fleetLiveCount(), jobs_nonresumable: jobs + Math.max(runs, busy.runs) + busy.periodic + Math.max(0, tracked) }
  }
  private async withDeadline<T>(work: Promise<T>, deadline: number): Promise<T> {
    const remaining = Math.max(1, deadline - Date.now())
    let timer: ReturnType<typeof setTimeout> | undefined
    try {
      return await Promise.race([
        work,
        new Promise<never>((_, reject) => { timer = setTimeout(() => reject(new Error("backup_barrier_timeout")), remaining); timer.unref?.() }),
      ])
    } finally { clearTimeout(timer) }
  }
  /** Pauses admissions and waits until the registered writers confirm quiescence; returns a resume function. */
  private async snapshotBarrier(requireFleetIdle = true): Promise<() => Promise<void>> {
    const deadline = Date.now() + 3000
    const token = this.admission.close()
    let networkPaused = false
    const resume = async () => {
      if (networkPaused) await this.current?.network.resume().catch(() => undefined)
      await this.admission.reopenConfirmed(token).catch(() => undefined)
    }
    try {
      await this.withDeadline(this.admission.flush(), deadline)
      if (this.current?.operations.sharingEnabled()) {
        await this.withDeadline(this.current.network.stop(), deadline)
        networkPaused = true
      }
      while (Date.now() < deadline) {
        await this.withDeadline(this.current?.schedules?.runtime.idle() ?? Promise.resolve(), deadline)
        const blockers = await this.withDeadline(this.nonMcpBlockers(true), deadline)
        if ((!requireFleetIdle || blockers.fleet_live === 0) && blockers.jobs_nonresumable === 0) return resume
        await new Promise(resolve => setTimeout(resolve, 50))
      }
    } catch (error) {
      await resume()
      throw error
    }
    await resume()
    throw new Error("backup_barrier_timeout")
  }
  async createSnapshot(options: { method?: "vacuum" | "backup"; barrier?: () => Promise<() => Promise<void>>; requireFleetIdle?: boolean; reason?: string } = {}): Promise<SnapshotReceipt> {
    const current = await this.get()
    return current.snapshots.create({ ...options, barrier: options.barrier ?? (() => this.snapshotBarrier(options.requireFleetIdle ?? true)) })
  }
  async prepareSnapshotRestore(path: string, options: { allowUnauthenticated?: boolean } = {}): Promise<{ restart_required: true; generation: string; staging: string }> {
    const current = await this.get()
    return current.snapshots.prepareRestore(path, options)
  }
  async listSnapshots() {
    const current = await this.get()
    return current.snapshots.list()
  }
  async fleetActivityAt(sessionId:string) {
    const fleet=(await this.get()).operations.fleet
    return fleet instanceof HubTeamRuntime ? fleet.activityAt(sessionId) : undefined
  }
  async fleetActivity(sessionId: string, after = 0): Promise<FleetActivity> {
    const { operations, db } = await this.get()
    check((await db.query('SELECT id FROM chat_sessions WHERE id=$1', [sessionId]))[0], 'Sesión inexistente.', 404)
    return operations.fleet instanceof HubTeamRuntime ? operations.fleet.activity(sessionId, after) : unavailableActivity()
  }
  async fleetConnected(sessionId:string) {
    const {operations,db}=await this.get()
    const member=(await db.query('SELECT id FROM chat_team_members WHERE session_id=$1',[sessionId]))[0]
    const status=member ? await operations.fleet?.status?.(String(member.id)) : undefined
    return !!status && ['starting','busy','idle','waiting_input'].includes(status.state ?? '')
  }
  private async closeAdmissionDb(): Promise<void> {
    const db = this.admissionDb
    this.admissionDb = null
    if (db) await db.close()
  }

  async close() {
    if (this.maintenanceTimer) { clearTimeout(this.maintenanceTimer); this.maintenanceTimer = null }
    this.jobs?.stop()
    if (this.orchestrationOwner) hubLog(this.directory).event("service", "stop", { pid: process.pid })
    this.defaults.stop()
    await this.initializing?.catch(() => {})
    clearInterval(this.retirementTimer)
    if (this.startupMaintenance) clearTimeout(this.startupMaintenance)
    this.startupMaintenance = null
    const failures: unknown[] = []
    const step = async (action: () => unknown) => { try { await action() } catch (error) { failures.push(error) } }
    const fleetErrors: unknown[] = []
    const closeFleet = async (fleet: { close?: () => Promise<unknown> } | undefined) => {
      const unconfirmed = await fleet?.close?.()
      if (Array.isArray(unconfirmed) && unconfirmed.length) throw Object.assign(new Error("fleet_stop_unconfirmed"), { member_ids: unconfirmed })
    }
    for (let attempt = 0; attempt < 3; attempt++) {
      try { await closeFleet(this.current?.operations.fleet); fleetErrors.length = 0; break } catch (error) { fleetErrors.push(error) }
    }
    await step(() => this.current?.schedules?.runtime.close())
    await step(() => this.media.close())
    await step(() => this.nativeEmbeddings.close())
    await step(() => this.cliExtraction.close())
    await step(() => this.openCode.close())
    await step(() => this.defaults.idle())
    await step(() => this.jobs?.stop())
    await step(() => closeLegacyImportCleanup(this.directory))
    const admission = this.admissionDb
    this.admissionDb = null
    const current = this.current
    this.current = null
    if (current) {
      try { await closeFleet(current.operations.fleet); fleetErrors.length = 0 } catch (error) { fleetErrors.push(error) }
      await step(() => current.operations.closeInterhub())
      await step(() => current.network.stop())
      await step(() => current.db.close())
    }
    if (admission && admission !== current?.db) await step(() => admission.close())
    if (fleetErrors.length) throw fleetErrors[0]
    if (failures.length) throw failures[0]
  }
}
