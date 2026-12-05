import { spawnSync, type ChildProcess } from 'node:child_process'
import { rename } from 'node:fs/promises'
import { existsSync, readFileSync, realpathSync, renameSync } from 'node:fs'
import { createRequire } from 'node:module'
import { basename, dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { setTimeout as sleep } from 'node:timers/promises'

const WINDOWS = process.platform === 'win32'

/** Local absolute file references only; reject UNC and decode percent escapes exactly once. */
export function secretFilePath(raw: string, windows = WINDOWS): string {
  if (!raw.startsWith('/') || raw.startsWith('//') || raw.includes('\\') || raw.includes('\0') || /%00/i.test(raw)) {
    throw new Error('ruta local absoluta inválida')
  }
  return fileURLToPath(`file://${raw.replace(/[?#]/g, encodeURIComponent)}`, { windows })
}

/** Hub-internal variables (JWT secret, bootstrap token, Electron-as-Node switch) that third-party children must not inherit. */
const PRIVATE_ENV = /^(?:AGENTHUB_|ELECTRON_RUN_AS_NODE$)/i

/**
 * Environment for third-party children (MCP servers, agent CLIs): the current one minus the hub's private
 * variables, with each layer applied in order and `undefined` removing a key.
 *
 * On Windows variable names are case-insensitive but a plain object copy is not: `{ ...process.env, PATH }`
 * ends up with both `Path` and `PATH`, and Node hands the child only the first in sort order. Keys are
 * upper-cased there so overrides replace instead of duplicating, and so the MCP SDK's own `PATH`/`SYSTEMROOT`
 * defaults merge into the same entries.
 */
export function childEnv(...layers: Array<Record<string, string | undefined> | undefined>): Record<string, string> {
  const env: Record<string, string> = {}
  const apply = (key: string, value: string | undefined) => {
    const name = WINDOWS ? key.toUpperCase() : key
    if (value === undefined) delete env[name]
    else env[name] = value
  }
  for (const [key, value] of Object.entries(process.env)) if (!PRIVATE_ENV.test(key)) apply(key, value)
  for (const layer of layers) for (const [key, value] of Object.entries(layer ?? {})) apply(key, value)
  return env
}

/** Rust target of the Windows build, as the npm package of Codex names its folders. */
const CODEX_WINDOWS_TARGETS: Record<string, string> = { x64: 'x86_64-pc-windows-msvc', arm64: 'aarch64-pc-windows-msvc' }

/**
 * Native binary that npm's Codex launcher (`@openai/codex/bin/codex.js`) would start on Windows, with the
 * variables the launcher adds to its environment.
 *
 * The launcher starts `codex.exe` with inherited stdio and without `windowsHide`. Run by a process that has no
 * console (the desktop app's runtime), Windows then gives `codex.exe` a console of its own, and its window stays
 * on screen while Codex runs, whatever options the launcher itself was started with. Starting the binary directly
 * leaves `windowsHide` to the caller and removes one process per run.
 *
 * Undefined when `script` is not that launcher or its package has a layout this does not know: the caller then
 * runs the script as before.
 */
export function codexNativeLaunch(script: string, env: Record<string, string | undefined> = process.env,
  arch: string = process.arch, windows = WINDOWS): { command: string; env: Record<string, string> } | undefined {
  const target = CODEX_WINDOWS_TARGETS[arch]
  if (!windows || !target || basename(script) !== 'codex.js') return undefined
  try {
    const pkg = realpathSync(join(dirname(script), '..'))
    if (JSON.parse(readFileSync(join(pkg, 'package.json'), 'utf8')).name !== '@openai/codex') return undefined
    // Current releases install the binary as an optional per-platform package; older ones bundle every target.
    const roots = [join(pkg, 'vendor')]
    try { roots.unshift(join(dirname(createRequire(join(pkg, 'bin', 'codex.js')).resolve(`@openai/codex-win32-${arch}/package.json`)), 'vendor')) } catch { /* bundled layout */ }
    for (const root of roots) for (const folder of ['bin', 'codex']) {
      const command = join(root, target, folder, 'codex.exe')
      if (!existsSync(command)) continue
      // Only the bundled layout needs its tools (rg) on PATH; the current binary finds them next to itself.
      const tools = join(root, target, 'path')
      const pathKey = Object.keys(env).filter(key => key.toUpperCase() === 'PATH').sort()[0]
      return { command, env: { CODEX_MANAGED_BY_NPM: '1', CODEX_MANAGED_PACKAGE_ROOT: pkg,
        ...(existsSync(tools) ? { PATH: [tools, ...(pathKey ? [env[pathKey]!] : [])].filter(Boolean).join(';') } : {}) } }
    }
  } catch { /* unreadable installation: keep the launcher */ }
  return undefined
}

type Killable = Pick<ChildProcess, 'pid' | 'kill' | 'exitCode' | 'signalCode'>

/**
 * Ends a child and everything it started.
 *
 * On Windows `kill()` is TerminateProcess of that single process whatever the signal, so whatever runs behind a
 * cmd.exe/npx wrapper or a CLI host survives. `taskkill /T` walks the parent links instead, which only works
 * while the root is still alive: call this before any plain `kill()` of the same child.
 */
export function killTree(child: Killable | number, signal: NodeJS.Signals = 'SIGTERM'): void {
  if (typeof child === 'number') {
    const pid = child
    child = { pid, exitCode: null, signalCode: null, kill: (s?: NodeJS.Signals | number) => process.kill(pid, s) }
  }
  if (WINDOWS && child.pid && child.exitCode === null && child.signalCode === null) {
    const taskkill = join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'taskkill.exe')
    const result = spawnSync(taskkill, ['/pid', String(child.pid), '/T', '/F'], { stdio: 'ignore', windowsHide: true, timeout: 5000 })
    if (result.status === 0) return
  }
  try { child.kill(signal) } catch { /* already gone */ }
}

