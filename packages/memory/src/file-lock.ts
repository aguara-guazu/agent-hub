import { spawn, spawnSync } from "node:child_process"
import { randomUUID } from "node:crypto"
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { mkdir, rm, writeFile } from "node:fs/promises"
import { dirname } from "node:path"

export interface LockOwner {
  pid: number
  started: string
  token: string
}

export interface LockOptions {
  timeoutMs?: number
  staleMs?: number
  retryMs?: number
}

interface LockHelper {
  command: string
  args: string[]
}

const PERL_HELPER = String.raw`
use strict;
use warnings;
use Fcntl qw(:flock);
my $path = $ENV{AGENTHUB_LOCK_PATH};
my $ready = $ENV{AGENTHUB_LOCK_READY};
my $released = $ENV{AGENTHUB_LOCK_RELEASED};
open(my $lock, "+>>", $path) or exit 2;
flock($lock, LOCK_EX) or exit 3;
if (open(my $signal, ">", $ready)) { print $signal "locked"; close($signal); } else { exit 4; }
my $input = do { local $/; <STDIN> };
flock($lock, LOCK_UN);
close($lock);
if (open(my $done, ">", $released)) { print $done "released"; close($done); }
exit 0;
`

const PYTHON_HELPER = String.raw`
import fcntl, os, sys
path = os.environ["AGENTHUB_LOCK_PATH"]
ready = os.environ["AGENTHUB_LOCK_READY"]
released = os.environ["AGENTHUB_LOCK_RELEASED"]
lock = open(path, "a+b")
fcntl.flock(lock.fileno(), fcntl.LOCK_EX)
with open(ready, "w") as signal:
    signal.write("locked")
sys.stdin.read()
fcntl.flock(lock.fileno(), fcntl.LOCK_UN)
lock.close()
with open(released, "w") as done:
    done.write("released")
`

const WINDOWS_HELPER = `
$ErrorActionPreference = 'Stop'
$path = $env:AGENTHUB_LOCK_PATH
$ready = $env:AGENTHUB_LOCK_READY
$released = $env:AGENTHUB_LOCK_RELEASED
$lock = [System.IO.File]::Open($path, [System.IO.FileMode]::OpenOrCreate, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::ReadWrite)
try {
  $lock.Lock(0, [long]::MaxValue)
  [System.IO.File]::WriteAllText($ready, 'locked')
  [Console]::In.ReadToEnd() | Out-Null
  $lock.Unlock(0, [long]::MaxValue)
} finally {
  $lock.Dispose()
  [System.IO.File]::WriteAllText($released, 'released')
}
`

let resolvedHelper: LockHelper | null | undefined

function lockHelper(): LockHelper {
  if (resolvedHelper !== undefined) {
    if (!resolvedHelper) throw new Error("snapshot_lock_helper_unavailable")
    return resolvedHelper
  }
  if (process.platform === "win32") {
    const script = Buffer.from(WINDOWS_HELPER, "utf16le").toString("base64")
    resolvedHelper = { command: "powershell.exe", args: ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", script] }
    return resolvedHelper
  }
  const perl = ["/usr/bin/perl", "/usr/local/bin/perl", "/opt/homebrew/bin/perl"].find(path => existsSync(path))
  if (perl) {
    resolvedHelper = { command: perl, args: ["-e", PERL_HELPER] }
    return resolvedHelper
  }
  const python = ["/usr/bin/python3", "/usr/local/bin/python3", "/opt/homebrew/bin/python3"].find(path => existsSync(path))
  if (python) {
    resolvedHelper = { command: python, args: ["-c", PYTHON_HELPER] }
    return resolvedHelper
  }
  resolvedHelper = null
  throw new Error("snapshot_lock_helper_unavailable")
}

function linuxBirth(pid: number): string | null | undefined {
  try {
    const stat = readFileSync(`/proc/${pid}/stat`, "utf8")
    const boot = readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim()
    const ticks = stat.slice(stat.lastIndexOf(")") + 2).split(" ")[19]
    return ticks && /^\d+$/.test(ticks) && boot ? `linux:${boot}:${ticks}` : undefined
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === "ENOENT" ? null : undefined
  }
}

/** null proves the process is gone; undefined means it cannot be inspected. */
function processBirth(pid: number): string | null | undefined {
  if (!Number.isSafeInteger(pid) || pid < 1) return undefined
  if (process.platform === "linux") return linuxBirth(pid)
  if (process.platform === "win32") {
    const script = `$p=Get-CimInstance Win32_Process -Filter 'ProcessId = ${pid}'; if($p){$p.CreationDate.ToUniversalTime().ToString('o')}`
    const result = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script], { encoding: "utf8", timeout: 5_000, windowsHide: true })
    if (result.error) return undefined
    const value = result.stdout.trim()
    return value ? value : null
  }
  const result = spawnSync("/bin/ps", ["-p", String(pid), "-o", "lstart="], { encoding: "utf8", timeout: 1_000, env: { ...process.env, LC_ALL: "C" } })
  if (result.error) return undefined
  if (result.status !== 0) return null
  return result.stdout.trim().replace(/\s+/g, " ") || undefined
}

const selfStart = processBirth(process.pid) ?? `unknown:${process.pid}`

