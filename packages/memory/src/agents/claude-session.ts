import { randomUUID } from "node:crypto"
import type { ChildProcessWithoutNullStreams } from "node:child_process"
import { launchFleet, signalFleet } from "./fleet-launcher.js"
import { fleetEnvironment, resolveExecutable, type FleetLauncherOptions } from "./fleet-process.js"

export type ClaudeSessionState = "ok" | "required" | "waiting_browser" | "cancelled" | "expired" | "failed"

export interface StoppedAgent {
  member_id: string
  team_id: string
  name: string
}

export interface ClaudeSessionView {
  state: ClaudeSessionState
  /** Identifies one expiry; consumers use it to notify once. */
  episode?: string
  since?: string
  agents: StoppedAgent[]
  /** Memory extraction uses the same login and stopped on it. */
  processing?: boolean
  /** A resident assistant turn stopped on it; turns are never relaunched. */
  assistant?: boolean
}

/** Origins that can be stopped by the expiry; a success of one says nothing about the others. */
export type ClaudeSessionSource = "agents" | "processing" | "assistant"

export interface ClaudeSessionNotice {
  key: string
  state: "required" | "restored"
  team_id: string
  observed_at: string
  members: string[]
}

export interface ClaudeSessionOptions {
  env: NodeJS.ProcessEnv
  launcher?: (command: string, args: string[], options: FleetLauncherOptions) => ChildProcessWithoutNullStreams
  binaryPath?: string | undefined
  cwd: string
  loginTimeoutMs?: number
  statusTimeoutMs?: number
}

interface Episode {
  id: string
  since: string
  state: Exclude<ClaudeSessionState, "ok">
  agents: Map<string, StoppedAgent>
  processing: boolean
  assistant: boolean
  /** Counts recoveries of the agents part, so a later expiry in the same episode is notified again. */
  round: number
  /** False when `auth status` still reported a session at expiry time: a passive check cannot close the episode. */
  statusTrusted: Promise<boolean>
}

const LOGIN_TIMEOUT_MS = 10 * 60_000
const STATUS_TIMEOUT_MS = 15_000
const PASSIVE_CHECK_INTERVAL_MS = 30_000
const OUTPUT_LIMIT = 65_536

/**
 * Claude Code login of the profile used by the fleet. CLI output may contain authorization URLs and account
 * data: it is never logged, stored or returned; only the `loggedIn` flag is read.
 */
export class ClaudeSession {
  notify: (notice: ClaudeSessionNotice) => Promise<unknown> = async () => undefined
  onChange: () => void = () => {}
  onRestored: () => Promise<unknown> = async () => undefined
  enabled: () => boolean = () => true
  private episode: Episode | undefined
  private login: { child: ChildProcessWithoutNullStreams; cancel: (state: "cancelled" | "expired") => void } | undefined
  private checking: Promise<void> | undefined
  private checkedAt = 0

  constructor(private readonly options: ClaudeSessionOptions) {}

  view(): ClaudeSessionView {
    const episode = this.episode
    if (!episode) return { state: "ok", agents: [] }
    return { state: episode.state, episode: episode.id, since: episode.since, agents: [...episode.agents.values()], processing: episode.processing, assistant: episode.assistant }
  }

  /** Opens the episode or adds the agent to the open one. */
  async require(agent: StoppedAgent): Promise<void> {
    if (!this.enabled()) return
    const episode = this.open()
    episode.agents.set(agent.member_id, agent)
    this.onChange()
    await this.publish(episode, "required", agent.team_id)
  }

  /** Same episode for memory extraction, which has no team to notify. */
  requireProcessing(): void {
    if (!this.enabled()) return
    this.open().processing = true
    this.onChange()
  }

  requireAssistant(): void {
    if (!this.enabled()) return
    this.open().assistant = true
    this.onChange()
  }

  /**
   * Protocol evidence that one origin works again: a turn, extraction or assistant ended successfully.
   * It clears only that origin; the episode closes when none is left.
   */
  async confirm(source: ClaudeSessionSource): Promise<void> {
    const episode = this.episode
    if (!episode || this.login) return
    if (source === "agents" ? !episode.agents.size : !episode[source]) return
    const recovered = source === "agents" ? [...episode.agents.values()] : []
    const round = episode.round
    if (source === "agents") {
      episode.agents.clear()
      episode.round++
    } else episode[source] = false
    if (!episode.agents.size && !episode.processing && !episode.assistant) this.episode = undefined
    this.onChange()
    if (source === "processing") await this.onRestored().catch(() => undefined)
    await this.restored(episode, recovered, round)
  }

  /** Detects a renewal made outside the Hub. Runs on demand, never on a timer. */
  async refresh(): Promise<void> {
    const episode = this.episode
    if (!episode || this.login || Date.now() - this.checkedAt < PASSIVE_CHECK_INTERVAL_MS) return
    this.checkedAt = Date.now()
    this.checking ??= (async () => {
      if (await episode.statusTrusted && await this.loggedIn() === true && !this.login) await this.close(episode)
    })().finally(() => { this.checking = undefined })
    await this.checking
  }