const BUSY = new Set(['EPERM', 'EACCES', 'EBUSY'])
const RENAME_DELAYS = [20, 40, 80, 160, 320, 640, 1000, 1000]

function busy(error: unknown, attempt: number): boolean {
  return WINDOWS && attempt < RENAME_DELAYS.length && BUSY.has(String((error as NodeJS.ErrnoException).code))
}

/**
 * `rename` that tolerates Windows' transient sharing violations: antivirus scanners, the search indexer and
 * other processes reading the target briefly hold files, and the replace fails with EPERM/EACCES/EBUSY (the
 * same codes graceful-fs retries). Elsewhere it is a plain rename.
 */
export async function renameRetry(from: string, to: string): Promise<void> {
  for (let attempt = 0; ; attempt += 1) {
    try { return await rename(from, to) } catch (error) {
      if (!busy(error, attempt)) throw error
      await sleep(RENAME_DELAYS[attempt])
    }
  }
}

export function renameRetrySync(from: string, to: string): void {
  for (let attempt = 0; ; attempt += 1) {
    try { return renameSync(from, to) } catch (error) {
      if (!busy(error, attempt)) throw error
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, RENAME_DELAYS[attempt])
    }
  }
}

/**
 * Calls `onOrphan` once when the process that launched this one is gone, and returns a function that stops the watch.
 *
 * It stays inactive when the initial parent is PID 1 or lower (launchd, init or a container entrypoint started it on purpose),
 * when `AGENTHUB_STDIN_LIFELINE=1` (the desktop app already covers this through stdin) and when `AGENTHUB_EXIT_WITH_PARENT=0`.
 * Elsewhere it polls: the parent changed (POSIX reparenting), or the initial parent no longer exists (Windows keeps the old ppid).
 * EPERM means the parent exists but belongs to another user, so it does not count as gone.
 */
export function exitWithParent(onOrphan: () => void, options: { intervalMs?: number } = {}): () => void {
  const initial = process.ppid
  if (initial <= 1 || process.env.AGENTHUB_STDIN_LIFELINE === "1" || process.env.AGENTHUB_EXIT_WITH_PARENT === "0") return () => undefined
  let fired = false
  const gone = (): boolean => {
    if (process.ppid !== initial) return true
    try {
      process.kill(initial, 0)
      return false
    } catch (error) {
      return (error as NodeJS.ErrnoException).code === "ESRCH"
    }
  }
  const timer = setInterval(() => {
    if (fired || !gone()) return
    fired = true
    clearInterval(timer)
    onOrphan()
  }, options.intervalMs ?? 2000)
  timer.unref()
  return () => clearInterval(timer)
}