function readOwner(path: string): LockOwner | null {
  try {
    const value = JSON.parse(readFileSync(path, "utf8")) as Partial<LockOwner>
    if (typeof value.pid !== "number" || typeof value.started !== "string" || typeof value.token !== "string") return null
    return value as LockOwner
  } catch { return null }
}

function ownerAlive(owner: LockOwner): boolean | undefined {
  if (owner.pid === process.pid) return owner.started === selfStart
  if (owner.started.startsWith("unknown:")) return undefined
  const birth = processBirth(owner.pid)
  if (birth === null) return false
  if (birth === undefined) return undefined
  if (!owner.started) return undefined
  return birth === owner.started
}

function ownerForSelf(): LockOwner {
  return { pid: process.pid, started: selfStart, token: randomUUID() }
}

function helperEnvironment(lock: string, ready: string, released: string): NodeJS.ProcessEnv {
  return {
    ...process.env,
    AGENTHUB_LOCK_PATH: lock,
    AGENTHUB_LOCK_READY: ready,
    AGENTHUB_LOCK_RELEASED: released,
  }
}

function spawnLockHelper(lock: string, ready: string, released: string) {
  const helper = lockHelper()
  return spawn(helper.command, helper.args, {
    env: helperEnvironment(lock, ready, released),
    stdio: ["pipe", "ignore", "ignore"],
    windowsHide: true,
  })
}

function childDone(child: ReturnType<typeof spawn>): boolean {
  return child.exitCode !== null || child.signalCode !== null
}

async function acquire(path: string, options: LockOptions): Promise<() => Promise<void>> {
  const timeout = options.timeoutMs ?? 30_000, retry = Math.max(5, options.retryMs ?? 10)
  const started = Date.now(), token = randomUUID()
  const ready = `${path}.${token}.ready`, released = `${path}.${token}.released`
  await mkdir(dirname(path), { recursive: true, mode: 0o700 })
  await rm(ready, { force: true }).catch(() => undefined)
  await rm(released, { force: true }).catch(() => undefined)
  const child = spawnLockHelper(path, ready, released)
  let spawnError: Error | null = null
  child.once("error", error => { spawnError = error })
  const exited = new Promise<void>(resolve => { child.once("exit", () => resolve()) })
  try {
    while (!existsSync(ready)) {
      if (spawnError) throw spawnError
      if (childDone(child)) throw new Error("snapshot_lock_unavailable")
      if (Date.now() - started > timeout) throw new Error("snapshot_lock_timeout")
      await new Promise(resolve => setTimeout(resolve, retry))
    }
    await writeFile(path, JSON.stringify(ownerForSelf()), "utf8").catch(() => undefined)
    let releasedOnce = false
    return async () => {
      if (releasedOnce) return
      releasedOnce = true
      try { child.stdin.end() } catch { /* already closed */ }
      await Promise.race([exited, new Promise(resolve => setTimeout(resolve, 1_000))])
      if (!childDone(child)) child.kill("SIGKILL")
      await rm(ready, { force: true }).catch(() => undefined)
      await rm(released, { force: true }).catch(() => undefined)
    }
  } catch (error) {
    if (!childDone(child)) child.kill("SIGKILL")
    await Promise.race([exited, new Promise(resolve => setTimeout(resolve, 100))])
    await rm(ready, { force: true }).catch(() => undefined)
    await rm(released, { force: true }).catch(() => undefined)
    throw error
  }
}

function acquireSync(path: string, options: LockOptions): () => void {
  const timeout = options.timeoutMs ?? 30_000, retry = Math.max(5, options.retryMs ?? 10)
  const started = Date.now(), token = randomUUID(), sleeper = new Int32Array(new SharedArrayBuffer(4))
  const ready = `${path}.${token}.ready`, released = `${path}.${token}.released`
  mkdirSync(dirname(path), { recursive: true, mode: 0o700 })
  rmSync(ready, { force: true })
  rmSync(released, { force: true })
  const child = spawnLockHelper(path, ready, released)
  try {
    while (!existsSync(ready)) {
      if (Date.now() - started > timeout) throw new Error("snapshot_lock_timeout")
      Atomics.wait(sleeper, 0, 0, retry)
    }
    writeFileSync(path, JSON.stringify(ownerForSelf()), "utf8")
    let releasedOnce = false
    return () => {
      if (releasedOnce) return
      releasedOnce = true
      try { child.stdin.end() } catch { /* already closed */ }
      const deadline = Date.now() + 1_000
      while (!existsSync(released) && Date.now() < deadline) Atomics.wait(sleeper, 0, 0, retry)
      if (!existsSync(released) && !childDone(child)) child.kill("SIGKILL")
      rmSync(ready, { force: true })
      rmSync(released, { force: true })
    }
  } catch (error) {
    if (!childDone(child)) child.kill("SIGKILL")
    rmSync(ready, { force: true })
    rmSync(released, { force: true })
    throw error
  }
}

export function acquireFileLockSync(path: string, options: LockOptions = {}): () => void {
  return acquireSync(path, options)
}

export function acquireFileLock(path: string, options: LockOptions = {}): Promise<() => Promise<void>> {
  return acquire(path, options)
}

export function lockOwnerAlive(path: string): boolean | undefined {
  if (!existsSync(path)) return false
  const owner = readOwner(path)
  return owner ? ownerAlive(owner) : undefined
}

export function lockOwner(path: string): LockOwner | null {
  return readOwner(path)
}