import { spawn, execFile, type ChildProcessWithoutNullStreams, type SpawnOptionsWithoutStdio } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { accessSync, constants, statSync } from "node:fs"
import { inspectNativeProcess, type NativeProcess } from '@agenthub/gateway'
import { delimiter, isAbsolute, join } from "node:path"
import { hubLog } from "../report.js"
import { FleetActivityBuffer, unavailableActivity, type FleetActivity } from './fleet-activity.js'
import type { AdmissionGate } from "../admission-gate.js"
import { isKiroV3Session, KIRO_V3_ACP_ARGS, KIRO_V3_AUTOPILOT_OPTION, KIRO_V3_EFFORT_OPTION, KIRO_V3_MODEL_OPTION, kiroConfigOption, kiroV3ConfigUpdate } from "../kiro-v3.js"
import { parseCliVersion } from "./resume-capabilities.js"

export type FleetState = 'starting' | 'busy' | 'idle' | 'stopped' | 'failed' | 'unknown' | 'waiting_input'
export type FleetRecoveryInstructionState = 'pending' | 'in_progress' | 'confirmed' | 'rejected' | 'uncertain'
export interface FleetCleanupAttempt { signal:string; result:'sent'|'absent'|'unverified'|'failed'; at:string }
export interface FleetStart {
  id: string
  cli: 'claude_code' | 'codex_cli' | 'kiro'
  cwd: string
  model: string
  effort?: string
  prompt: string
  resume_id?: string
  /** With resume_id, continue in a new native session copied from it instead of reusing the original. */
  fork?: boolean
  /** Resume a Kiro native session without sending a new prompt; pending deliveries stay in the Hub. */
  resume_only?: boolean
  /** Effective launcher environment; binary resolution must use this same env. */
  env?: NodeJS.ProcessEnv
  /** Effective launcher path resolved once by the caller; diagnostic only, never used to execute. */
  binary_path?: string
  /** Starts a Claude child without the connectors of the user's claude.ai account; set for members that run derived, approved plans. */
  isolate_connectors?: boolean
}
/** No prompts, transcripts, command output or CLI error text. Native questions are explicitly structured. */
export interface FleetQuestion {
  id: string
  header: string
  question: string
  options?: Array<{ label: string; description: string }> | null
  isOther?: boolean
  isSecret?: boolean
}
export interface FleetPendingQuestion { id: string; questions: FleetQuestion[] }
/** Codex reports the exhausted quota in turn.error.codexErrorInfo; rateLimitExceeded is a transient limit and stays generic. */
export type FleetErrorCause = 'quota_exhausted'
export type FleetQuestionAnswers = Record<string, { answers: string[] }>
export interface FleetStatus {
  id: string
  cli: FleetStart['cli']
  state: FleetState
  cwd: string
  model: string
  effort?: string
  native_id?: string
  turn_id?: string
  /**
   * Identity of the owned child, persisted with the runtime so a restarted Hub can tell its orphan from a reused PID.
   * process_started comes from inspectNativeProcess; a value stored in another format never matches and the process stays unverified.
   */
  pid?: number
  process_started?: string
  error_code?: string
  /** Set only with protocol evidence of the CLI itself; absent means the failure is generic. */
  error_cause?: FleetErrorCause
  error_evidence?: 'protocol'
  /** Current RPC/phase, ACP error code and sanitized process diagnostics for the generation. */
  phase?: string
  phase_started_at?: string
  acp_error_code?: number
  stderr_category?: string
  started_at?: string
  failed_at?: string
  exit_at?: string
  exit_code?: number | null
  exit_signal?: string | null
  hub_signal?: string | null
  hub_signal_at?: string
  binary_path?: string
  binary_version?: string
  recovery_state?: 'auth_required_mid_turn' | 'auth_required_load' | 'load_failed' | 'resumed_same_session' | 'resume_unsupported' | 'recovery_instruction_failed'
  /** One recovery instruction has been delivered and confirmed for this generation. */
  recovery_instruction_sent?: boolean
  /** Recovery dispatch state for this generation; only 'confirmed' sets recovery_instruction_sent. */
  recovery_instruction_state?: FleetRecoveryInstructionState
  /** Turn reserved for the recovery instruction, so another delivery cannot take it. */
  recovery_instruction_turn_id?: string
  /** Outcome of owned-process cleanup. Absent while it has not run; never 'complete' when identity was uncertain. */
  cleanup_state?: 'complete' | 'uncertain'
  cleanup_error?: string
  cleanup_attempts?: FleetCleanupAttempt[]
  /** Durable final event already written for this generation. */
  final_logged_at?: string
  questions?: FleetPendingQuestion[]
}
export type FleetEvent = FleetStatus
export type FleetLauncherOptions = SpawnOptionsWithoutStdio & {
  /** Diagnostic path only; production launchers must execute the command argument to preserve OS launcher semantics. */
  binaryPath?: string
}
/** True while a recovery instruction owns the generation and normal deliveries must wait. */
export function recoveryInstructionReserved(status: Pick<FleetStatus,'recovery_instruction_state'> | undefined): boolean {
  return status?.recovery_instruction_state !== undefined && status.recovery_instruction_state !== 'confirmed'
}
export interface FleetProcessOptions {
  launcher?: (command: string, args: string[], options: FleetLauncherOptions) => ChildProcessWithoutNullStreams
  onEvent?: (event: FleetEvent) => void | Promise<void>
  requestTimeoutMs?: number
  shutdownTimeoutMs?: number
  /** Effective CLI launcher path for diagnostics; production resolves it from the child env. */
  binaryPath?: string
  /** Process inspection/control seams for verification tests; production uses native process inspection. */
  processIdentity?: (pid: number) => Promise<NativeProcess | null | undefined>
  processGroupMembers?: (pgid: number) => Promise<number[] | undefined>
  signalProcessGroup?: (pgid: number, signal: NodeJS.Signals) => void
  killProcessTree?: (pid: number) => Promise<boolean>
  /** Side observer of a Kiro session's `session_info_update` during a turn. It must never throw into the protocol. */
  onKiroSessionInfo?: (info: { id: string; native_id: string; model: string; update: Packet; seq: number; at: string }) => void
  /** Closed during a silent update: launches and resumes are refused at the outer edge (HubTeamRuntime). */
  admission?: AdmissionGate
}
const FORK_SESSION_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i
/** Codex's first thread may finish account and workspace setup before answering; turn RPCs keep the shorter timeout. */
const CODEX_STARTUP_TIMEOUT_MS = 90_000
type Packet = Record<string, any>
const codexCause = (error: Packet | null | undefined): FleetErrorCause | undefined => error?.codexErrorInfo === 'usageLimitExceeded' ? 'quota_exhausted' : undefined
type Pending = { resolve: (value: Packet) => void; reject: (error: Error) => void; timer: ReturnType<typeof setTimeout> }

/** Resolves the executable exactly as the child spawn will, for failure diagnostics only. */
function executableFile(path: string): boolean {
  try { accessSync(path, constants.X_OK); return statSync(path).isFile() } catch { return false }
}

export function resolveExecutable(command: string, env: NodeJS.ProcessEnv): string | undefined {
  const windows = process.platform === "win32"
  const extensions = windows ? (env.PATHEXT || ".COM;.EXE;.BAT;.CMD").split(";").filter(Boolean) : [""]
  const names = windows && !extensions.some(extension => command.toLowerCase().endsWith(extension.toLowerCase()))
    ? extensions.map(extension => command + extension)
    : [command]
  if (isAbsolute(command)) return names.find(executableFile)
  for (const raw of (env.PATH ?? env.Path ?? "").split(delimiter)) {
    const directory = raw.replace(/^"|"$/g, "")
    if (!directory) continue
    const found = names.map(name => join(directory, name)).find(executableFile)
    if (found) return found
  }
  return undefined
}

/** Lists PIDs in a POSIX process group. undefined means the group could not be inspected. */
function processGroupMembers(pgid:number):Promise<number[]|undefined> {
  if(process.platform==='win32')return Promise.resolve(undefined)
  return new Promise(resolve=>{
    execFile('ps',['-eo','pid=,pgid='],{timeout:1000,maxBuffer:1024*1024,env:{...process.env,LC_ALL:'C'}},(error,stdout)=>{
      if(error)return resolve(undefined)
      const members=String(stdout).split('\n').map(line=>/^\s*(\d+)\s+(\d+)\s*$/.exec(line)).filter((match):match is RegExpExecArray=>Boolean(match))
        .filter(match=>Number(match[2])===pgid).map(match=>Number(match[1])).filter(pid=>Number.isSafeInteger(pid)&&pid>0)
      resolve(members)
    })
  })
}
function killProcessTree(pid:number):Promise<boolean> {
  return new Promise(resolve=>{
    execFile('taskkill',['/PID',String(pid),'/T','/F'],{timeout:5_000,windowsHide:true},error=>resolve(!error))
  })
}