  /** Starts `claude auth login`, which opens the system browser. A login already running is returned as is. */
  start(): ClaudeSessionView {
    const episode = this.episode
    if (!episode || this.login || !this.enabled()) return this.view()
    let outcome: "cancelled" | "expired" | undefined
    let child: ChildProcessWithoutNullStreams
    try { child = this.spawn(["auth", "login"]) }
    catch { this.settle(episode, "failed"); return this.view() }
    const cancel = (state: "cancelled" | "expired") => {
      outcome ??= state
      void signalFleet(child, "SIGTERM").then(sent => { if (!sent) child.kill("SIGTERM") }).catch(() => {})
    }
    const timer = setTimeout(() => cancel("expired"), this.options.loginTimeoutMs ?? LOGIN_TIMEOUT_MS)
    this.login = { child, cancel }
    child.stdout.resume()
    child.stderr.resume()
    child.stdin.on("error", () => {})
    void this.exit(child).then(async code => {
      clearTimeout(timer)
      if (this.login?.child !== child) return
      // A cancel or timeout can race a sign-in that already succeeded. A killed process leaves no exit code, so
      // `auth status` decides alone only when it had reported the session as missing.
      const confirmed = (code === 0 || await episode.statusTrusted) && await this.loggedIn() === true
      this.login = undefined
      if (this.episode !== episode) return
      if (confirmed) await this.close(episode)
      else this.settle(episode, outcome ?? "failed")
    })
    this.settle(episode, "waiting_browser")
    return this.view()
  }

  cancel(): ClaudeSessionView {
    this.login?.cancel("cancelled")
    return this.view()
  }

  /** Writes the code shown by the browser to the CLI prompt. Returns false when no login is waiting. */
  submitCode(code: string): boolean {
    if (!this.login?.child.stdin.writable) return false
    this.login.child.stdin.write(code + "\n")
    return true
  }

  /** Stops the login process and forgets the episode: Hub shutdown or Agents module off. */
  suspend(): void {
    const login = this.login
    this.login = undefined
    this.episode = undefined
    login?.cancel("cancelled")
  }

  private open(): Episode {
    return this.episode ??= {
      id: randomUUID(), since: new Date().toISOString(), state: "required", agents: new Map(), processing: false, assistant: false, round: 0,
      statusTrusted: this.loggedIn().then(value => value === false),
    }
  }

  private settle(episode: Episode, state: Episode["state"]): void {
    episode.state = state
    this.onChange()
  }

  private async close(episode: Episode): Promise<void> {
    if (this.episode !== episode) return
    this.episode = undefined
    this.onChange()
    await this.onRestored().catch(() => undefined)
    await this.restored(episode, [...episode.agents.values()], episode.round)
  }

  private async restored(episode: Episode, agents: StoppedAgent[], round: number): Promise<void> {
    for (const team of new Set(agents.map(agent => agent.team_id))) await this.publish(episode, "restored", team, agents, round)
  }

  /** One notice per team, episode, round and state; the key makes repeated calls idempotent. */
  private async publish(episode: Episode, state: ClaudeSessionNotice["state"], teamId: string,
    agents = [...episode.agents.values()], round = episode.round): Promise<void> {
    const members = agents.filter(agent => agent.team_id === teamId).map(agent => agent.name)
    await this.notify({ key: `claude_session:${episode.id}:${round}:${teamId}:${state}`, state, team_id: teamId, observed_at: new Date().toISOString(), members })
      .catch(() => undefined)
  }

  private spawn(args: string[]): ChildProcessWithoutNullStreams {
    const env = fleetEnvironment(this.options.env)
    const binaryPath = this.options.binaryPath ?? resolveExecutable("claude", env)
    return (this.options.launcher ?? launchFleet)("claude", args, {
      cwd: this.options.cwd, env, detached: process.platform !== "win32", windowsHide: true, ...(binaryPath ? { binaryPath } : {}),
    })
  }

  /** The fleet host reports the CLI exit code by IPC before terminating its own process group. */
  private exit(child: ChildProcessWithoutNullStreams): Promise<number | null> {
    return new Promise(resolve => {
      let reported: number | null | undefined
      child.on("message", message => {
        if (typeof message === "object" && message && "type" in message && message.type === "fleet_exit") reported = (message as { code?: number }).code ?? null
      })
      child.once("error", () => resolve(null))
      child.once("close", code => resolve(reported === undefined ? code : reported))
    })
  }

  /** `undefined` when the CLI gave no readable answer. */
  private async loggedIn(): Promise<boolean | undefined> {
    let child: ChildProcessWithoutNullStreams
    try { child = this.spawn(["auth", "status", "--json"]) } catch { return undefined }
    let output = ""
    child.stdout.setEncoding("utf8")
    child.stdout.on("data", (chunk: string) => { if (output.length < OUTPUT_LIMIT) output += chunk })
    child.stderr.resume()
    child.stdin.on("error", () => {})
    child.stdin.end()
    const timer = setTimeout(() => { void signalFleet(child, "SIGKILL").then(sent => { if (!sent) child.kill("SIGKILL") }).catch(() => {}) },
      this.options.statusTimeoutMs ?? STATUS_TIMEOUT_MS)
    await this.exit(child)
    clearTimeout(timer)
    try {
      const value = (JSON.parse(output) as { loggedIn?: unknown }).loggedIn
      return typeof value === "boolean" ? value : undefined
    } catch { return undefined }
  }
}