/** Version is best-effort: an absent or unresponsive binary must not hide the phase that failed. */
function executableVersion(path: string, env: NodeJS.ProcessEnv): Promise<string | undefined> {
  return new Promise(resolve => {
    const done = (error: Error | null, stdout: string) => resolve(error ? undefined : parseCliVersion(stdout))
    const options = { env, timeout: 5_000, windowsHide: true, encoding: "utf8" as const }
    if (process.platform === "win32" && /\.(?:cmd|bat)$/i.test(path)) {
      execFile(env.ComSpec ?? "cmd.exe", ["/d", "/s", "/c", `"${path}" --version`], { ...options, windowsVerbatimArguments: true }, done)
    } else execFile(path, ["--version"], options, done)
  })
}

/** Only a category is retained: raw stderr may contain prompts, credentials or tokens. */
function stderrCategory(chunk: string): string | undefined {
  const text = chunk.toLowerCase()
  if (/\b(auth(?:entication|orization)?|login|log in|sign in|credential|unauthorized|token expired)\b/.test(text)) return "auth"
  if (/enotfound|econnrefused|econnreset|etimedout|network|dns/.test(text)) return "network"
  if (/eacces|eperm|permission denied|operation not permitted/.test(text)) return "permission"
  if (/out of memory|sigsegv|sigtrap|segmentation fault|fatal error|abort/.test(text)) return "crash"
  return undefined
}

function setPhase(s: Session, phase: string) {
  s.status.phase = phase
  s.status.phase_started_at = new Date().toISOString()
}
type PendingQuestion = {
  value: FleetPendingQuestion
  rpcId: string | number
  turnId: string
  blocking: boolean
  answering: boolean
  claudeInput?: Packet
}
type Session = {
  status: FleetStatus
  activity: FleetActivityBuffer
  claudeMessageId?: string
  acpSegment: number
  child: ChildProcessWithoutNullStreams
  closed: Promise<void>
  exited: boolean
  stopping: boolean
  seq: number
  pending: Map<number, Pending>
  questions: Map<string, PendingQuestion>
  expectedNative: string | undefined
  forkOf: string | undefined
  ready: { resolve: () => void; reject: (error: Error) => void } | undefined
  submitting: boolean
  completedTurns: Set<string>
  eventQueue: Promise<void>
  cleanup: Promise<void> | undefined
  /** v3 Kiro sessions leave tool trust to the client: the fleet answers its own session's prompts as --trust-all-tools would. */
  kiroTrustAll?: boolean
  kiroInfoSeq?: number
  kiroStartupOptions?: Map<string, unknown[]>
  /** Resolved at launch; diagnostics must not re-resolve a different PATH later. */
  binaryPath?: string | undefined
  binaryVersion?: Promise<string | undefined> | undefined
  /** Birth identities observed for members of the owned process group, retained until cleanup finishes. */
  processIdentities: Map<number,string>
  /** Exit evidence is published once, after the version probe resolves. */
  exitObserved?: boolean
  exitCompletion?: Promise<void>
}

/** Owns only children launched by this manager. Prompts, transcripts and CLI output are never logged; only structured launch failures are. */
export class FleetProcessManager {
  private sessions = new Map<string, Session>()
  private closing = false
  private starting = new Set<string>()
  constructor(readonly directory: string, private options: FleetProcessOptions = {}) {}

  /** Children this manager launched that are still running, plus launches in progress. */
  liveIds(): Set<string> {
    const ids = new Set(this.starting)
    for (const [id, session] of this.sessions) if (this.live(session)) ids.add(id)
    return ids
  }
  liveCount(): number { return this.liveIds().size }
  status(id: string): FleetStatus | undefined {
    const value = this.sessions.get(id)?.status
    return value ? this.snapshot(value) : undefined
  }
  /** Called only by the owner-authenticated human HTTP route. */
  /** Last assistant or tool output of the turn in progress, never its content. Undefined outside a busy turn. */
  activityAt(id: string): { at: string; turn_id: string } | undefined {
    const s = this.sessions.get(id)
    const at = s?.activity.lastWorkAt, turn = s?.status.turn_id
    return s && at !== undefined && turn && s.status.state === 'busy' ? { at: new Date(at).toISOString(), turn_id: turn } : undefined
  }
  /** Output evidence belongs to one turn: a different turn id starts with none. */
  private setTurn(s: Session, turnId: string) {
    if (s.status.turn_id !== turnId) s.activity.lastWorkAt = undefined
    s.status.turn_id = turnId
  }
  activity(id: string, after = 0): FleetActivity {
    const s = this.sessions.get(id)
    return s ? s.activity.read(s.status.state, after) : unavailableActivity()
  }
  /** True only for a child this manager launched whose exit was observed; a restarted Hub has no such evidence. */
  exitConfirmed(id: string): boolean {
    const s = this.sessions.get(id)
    return Boolean(s && s.exited && ['failed', 'stopped'].includes(s.status.state))
  }
  list(): FleetStatus[] { return [...this.sessions.values()].map(s => this.snapshot(s.status)) }

  private snapshot(value: FleetStatus): FleetStatus {
    return { ...value, ...(value.questions ? { questions: structuredClone(value.questions) } : {}) }
  }
  private publish(s: Session, state: FleetState, error_code?: string, cause?: FleetErrorCause) {
    if (this.sessions.get(s.status.id) !== s) return
    s.status.state = state
    if (error_code) s.status.error_code = error_code
    else delete s.status.error_code
    if (error_code && cause) { s.status.error_cause = cause; s.status.error_evidence = 'protocol' }
    else { delete s.status.error_cause; delete s.status.error_evidence }
    const event = this.snapshot(s.status)
    // Serialize writes so a slow busy callback cannot overwrite a later idle callback.
    s.eventQueue = s.eventQueue.then(() => this.options.onEvent?.(event)).then(() => {}, () => {
      // Persistence failure cannot produce an unhandled rejection or claim healthy work.
      this.fail(s, 'fleet_event_delivery_failed')
    })
  }
  /** A stop whose exit was unconfirmed published 'unknown'; a later close confirms it. */
  private settleLateExit(s: Session) {
    if (s.stopping && s.status.state === 'unknown' && this.sessions.get(s.status.id) === s) this.publish(s, 'stopped')
  }
  private live(s: Session) {
    return this.sessions.get(s.status.id) === s && !s.exited && !s.stopping && !['failed', 'stopped'].includes(s.status.state)
  }
  private write(s: Session, packet: Packet) {
    if (!this.live(s) || !s.child.stdin.writable) throw new Error('fleet_process_unavailable')
    s.child.stdin.write(JSON.stringify(packet) + '\n')
  }
  /** timeoutMs=0 waits for the native reply; an ACP prompt only answers when its turn ends. */
  private request(s: Session, method: string, params: Packet, timeoutMs = this.options.requestTimeoutMs ?? 30_000): Promise<Packet> {
    const id = ++s.seq
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        s.pending.delete(id)
        reject(new Error('fleet_protocol_timeout'))
      }, timeoutMs || 2_147_483_647)
      s.pending.set(id, { resolve, reject, timer })
      try { this.write(s, { jsonrpc: '2.0', id, method, params }) }
      catch (error) { clearTimeout(timer); s.pending.delete(id); reject(error) }
    })
  }
  private rejectPending(s: Session, code: string) {
    for (const p of s.pending.values()) { clearTimeout(p.timer); p.reject(new Error(code)) }
    s.pending.clear()
    s.ready?.reject(new Error(code)); s.ready = undefined
  }
  /** Records child exit evidence once per generation, then publishes the durable final snapshot. */
  private observeExit(s: Session, code: number | null, signal: NodeJS.Signals | null): Promise<void> {
    if (s.exitCompletion) return s.exitCompletion
    s.exitObserved = true
    s.exitCompletion = (async () => {
      const first = !s.status.exit_at
      s.exited = true
      if (first) {
        s.status.exit_at = new Date().toISOString()
        s.status.exit_code = code
        s.status.exit_signal = signal
      }
      const wasFailed = s.status.state === 'failed'
      if (!s.stopping && !wasFailed) this.fail(s, 'fleet_process_exited')
      if (s.binaryVersion) {
        const version = await s.binaryVersion
        if (version) s.status.binary_version = version
      }
      // The final generation snapshot carries exit, signal and binary version even when failure preceded the exit.
      if (first) this.publish(s, s.status.state, s.status.error_code, s.status.error_cause)
      await s.eventQueue
    })()
    return s.exitCompletion
  }
  private fail(s: Session, code: string, cause?: FleetErrorCause) {
    if (this.sessions.get(s.status.id) !== s || s.stopping || s.status.state === 'failed') return
    this.clearQuestions(s)
    s.status.failed_at = new Date().toISOString()
    if (code === "fleet_kiro_auth_required") s.status.recovery_state = "auth_required_mid_turn"
    else if (code === "fleet_kiro_auth_required_load") s.status.recovery_state = "auth_required_load"
    this.publish(s, 'failed', code, cause)
    this.rejectPending(s, code)
    void this.terminate(s)
  }
  private receive(s: Session, packet: Packet) {
    if (!this.live(s)) return
    if (s.status.cli === 'claude_code') {
      if (packet.session_id === s.status.native_id && s.status.native_id) this.observeClaude(s, packet)
      if (packet.type === 'control_request' && packet.request?.subtype === 'can_use_tool') {
        if (packet.request.tool_name === 'AskUserQuestion') this.registerQuestions(s, packet, true)
        else this.write(s, { type: 'control_response', response: { subtype: 'success', request_id: packet.request_id,
          response: { behavior: 'deny', message: 'Unsupported interactive fleet request' } } })
        return
      }
      if (packet.type === 'control_request') {
        this.write(s, { type: 'control_response', response: { subtype: 'error', request_id: packet.request_id, error: 'Unsupported fleet control request' } })
        return
      }
      if (packet.type === 'control_cancel_request') { this.cancelQuestion(s, packet.request_id); return }
      if (packet.type === 'system' && packet.subtype === 'init') {
        // A fork learns its new native ID here: once, different from its source, and fixed for every later packet and message.
        const identity = s.expectedNative ? packet.session_id === s.expectedNative
          : s.forkOf !== undefined && packet.session_id !== s.forkOf && FORK_SESSION_ID.test(packet.session_id ?? '')
        if (typeof packet.session_id !== 'string' || !identity) {
          this.fail(s, 'fleet_session_mismatch'); return
        }
        s.expectedNative = packet.session_id
        s.status.native_id = packet.session_id
        this.publish(s, 'busy')
        s.ready?.resolve(); s.ready = undefined
      } else if (packet.type === 'result') {
        if (packet.session_id !== s.status.native_id || !s.status.native_id) {
          this.fail(s, 'fleet_session_mismatch'); return
        }
        if (typeof packet.uuid === 'string') {
          if (s.completedTurns.has(packet.uuid)) return
          s.completedTurns.add(packet.uuid)
          if (s.completedTurns.size > 256) s.completedTurns.delete(s.completedTurns.values().next().value!)
        }
        if (!['busy', 'waiting_input'].includes(s.status.state)) return
        this.clearQuestions(s)
        delete s.status.turn_id
        if (packet.is_error || packet.subtype !== 'success') this.fail(s, 'fleet_turn_failed')
        else this.publish(s, 'idle')
      }
      return
    }
    if (s.status.cli === 'kiro') { this.receiveAcp(s, packet); return }
    if (packet.id !== undefined && !packet.method) {
      const pending = s.pending.get(packet.id)
      if (!pending) return
      clearTimeout(pending.timer); s.pending.delete(packet.id)
      if (packet.error) pending.reject(new Error('fleet_rpc_error'))
      else pending.resolve(packet.result ?? {})
      return
    }
    if (packet.id !== undefined && packet.method) {
      if (packet.method === 'item/tool/requestUserInput') { this.registerQuestions(s, packet, false); return }
      // Never grant unexpected server requests, even in a fully authorized child.
      this.write(s, { id: packet.id, error: { code: -32601, message: 'Unsupported fleet client request' } })
      this.fail(s, 'fleet_unexpected_server_request')
      return
    }
    const params = packet.params ?? {}
    if (params.threadId !== s.status.native_id || !s.status.native_id) return
    this.observeCodex(s, packet)
    if (packet.method === 'serverRequest/resolved') { this.cancelQuestion(s, params.requestId); return }
    if (packet.method === 'turn/started' && typeof params.turn?.id === 'string') {
      if (s.completedTurns.has(params.turn.id)) return
      if (!s.submitting && s.status.turn_id !== params.turn.id) return
      this.setTurn(s, params.turn.id)
      this.refreshQuestions(s)
    }
    if (packet.method === 'turn/completed' && params.turn?.id === s.status.turn_id) {
      const turn = params.turn
      s.completedTurns.add(turn.id)
      if (s.completedTurns.size > 256) s.completedTurns.delete(s.completedTurns.values().next().value!)
      this.clearQuestions(s)
      delete s.status.turn_id
      if (turn.status === 'completed' || turn.status === 'interrupted') this.publish(s, 'idle')
      else this.fail(s, turn.status === 'failed' ? 'fleet_turn_failed' : 'fleet_invalid_turn_status', turn.status === 'failed' ? codexCause(turn.error) : undefined)
    }
    if (packet.method === 'error' && params.willRetry === false) this.fail(s, 'fleet_turn_failed', codexCause(params.error))
  }

  private receiveAcp(s: Session, packet: Packet) {
    if (packet.id !== undefined && !packet.method) {
      const pending = s.pending.get(packet.id)
      if (!pending) return
      clearTimeout(pending.timer); s.pending.delete(packet.id)
      if (packet.error) {
        if (typeof packet.error.code === "number") s.status.acp_error_code = packet.error.code
        const authCode = s.status.phase === "session/load" ? "fleet_kiro_auth_required_load" : "fleet_kiro_auth_required"
        pending.reject(new Error(s.kiroTrustAll && packet.error.code === -32000 ? authCode : "fleet_rpc_error"))
      } else pending.resolve(packet.result ?? {})
      return
    }
    if (packet.id !== undefined && packet.method) {
      // Legacy members start with --trust-all-tools, so a remaining prompt is outside the plan and is never granted.
      // The v3 engine has no such flag: Kiro's own client grants each prompt of a --trust-all-tools session, and so does
      // the fleet, once and only for its own session, so no permanent rule is written into the user's Kiro settings.
      if (packet.method === 'session/request_permission') {
        const allow = s.kiroTrustAll && s.status.native_id && packet.params?.sessionId === s.status.native_id && Array.isArray(packet.params?.options)
          ? packet.params.options.find((option: Packet) => option?.kind === 'allow_once' && typeof option.optionId === 'string') : undefined
        this.write(s, { jsonrpc: '2.0', id: packet.id, result: { outcome: allow ? { outcome: 'selected', optionId: allow.optionId } : { outcome: 'cancelled' } } })
        return
      }
      this.write(s, { jsonrpc: '2.0', id: packet.id, error: { code: -32601, message: 'Unsupported fleet client request' } })
      // ACP reserves "_" methods for optional extensions; anything else was not advertised by this client.
      if (typeof packet.method !== 'string' || !packet.method.startsWith('_')) this.fail(s, 'fleet_unexpected_server_request')
      return
    }
    if (s.kiroStartupOptions) {
      const update = kiroV3ConfigUpdate(packet)
      if (update && kiroConfigOption(update.configOptions, KIRO_V3_MODEL_OPTION)?.options.length) {
        s.kiroStartupOptions.set(update.sessionId, update.configOptions)
        if (update.sessionId === s.status.native_id) s.ready?.resolve()
      }
    }
    if (packet.method !== 'session/update' || !s.status.native_id || packet.params?.sessionId !== s.status.native_id) return
    this.observeAcp(s, packet.params.update)
  }
  private observeAcp(s: Session, update: Packet | undefined) {
    const turn = s.status.turn_id
    if (!turn || !update) return
    if (update.sessionUpdate === 'session_info_update' && s.status.native_id) {
      // An observer must never break or settle a conversation.
      try { this.options.onKiroSessionInfo?.({ id: s.status.id, native_id: s.status.native_id, model: s.status.model, update, seq: s.kiroInfoSeq = (s.kiroInfoSeq ?? 0) + 1, at: new Date().toISOString() }) } catch { /* telemetry is optional */ }
    }
    if (update.sessionUpdate === 'agent_message_chunk' && update.content?.type === 'text') {
      s.activity.stream(`kiro:${turn}:text:${s.acpSegment}`, 'assistant', update.content.text)
    }
    if (update.sessionUpdate === 'tool_call' && typeof update.toolCallId === 'string') {
      s.acpSegment++
      s.activity.stream(`kiro:${turn}:call:${update.toolCallId}`, 'tool', `${typeof update.title === 'string' ? update.title : 'tool'} ${JSON.stringify(update.rawInput ?? {})}`, true)
    }
    if (update.sessionUpdate === 'tool_call_update' && typeof update.toolCallId === 'string' && ['completed', 'failed'].includes(update.status) && Array.isArray(update.content)) {
      // Explicit text blocks only; diffs and terminals are summarized by their own tool call.
      const text = update.content.filter((block: Packet) => block?.type === 'content' && block.content?.type === 'text' && typeof block.content.text === 'string')
        .map((block: Packet) => block.content.text).join('\n')
      s.activity.stream(`kiro:${turn}:result:${update.toolCallId}`, 'tool', text, true)
    }
  }

  private observeCodex(s: Session, packet: Packet) {
    const before = s.activity.lastWorkAt, turn = packet.params?.turnId
    this.recordCodex(s, packet)
    if (typeof turn === 'string' && s.status.turn_id && turn !== s.status.turn_id) s.activity.lastWorkAt = before
  }
  private recordCodex(s: Session, packet: Packet) {
    const p = packet.params ?? {}, item = p.item
    const key = `${p.turnId ?? s.status.turn_id ?? ''}:${p.itemId ?? item?.id ?? ''}`
    if (packet.method === 'item/agentMessage/delta' && typeof p.itemId === 'string') s.activity.stream(key + ':text', 'assistant', p.delta)
    if (packet.method === 'item/commandExecution/outputDelta' && typeof p.itemId === 'string') s.activity.stream(key + ':output', 'tool', p.delta)
    if (!['item/started', 'item/completed'].includes(packet.method) || !item || typeof item.id !== 'string') return
    const final = packet.method === 'item/completed'
    if (item.type === 'agentMessage' && final) s.activity.stream(key + ':text', 'assistant', item.text, true)
    if (item.type === 'commandExecution') {
      s.activity.stream(key + ':command', 'tool', item.command, true)
      if (final) s.activity.stream(key + ':output', 'tool', item.aggregatedOutput, true)
    }
    // Explicit native item fields only; never serialize the surrounding RPC or MCP metadata.
    if (['mcpToolCall', 'dynamicToolCall'].includes(item.type) && typeof item.tool === 'string') {
      const scope = item.type === 'mcpToolCall' ? item.server : item.namespace
      s.activity.stream(key + ':call', 'tool', `${typeof scope === 'string' ? scope + '/' : ''}${item.tool} ${JSON.stringify(item.arguments ?? {})}`, true)
      if (final) {
        const content = item.type === 'mcpToolCall' ? item.result?.content : item.contentItems
        const text = Array.isArray(content) ? content.filter((block: Packet) =>
          block && block.type === (item.type === 'mcpToolCall' ? 'text' : 'inputText') && typeof block.text === 'string')
          .map((block: Packet) => block.text).join('\n') : ''
        s.activity.stream(key + ':result', 'tool', text, true)
      }
    }
    if (item.type === 'fileChange' && final && Array.isArray(item.changes)) {
      const text = item.changes.filter((change: Packet) => change && typeof change.path === 'string' &&
        ['add', 'delete', 'update'].includes(change.kind?.type) && typeof change.diff === 'string')
        .map((change: Packet) => `${change.kind.type} ${change.path}\n${change.diff}`).join('\n')
      s.activity.stream(key + ':files', 'tool', text, true)
    }
    if (item.type === 'webSearch' && final) {
      const action = item.action
      const parts: string[] = []
      if (typeof item.query === 'string') parts.push(item.query)
      if (action?.type === 'search') {
        if (typeof action.query === 'string') parts.push(action.query)
        if (Array.isArray(action.queries)) parts.push(...action.queries.filter((query: unknown): query is string => typeof query === 'string'))
      }
      if (['openPage', 'findInPage'].includes(action?.type) && typeof action.url === 'string') parts.push(action.url)
      if (action?.type === 'findInPage' && typeof action.pattern === 'string') parts.push(action.pattern)
      s.activity.stream(key + ':search', 'tool', `webSearch ${[...new Set(parts)].join('\n')}`, true)
    }
  }
  private observeClaude(s: Session, packet: Packet) {
    if (packet.type === 'stream_event') {
      const event = packet.event
      if (event?.type === 'message_start' && typeof event.message?.id === 'string') s.claudeMessageId = event.message.id
      if (event?.type === 'content_block_delta' && event.delta?.type === 'text_delta' && s.claudeMessageId && Number.isInteger(event.index)) {
        s.activity.stream(`claude:${s.claudeMessageId}:${event.index}`, 'assistant', event.delta.text)
      }
      return
    }
    if (!['assistant', 'user'].includes(packet.type) || !Array.isArray(packet.message?.content)) return
    const messageId = packet.message.id ?? packet.uuid
    if (typeof messageId !== 'string') return
    for (const [index, block] of packet.message.content.entries()) {
      const key = `claude:${messageId}:${index}`
      if (block.type === 'text' && packet.type === 'assistant') s.activity.stream(key, 'assistant', block.text, true)
      if (block.type === 'tool_use' && block.name !== 'AskUserQuestion' && typeof block.name === 'string') {
        s.activity.stream(key, 'tool', `${block.name} ${JSON.stringify(block.input ?? {})}`, true)
      }
      if (block.type === 'tool_result') {
        const content = typeof block.content === 'string' ? block.content : Array.isArray(block.content)
          ? block.content.filter((b: Packet) => b.type === 'text' && typeof b.text === 'string').map((b: Packet) => b.text).join('\n') : ''
        s.activity.stream(key, 'tool', content, true)
      }
    }
  }

  private clearQuestions(s: Session) {
    s.questions.clear()
    s.status.questions = []
  }
  private refreshQuestions(s: Session) {
    s.status.questions = [...s.questions.values()].map(p => structuredClone(p.value))
    this.publish(s, [...s.questions.values()].some(p => p.blocking) ? 'waiting_input' : 'busy')
  }
  private cancelQuestion(s: Session, rpcId: unknown) {
    let changed = false
    for (const [id, question] of s.questions) if (question.rpcId === rpcId) { s.questions.delete(id); changed = true }
    if (changed) this.refreshQuestions(s)
  }
  private registerQuestions(s: Session, packet: Packet, claude: boolean) {
    const raw = claude ? packet.request?.input?.questions : packet.params?.questions
    const rpcId: unknown = claude ? packet.request_id : packet.id
    const turnId = claude ? s.status.turn_id : packet.params?.turnId
    const text = (value: unknown, max: number): value is string => typeof value === 'string' && value.length > 0 && value.length <= max && !/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/.test(value)
    const reject = () => this.write(s, claude
      ? { type: 'control_response', response: { subtype: 'error', request_id: rpcId, error: 'Invalid fleet question request' } }
      : { id: rpcId, error: { code: -32602, message: 'Invalid fleet question request' } })
    if ((!text(rpcId, 512) && !(typeof rpcId === 'number' && Number.isSafeInteger(rpcId))) || !text(turnId, 512) ||
      !s.status.native_id || (!claude && packet.params?.threadId !== s.status.native_id) ||
      (turnId !== s.status.turn_id && !(s.submitting && !s.status.turn_id)) ||
      !Array.isArray(raw) || raw.length < 1 || raw.length > 8 || s.questions.size >= 32) { reject(); return }
    if ([...s.questions.values()].some(p => p.rpcId === rpcId)) return
    const questions: FleetQuestion[] = []
    for (const [index, item] of raw.entries()) {
      const id = claude ? `q${index + 1}` : item?.id
      if (!text(id, 200) || ['__proto__', 'constructor', 'prototype'].includes(id) || !text(item?.header, 200) || !text(item?.question, 6000) ||
        (item.options != null && (!Array.isArray(item.options) || item.options.length > 20 || item.options.some((o: Packet) => !text(o?.label, 300) || typeof o?.description !== 'string' || o.description.length > 2000)))) { reject(); return }
      questions.push({ id, header: item.header, question: item.question,
        options: item.options == null ? null : item.options.map((o: Packet) => ({ label: o.label, description: o.description })),
        isOther: claude ? true : item.isOther === true, isSecret: !claude && item.isSecret === true })
    }
    if (new Set(questions.map(q => q.id)).size !== questions.length || (claude && new Set(questions.map(q => q.question)).size !== questions.length)) { reject(); return }
    const value = { id: randomUUID(), questions }
    const pending: PendingQuestion = { value, rpcId: rpcId as string | number, turnId, blocking: claude || packet.params?.isBlocking !== false, answering: false }
    if (claude) pending.claudeInput = { questions: raw.map((q: Packet, i: number) => ({ question: q.question, header: q.header,
      options: questions[i]!.options ?? [], multiSelect: q.multiSelect === true })) }
    s.questions.set(value.id, pending)
    this.setTurn(s, turnId)
    this.refreshQuestions(s)
  }
  async answer(id: string, questionId: string, answers: FleetQuestionAnswers): Promise<FleetStatus> {
    const s = this.sessions.get(id)
    if (!s || !this.live(s)) throw new Error('fleet_process_unavailable')
    const pending = s.questions.get(questionId)
    if (!pending || pending.turnId !== s.status.turn_id || pending.answering) throw new Error('fleet_question_unavailable')
    if (!answers || typeof answers !== 'object' || Array.isArray(answers) || Object.keys(answers).length !== pending.value.questions.length) throw new Error('fleet_invalid_answers')
    const response: FleetQuestionAnswers = Object.create(null)
    for (const q of pending.value.questions) {
      const value = Object.hasOwn(answers, q.id) ? answers[q.id] : undefined
      if (!Array.isArray(value?.answers) || value.answers.length < 1 || value.answers.length > 20 || value.answers.some(a => typeof a !== 'string' || !a.length || a.length > 10_000 || a.includes('\0'))) throw new Error('fleet_invalid_answers')
      response[q.id] = { answers: [...value.answers] }
    }
    const packet = s.status.cli === 'codex_cli' ? { id: pending.rpcId, result: { answers: response } }
      : { type: 'control_response', response: { subtype: 'success', request_id: pending.rpcId, response: { behavior: 'allow',
        updatedInput: { ...pending.claudeInput, answers: Object.fromEntries(pending.value.questions.map(q => [q.question, response[q.id]!.answers.join(', ')])) } } } }
    for (const q of pending.value.questions) if (q.isSecret) for (const value of response[q.id]!.answers) s.activity.secret(value)
    pending.answering = true
    try {
      await new Promise<void>((resolve, reject) => {
        if (!this.live(s) || !s.child.stdin.writable) { reject(new Error('fleet_process_unavailable')); return }
        s.child.stdin.write(JSON.stringify(packet) + '\n', error => error ? reject(new Error('fleet_answer_unconfirmed')) : resolve())
      })
    } catch { pending.answering = false; throw new Error('fleet_answer_unconfirmed') }
    if (this.live(s) && s.questions.get(questionId) === pending) { s.questions.delete(questionId); this.refreshQuestions(s) }
    await s.eventQueue
    return this.snapshot(s.status)
  }

  /**
   * `entry.admitted` is for the caller that already passed the outer gate and holds the launch in its own counters
   * (HubTeamRuntime.launch/resumeMember): such a launch finishes, and the drain is refused because it is counted.
   * Any other caller is refused synchronously, before `starting.add`, while the gate is closed.
   */
  async start(input: FleetStart, entry: { admitted?: boolean } = {}): Promise<FleetStatus> {
    if (this.starting.has(input.id)) throw new Error('fleet_already_running')
    if (!entry.admitted && this.options.admission && !this.options.admission.admit("fleet")) throw new Error('fleet_admission_closed')
    this.starting.add(input.id)
    try { return await this.startSession(input) } finally { this.starting.delete(input.id) }
  }
  private async startSession(input: FleetStart): Promise<FleetStatus> {
    if (this.closing) throw new Error('fleet_manager_closed')
    if (!input.id || !input.model || !isAbsolute(input.cwd) || !['claude_code', 'codex_cli', 'kiro'].includes(input.cli)) throw new Error('fleet_invalid_start')
    const old = this.sessions.get(input.id)
    if (old) {
      if (!['stopped', 'failed'].includes(old.status.state)) throw new Error('fleet_already_running')
      await this.terminate(old)
      await old.eventQueue
      if (!old.exited) throw new Error('fleet_previous_process_unconfirmed')
      if (this.closing) throw new Error('fleet_manager_closed')
    }
    // Only Claude Code and Codex document a fork; Kiro cannot continue a copy.
    if (input.fork && (!input.resume_id || input.cli === 'kiro')) throw new Error('fleet_fork_unsupported')
    if (input.resume_only && (!input.resume_id || input.cli !== 'kiro')) throw new Error('fleet_resume_only_unsupported')
    // --session-id is not documented together with --fork-session, so a fork never chooses its ID.
    const expectedNative = input.cli === 'claude_code' ? (input.fork ? undefined : input.resume_id ?? randomUUID()) : input.resume_id
    // Kiro starts new members on its v3 engine, which serves every model of the fleet catalog; a member that started
    // on the legacy engine (bare UUID session) resumes there so its conversation is not lost.
    const kiroV3 = input.cli === 'kiro' && (!input.resume_id || isKiroV3Session(input.resume_id))
    const args = input.cli === 'claude_code'
      ? ['--print', '--input-format', 'stream-json', '--output-format', 'stream-json', '--include-partial-messages', '--verbose', '--dangerously-skip-permissions', '--permission-prompt-tool=stdio', '--model', input.model,
        ...(input.effort ? ['--effort', input.effort] : []), ...(input.resume_id ? ['--resume', input.resume_id, ...(input.fork ? ['--fork-session'] : [])] : ['--session-id', expectedNative!])]
      : kiroV3 ? [...KIRO_V3_ACP_ARGS]
      : input.cli === 'kiro' ? ['acp', '--model', input.model, ...(input.effort ? ['--effort', input.effort] : []), '--trust-all-tools']
      : ['app-server', '--listen', 'stdio://']
    const env = { ...(input.env ?? process.env) }
    for (const key of Object.keys(env)) if (/^(AGENTHUB_|ORCA_|ELECTRON_RUN_AS_NODE$|CLAUDECODE$|CLAUDE_CODE_ENTRYPOINT$|CODEX_THREAD_ID$)/i.test(key)) delete env[key]
    if (input.isolate_connectors && input.cli === 'claude_code') env.ENABLE_CLAUDEAI_MCP_SERVERS = 'false'
    const launcher = this.options.launcher ?? ((command, argv, { binaryPath: _diagnosticPath, ...options }) => spawn(command, argv, { ...options, stdio: 'pipe' }))
    const command = input.cli === 'claude_code' ? 'claude' : input.cli === 'kiro' ? 'kiro-cli' : 'codex'
    // Resolve once with the effective launcher environment. The path is diagnostic only: executing it would change Windows PATHEXT semantics.
    const binaryPath = input.binary_path ?? this.options.binaryPath ?? resolveExecutable(command, env)
    const child = launcher(command, args, { cwd: input.cwd, env, detached: process.platform !== 'win32', windowsHide: true, ...(binaryPath ? { binaryPath } : {}) })
    const status: FleetStatus = { id: input.id, cli: input.cli, cwd: input.cwd, model: input.model, state: 'starting',
      started_at: new Date().toISOString(), ...(binaryPath ? { binary_path: binaryPath } : {}),
      ...(input.resume_id ? { native_id: input.resume_id } : {}),
      ...(input.effort ? { effort: input.effort } : {}), ...(typeof child.pid === 'number' ? { pid: child.pid } : {}) }
    let closed!: () => void
    const s: Session = { status, activity: new FleetActivityBuffer(input.prompt), acpSegment: 0, child, closed: new Promise(resolve => { closed = resolve }), exited: false, stopping: false, seq: 0,
      pending: new Map(), questions: new Map(), expectedNative, forkOf: input.fork ? input.resume_id : undefined, ready: undefined, submitting: false, completedTurns: new Set(), eventQueue: Promise.resolve(), cleanup: undefined, kiroTrustAll: kiroV3, binaryPath,
      binaryVersion: binaryPath ? executableVersion(binaryPath, env) : undefined, processIdentities: new Map() }
    this.sessions.set(input.id, s)
    this.publish(s, 'starting')
    if (s.binaryVersion) void s.binaryVersion.then(version => { if (version && this.sessions.get(input.id) === s) s.status.binary_version = version })
    // Read after the first event so no listener is missed; the next published state carries it.
    const inspect = this.options.processIdentity ?? inspectNativeProcess
    if (typeof child.pid === 'number') void inspect(child.pid).then(live => {
      if (live && this.sessions.get(input.id) === s) {
        s.status.process_started = live.started
        s.processIdentities.set(child.pid!, live.started)
      }
    }).catch(() => {})
    child.stdin.on('error', () => this.fail(s, 'fleet_stdin_failed'))
    child.stderr.on("data", (chunk: Buffer | string) => {
      const category = stderrCategory(String(chunk))
      if (category) s.status.stderr_category = category
    })
    child.stderr.resume() // Drain without retaining or exposing output.
    let buffer = ''
    child.stdout.setEncoding('utf8')
    child.stdout.on('data', (chunk: string) => {
      if (!this.live(s)) return
      buffer += chunk
      // Bound both incomplete lines and parsed packets. Raw protocol packets are never retained.
      let newline: number
      while ((newline = buffer.indexOf('\n')) >= 0) {
        const line = buffer.slice(0, newline); buffer = buffer.slice(newline + 1)
        if (!line.trim()) continue
        if (line.length > 8_388_608) { this.fail(s, 'fleet_protocol_packet_too_large'); return }
        try {
          const packet: unknown = JSON.parse(line)
          if (!packet || typeof packet !== 'object' || Array.isArray(packet)) throw new Error()
          this.receive(s, packet as Packet)
        } catch { this.fail(s, 'fleet_invalid_protocol'); return }
      }
      if (buffer.length > 8_388_608) this.fail(s, 'fleet_protocol_packet_too_large')
    })
    child.once('error', () => { this.fail(s, 'fleet_spawn_failed'); void this.observeExit(s, null, null).finally(closed) })
    child.once('exit', (code, signal) => { void this.observeExit(s, code, signal) })
    child.once('close', () => {
      void this.observeExit(s, null, null).finally(() => {
        buffer = ''; closed()
        this.settleLateExit(s)
        this.rejectPending(s, 'fleet_process_exited')
      })
    })
    try {
      if (input.cli === 'codex_cli') {
        const handshakeStarted = Date.now()
        const startupTimeout = this.options.requestTimeoutMs ?? CODEX_STARTUP_TIMEOUT_MS
        const deadline = handshakeStarted + startupTimeout
        const remaining = () => startupTimeout === 0 ? 0 : Math.max(1, deadline - Date.now())
        let phase = "initialize"
        let phaseStarted = handshakeStarted
        try {
          setPhase(s, "initialize")
          await this.request(s, "initialize", { clientInfo: { name: "agent-hub-fleet", version: "1" }, capabilities: { experimentalApi: false } }, remaining())
          this.write(s, { method: "initialized" })
          // thread/fork documents threadId, lastTurnId, excludeTurns and ephemeral only; model and sandbox are applied by turn/start.
          phase = input.fork ? "thread/fork" : input.resume_id ? "thread/resume" : "thread/start"
          phaseStarted = Date.now()
          setPhase(s, phase)
          const result = await this.request(s, phase, input.fork
            ? { threadId: input.resume_id, excludeTurns: true }
            : { cwd: input.cwd, model: input.model, approvalPolicy: "never", sandbox: "danger-full-access", ...(input.resume_id ? { threadId: input.resume_id } : {}) }, remaining())
          if (typeof result.thread?.id !== "string" || !result.thread.id || (input.fork ? result.thread.id === input.resume_id : input.resume_id && result.thread.id !== input.resume_id)) throw new Error("fleet_session_mismatch")
          s.status.native_id = result.thread.id
        } catch (error) {
          const failedAt = Date.now()
          const code = error instanceof Error && /^fleet_[a-z_]+$/.test(error.message) ? error.message : "fleet_start_failed"
          const binaryPath = s.binaryPath
          const binaryVersion = binaryPath ? await executableVersion(binaryPath, env) : undefined
          if (binaryVersion) s.status.binary_version = binaryVersion
          hubLog(this.directory).event("fleet", "codex_handshake_failed", {
            member_id: s.status.id,
            phase,
            phase_duration_ms: failedAt - phaseStarted,
            handshake_duration_ms: failedAt - handshakeStarted,
            error_code: code,
            binary_path: binaryPath ?? null,
            binary_version: binaryVersion ?? null,
          })
          throw error
        }
        await this.submit(s, input.prompt)
      } else if (input.cli === 'kiro') {
        setPhase(s, "initialize")
        const init = await this.request(s, 'initialize', { protocolVersion: 1,
          clientCapabilities: { fs: { readTextFile: false, writeTextFile: false }, terminal: false }, clientInfo: { name: 'agent-hub-fleet', version: '1' } })
        if (input.resume_id && !init.agentCapabilities?.loadSession) throw new Error('fleet_resume_unsupported')
        // The CLI's own MCP configuration (including the Hub) applies; the fleet adds no servers.
        if (kiroV3) s.kiroStartupOptions = new Map()
        setPhase(s, input.resume_id ? "session/load" : "session/new")
        const result = await this.request(s, input.resume_id ? 'session/load' : 'session/new',
          { cwd: input.cwd, mcpServers: [], ...(input.resume_id ? { sessionId: input.resume_id } : {}) }, 60_000)
        const session = input.resume_id ?? result.sessionId
        if (typeof session !== 'string' || !session) throw new Error('fleet_session_mismatch')
        s.status.native_id = session
        if (kiroV3) {
          const options = await this.waitForKiroOptions(s, session, result.configOptions)
          delete s.kiroStartupOptions
          await this.configureKiroV3(s, options, input.model, input.effort)
        }
        if (input.resume_only) {
          s.status.recovery_state = "resumed_same_session"
          s.status.recovery_instruction_state = "pending"
          s.status.recovery_instruction_sent = false
          delete s.status.recovery_instruction_turn_id
          this.publish(s, "idle")
        } else this.submitAcp(s, input.prompt)
      } else {
        let timer: ReturnType<typeof setTimeout> | undefined
        const ready = new Promise<void>((resolve, reject) => {
          s.ready = { resolve, reject }
          timer = setTimeout(() => reject(new Error('fleet_protocol_timeout')), this.options.requestTimeoutMs ?? 30_000)
        })
        try { this.writeClaude(s, input.prompt); await ready } finally { clearTimeout(timer); s.ready = undefined }
      }
    } catch (error) {
      delete s.kiroStartupOptions
      const code = error instanceof Error && /^fleet_[a-z_]+$/.test(error.message) ? error.message : 'fleet_start_failed'
      if (code === "fleet_resume_unsupported") s.status.recovery_state = "resume_unsupported"
      else if (input.resume_only) s.status.recovery_state = "load_failed"
      this.fail(s, code)
    }
    if (s.stopping && s.cleanup) await s.cleanup
    await s.eventQueue
    return this.snapshot(s.status)
  }
  private writeClaude(s: Session, text: string) {
    // The user message UUID is the local correlation ID; Claude supplies the native session ID.
    this.setTurn(s, randomUUID())
    s.activity.add('user', text)
    this.write(s, { type: 'user', uuid: s.status.turn_id, session_id: s.expectedNative, message: { role: 'user', content: text }, parent_tool_use_id: null })
  }
  private async submit(s: Session, text: string) {
    s.submitting = true
    s.activity.add('user', text)
    try {
      // cwd travels with every turn: a forked thread keeps its source's directory until a turn overrides it.
      const response = await this.request(s, 'turn/start', { threadId: s.status.native_id, input: [{ type: 'text', text }], cwd: s.status.cwd,
        model: s.status.model, approvalPolicy: 'never', sandboxPolicy: { type: 'dangerFullAccess' }, ...(s.status.effort ? { effort: s.status.effort } : {}) })
      const id = response.turn?.id
      if (typeof id !== 'string' || !id) throw new Error('fleet_missing_turn_id')
      // Notifications can finish the turn before the RPC response arrives.
      if (this.live(s) && !s.completedTurns.has(id)) {
        this.setTurn(s, id)
        this.refreshQuestions(s)
        if (response.turn.status === 'failed') this.fail(s, 'fleet_turn_failed', codexCause(response.turn.error))
        else if (['completed', 'interrupted'].includes(response.turn.status)) this.receive(s, { method: 'turn/completed', params: { threadId: s.status.native_id, turn: response.turn } })
      }
    } finally { s.submitting = false }
  }
  private async waitForKiroOptions(s: Session, sessionId: string, initial: unknown): Promise<unknown> {
    const published = s.kiroStartupOptions?.get(sessionId)
    if (published) return published
    if (kiroConfigOption(initial, KIRO_V3_MODEL_OPTION)?.options.length) return initial
    if (!this.live(s)) throw new Error("fleet_process_unavailable")

    // Kiro can publish the model selector in a notification before or after session/new.
    let timer: ReturnType<typeof setTimeout> | undefined
    try {
      await new Promise<void>((resolve, reject) => {
        s.ready = { resolve, reject }
        timer = setTimeout(() => reject(new Error("fleet_kiro_model_catalog_timeout")), this.options.requestTimeoutMs ?? 8_000)
      })
      return s.kiroStartupOptions?.get(sessionId)
    } finally {
      clearTimeout(timer)
      s.ready = undefined
    }
  }
  /**
   * The v3 engine takes model and effort as session settings. Each value must be one the session offers (Kiro accepts
   * an unknown value silently and only fails at the first prompt) and must be confirmed as current. Autopilot (keep
   * working without stopping for the user) is turned on when offered; tool trust is answered in receiveAcp.
   */
  private async configureKiroV3(s: Session, initial: unknown, model: string, effort?: string) {
    let options = initial
    const set = async (id: string, value: string, missing: string) => {
      const option = kiroConfigOption(options, id)
      if (!option?.options.some(item => item.value === value)) throw new Error(missing)
      if (option.currentValue === value) return
      const result = await this.request(s, 'session/set_config_option', { sessionId: s.status.native_id, configId: id, value })
      options = result.configOptions
      if (kiroConfigOption(options, id)?.currentValue !== value) throw new Error('fleet_config_rejected')
    }
    await set(KIRO_V3_MODEL_OPTION, model, 'fleet_model_unavailable')
    if (effort) await set(KIRO_V3_EFFORT_OPTION, effort, 'fleet_effort_unavailable')
    if (kiroConfigOption(options, KIRO_V3_AUTOPILOT_OPTION)?.options.some(item => item.value === 'on')) await set(KIRO_V3_AUTOPILOT_OPTION, 'on', 'fleet_config_rejected')
  }
  /** The prompt RPC stays open for the whole turn; only its reply can mark the worker idle. */
  private submitAcp(s: Session, text: string, turn?: string) {
    const turnId = turn ?? randomUUID()
    this.setTurn(s, turnId)
    setPhase(s, "session/prompt")
    s.acpSegment = 0
    s.activity.add('user', text)
    const reply = this.request(s, 'session/prompt',
      { sessionId: s.status.native_id, prompt: [{ type: 'text', text }], ...(s.kiroTrustAll ? { _meta: { kiro: { contextBreakdown: 'summary' } } } : {}) }, 0)
    this.publish(s, 'busy')
    reply.then(result => {
      if (!this.live(s) || s.status.turn_id !== turnId) return
      const recovery = s.status.recovery_instruction_state === 'in_progress' && s.status.recovery_instruction_turn_id === turnId
      if (recovery) {
        s.status.recovery_instruction_state = 'confirmed'
        s.status.recovery_instruction_sent = true
      }
      delete s.status.turn_id
      if (['end_turn', 'cancelled', 'max_tokens', 'max_turn_requests'].includes(result.stopReason)) this.publish(s, 'idle')
      else this.fail(s, 'fleet_turn_failed')
    }, error => {
      if (s.status.turn_id !== turnId) return
      const code = error instanceof Error && /^fleet_[a-z_]+$/.test(error.message) ? error.message : 'fleet_turn_failed'
      const recovery = s.status.recovery_instruction_state === 'in_progress' && s.status.recovery_instruction_turn_id === turnId
      const alreadyFailed = s.status.state === 'failed'
      if (recovery) {
        // An explicit RPC rejection is known; a lost reply or process exit is uncertain and must be reconciled.
        s.status.recovery_instruction_state = ['fleet_rpc_error', 'fleet_kiro_auth_required'].includes(code) ? 'rejected' : 'uncertain'
        s.status.recovery_instruction_sent = false
      }
      this.fail(s, code)
      if (recovery && alreadyFailed) this.publish(s, s.status.state, s.status.error_code, s.status.error_cause)
    })
  }
  supportsMidTurn(id: string): boolean {
    const s = this.sessions.get(id)
    return !!s && this.live(s) && s.status.cli === 'codex_cli'
  }
  /** Append input to the confirmed native turn. Never interrupt, restart or replay after a lost ACK. */
  async enqueue(id: string, text: string): Promise<FleetStatus> {
    const s = this.sessions.get(id)
    if (!s || !this.live(s)) throw new Error('fleet_process_unavailable')
    if (!this.supportsMidTurn(id)) throw new Error('fleet_mid_turn_unsupported')
    if (s.status.state !== 'busy' || !s.status.turn_id || s.submitting) throw new Error('fleet_not_busy')
    if (!text.length || text.length > 24_000 || text.includes('\0')) throw new Error('fleet_invalid_input')
    const turnId = s.status.turn_id
    let result: Packet
    try {
      result = await this.request(s, 'turn/steer', { threadId: s.status.native_id, expectedTurnId: turnId,
        clientUserMessageId: randomUUID(), input: [{ type: 'text', text }] })
    } catch (error) {
      // An explicit rejection is safe to retry after refreshing state. A lost ACK is ambiguous.
      if (error instanceof Error && error.message === 'fleet_rpc_error') throw Object.assign(new Error('fleet_steer_rejected'), { retryable: true })
      throw Object.assign(new Error('fleet_steer_unconfirmed'), { retryable: false })
    }
    s.activity.add('user', text)
    if (result.turnId !== turnId) throw Object.assign(new Error('fleet_steer_unconfirmed'), { retryable: false })
    if (this.live(s) && s.status.state === 'busy' && s.status.turn_id === turnId) this.publish(s, 'busy')
    await s.eventQueue
    return this.snapshot(s.status)
  }
  /** Delivers the one recovery instruction of a resumed Kiro generation; no other prompt is replayed. */
  async sendRecoveryInstruction(id: string, text: string): Promise<FleetStatus> {
    const s = this.sessions.get(id)
    if (!s || !this.live(s) || s.status.state !== 'idle') throw new Error('fleet_not_idle')
    if (s.status.recovery_instruction_state === 'confirmed' || s.status.recovery_instruction_sent) return this.snapshot(s.status)
    const current = s.status.recovery_instruction_state
    if (current !== 'pending') throw new Error(current === 'in_progress' ? 'fleet_recovery_in_progress' : 'fleet_recovery_unconfirmed')
    const turn = randomUUID()
    s.status.recovery_instruction_turn_id = turn
    s.status.recovery_instruction_state = 'in_progress'
    s.status.recovery_instruction_sent = false
    // Persist the reservation before the prompt can open its turn; normal deliveries are blocked until confirmation.
    this.publish(s, 'idle')
    await s.eventQueue
    let result: FleetStatus
    try {
      result = await this.sendNow(s, text, turn)
    } catch (error) {
      const code = error instanceof Error ? error.message : 'fleet_recovery_instruction_failed'
      s.status.recovery_instruction_state = ['fleet_not_idle', 'fleet_process_unavailable', 'fleet_recovery_pending'].includes(code) ? 'rejected' : 'uncertain'
      s.status.recovery_instruction_sent = false
      this.publish(s, s.status.state, s.status.error_code, s.status.error_cause)
      throw Object.assign(error instanceof Error ? error : new Error(code), { recovery_state: s.status.recovery_state, error_code: s.status.error_code })
    }
    if (!['busy', 'idle', 'waiting_input'].includes(result.state)) {
      s.status.recovery_instruction_state = 'uncertain'
      s.status.recovery_instruction_sent = false
      this.publish(s, s.status.state, s.status.error_code, s.status.error_cause)
      throw Object.assign(new Error('fleet_recovery_instruction_failed'), { recovery_state: s.status.recovery_state, error_code: result.error_code })
    }
    return result
  }
  private async sendNow(s: Session, text: string, turn?: string): Promise<FleetStatus> {
    try {
      if (s.status.cli === 'codex_cli') await this.submit(s, text)
      else if (s.status.cli === 'kiro') this.submitAcp(s, text, turn)
      else { this.writeClaude(s, text); this.publish(s, 'busy') }
    } catch { this.fail(s, 'fleet_send_failed') }
    await s.eventQueue
    return this.snapshot(s.status)
  }
  async send(id: string, text: string): Promise<FleetStatus> {
    const s = this.sessions.get(id)
    if (!s || !this.live(s) || s.status.state !== 'idle' || s.submitting) throw new Error('fleet_not_idle')
    if (recoveryInstructionReserved(s.status)) throw new Error('fleet_recovery_pending')
    return this.sendNow(s, text)
  }
  async interrupt(id: string): Promise<FleetStatus> {
    const s = this.sessions.get(id)
    if (!s || !this.live(s)) throw new Error('fleet_process_unavailable')
    // A question pauses the same active turn; it remains interruptible until native completion.
    if (s.status.state !== 'busy' && s.status.state !== 'waiting_input') throw new Error('fleet_not_busy')
    try {
      if (s.status.cli === 'codex_cli') {
        if (!s.status.turn_id) throw new Error('fleet_missing_turn_id')
        await this.request(s, 'turn/interrupt', { threadId: s.status.native_id, turnId: s.status.turn_id })
      } else if (s.status.cli === 'kiro') this.write(s, { jsonrpc: '2.0', method: 'session/cancel', params: { sessionId: s.status.native_id } })
      else this.write(s, { type: 'control_request', request_id: randomUUID(), request: { subtype: 'interrupt' } })
      // Only a result/completed notification can mark the worker idle.
    } catch { this.fail(s, 'fleet_interrupt_failed') }
    await s.eventQueue
    return this.snapshot(s.status)
  }
  private recordCleanup(s:Session,signal:NodeJS.Signals,result:FleetCleanupAttempt['result']) {
    s.status.cleanup_attempts=[...(s.status.cleanup_attempts ?? []),{signal,result,at:new Date().toISOString()}].slice(-20)
    try {
      hubLog(this.directory).event('fleet','process_cleanup',{member_id:s.status.id,pid:s.child.pid ?? null,signal,result})
    } catch { /* Diagnostics must not break process cleanup. */ }
  }
  /**
   * Verifies the process group still belongs to this generation before a signal is sent.
   * A recorded birth identity (or the still-live direct child handle) must be present in the group;
   * otherwise a reused PGID could direct the signal at an unrelated process tree.
   */
  private async verifyOwnedGroup(s:Session):Promise<'verified'|'absent'|'unverified'> {
    const pid=s.child.pid
    if(!pid)return 'absent'
    const inspect=this.options.processIdentity ?? inspectNativeProcess
    const groupMembers=this.options.processGroupMembers ?? processGroupMembers
    let knownAlive=false
    const verifiedPids=new Set<number>()
    for(const [member,started] of [...s.processIdentities]) {
      const live=await inspect(member)
      if(live && live.started===started) { knownAlive=true; verifiedPids.add(member) }
      else s.processIdentities.delete(member)
    }
    let direct=false
    if(!s.exited) {
      const live=await inspect(pid)
      if(live===undefined) { direct=true; knownAlive=true; verifiedPids.add(pid) }
      else if(live && (!s.status.process_started || live.started===s.status.process_started)) {
        s.status.process_started=live.started
        s.processIdentities.set(pid,live.started)
        verifiedPids.add(pid)
        knownAlive=true
        direct=true
      }
    }
    if(!knownAlive) {
      const members=await groupMembers(pid)
      return members && members.length===0 ? 'absent' : 'unverified'
    }
    const members=await groupMembers(pid)
    // Without enumeration only the still-live direct child proves membership in its own process group.
    if(!members) return direct ? 'verified' : 'unverified'
    if(!members.length) return 'absent'
    if(!members.some(member=>verifiedPids.has(member))) return 'unverified'
    // Record every observable member now so a later phase can still prove ownership after the leader exits.
    for(const member of members) {
      if(s.processIdentities.has(member))continue
      const live=await inspect(member)
      if(live)s.processIdentities.set(member,live.started)
    }
    return 'verified'
  }
  private async signal(s: Session, signal: NodeJS.Signals):Promise<'sent'|'absent'|'unverified'> {
    const pid = s.child.pid
    if (!pid) return 'absent'
    const record = (value: string) => {
      // Keep the first Hub-requested signal: the TERM/KILL escalation must not hide what caused the exit.
      if (!s.status.hub_signal) {
        s.status.hub_signal = value
        s.status.hub_signal_at = new Date().toISOString()
      }
    }
    if (process.platform === "win32") {
      const inspect=this.options.processIdentity ?? inspectNativeProcess
      let verified=false
      if(!s.exited) {
        const live=await inspect(pid)
        if(live===undefined) verified=true
        else if(live && (!s.status.process_started || live.started===s.status.process_started)) {
          s.status.process_started=live.started
          s.processIdentities.set(pid,live.started)
          verified=true
        }
      } else if(s.status.process_started) {
        const live=await inspect(pid)
        verified=Boolean(live && live.started===s.status.process_started)
      }
      if(!verified) {
        this.recordCleanup(s,signal,'unverified')
        return 'unverified'
      }
      // Windows always executes a forced tree kill, independently of the requested POSIX signal.
      const killed=await (this.options.killProcessTree ?? killProcessTree)(pid)
      this.recordCleanup(s,signal,killed?'sent':'failed')
      if(!killed)return 'unverified'
      record("taskkill /T /F")
      return 'sent'
    }
    const verified=await this.verifyOwnedGroup(s)
    if(verified!=='verified') {
      this.recordCleanup(s,signal,verified)
      return verified
    }
    try {
      ;(this.options.signalProcessGroup ?? ((group:number,sig:NodeJS.Signals)=>process.kill(-group,sig)))(pid,signal)
      this.recordCleanup(s,signal,'sent')
      record(signal)
      return 'sent'
    } catch {
      // No owned process group remains. Child exit evidence is recorded separately by observeExit.
      this.recordCleanup(s,signal,'absent')
      return 'absent'
    }
  }
  private terminate(s: Session): Promise<void> {
    if (s.cleanup) return s.cleanup
    s.cleanup = (async () => {
      s.stopping = true
      this.rejectPending(s, 'fleet_process_stopped')
      s.child.stdin.destroy()
      const term=await this.signal(s, 'SIGTERM')
      const delay = this.options.shutdownTimeoutMs ?? 1_000
      let timer: ReturnType<typeof setTimeout> | undefined
      try {
        await Promise.race([s.closed, new Promise<void>(resolve => { timer = setTimeout(resolve, delay) })])
      } finally { clearTimeout(timer) }
      // Also reap descendants if the group leader exited before its children.
      const kill=await this.signal(s, 'SIGKILL')
      try {
        await Promise.race([s.closed, new Promise<void>(resolve => { timer = setTimeout(resolve, delay) })])
      } finally { clearTimeout(timer) }
      s.child.stdout.destroy(); s.child.stderr.destroy()
      const uncertain=term==='unverified' || kill==='unverified'
      s.status.cleanup_state=uncertain?'uncertain':'complete'
      if(uncertain) {
        s.status.cleanup_error='fleet_process_identity_unverified'
        if(s.status.state==='failed')this.publish(s,s.status.state,s.status.error_code,s.status.error_cause)
      } else delete s.status.cleanup_error
    })()
    return s.cleanup
  }
  async stop(id: string): Promise<FleetStatus> {
    const s = this.sessions.get(id)
    if (!s) throw new Error('fleet_unknown_id')
    await this.terminate(s)
    // terminate() is memoized, so a repeated stop never signals again; it only waits again for an exit still unconfirmed.
    if (!s.exited && ['unknown', 'failed'].includes(s.status.state)) await this.waitForExit(s)
    this.clearQuestions(s)
    delete s.status.turn_id
    // A confirmed exit keeps a failure's code and cause; only an unconfirmed exit replaces it.
    if (!(s.exited && s.status.state === 'failed')) this.publish(s, s.exited ? 'stopped' : 'unknown', s.exited ? undefined : 'fleet_shutdown_timeout')
    await s.eventQueue
    return this.snapshot(s.status)
  }
  private async waitForExit(s: Session): Promise<void> {
    let timer: ReturnType<typeof setTimeout> | undefined
    try {
      await Promise.race([s.closed, new Promise<void>(resolve => { timer = setTimeout(resolve, this.options.shutdownTimeoutMs ?? 1_000) })])
    } finally { clearTimeout(timer) }
  }
  /** Repeats the bounded TERM/KILL sequence only for a child whose previous stop remained unconfirmed. */
  async retryStop(id: string): Promise<FleetStatus> {
    const s = this.sessions.get(id)
    if (!s) throw new Error("fleet_unknown_id")
    if (!s.exited && ['unknown', 'failed'].includes(s.status.state) && s.cleanup) {
      s.cleanup = undefined
      s.stopping = false
    }
    return this.stop(id)
  }

  private exitSettled(status: FleetStatus): boolean {
    return status.state === 'stopped' || (status.state === 'failed' && this.exitConfirmed(status.id))
  }

  /** Resolves with the ids whose exit is still unconfirmed (empty when all stopped); calling it again waits again without signaling. */
  async close(): Promise<string[]> {
    this.closing = true
    const stopped = await Promise.all([...this.sessions.keys()].map(id => this.stop(id)))
    return stopped.filter(status => !this.exitSettled(status)).map(status => status.id)
  }
}
