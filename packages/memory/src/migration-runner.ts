import { spawn } from "node:child_process"
import { existsSync } from "node:fs"
import { fileURLToPath } from "node:url"

export interface ChildMigrationResult {
  ok: true
  dev: string
  ino: string
  versions: number[]
  applied?: number
}

/** Every child-side migration failure crosses the same typed boundary. */
export class MemoryMigrationError extends Error {
  readonly code: string
  constructor(readonly detail: string, code = "memory_migration_failed") {
    super(code)
    this.name = "MemoryMigrationError"
    this.code = code
  }
}

function childCommand(file: string): { command: string; args: string[] } {
  const compiled = new URL("./migration-child.js", import.meta.url)
  if (existsSync(fileURLToPath(compiled))) return { command: process.execPath, args: [fileURLToPath(compiled), file] }
  // Source checkouts run the TypeScript child through the workspace loader.
  const source = fileURLToPath(new URL("./migration-child.ts", import.meta.url))
  let loader = "tsx"
  try { loader = import.meta.resolve("tsx") } catch { /* resolved by the child's cwd */ }
  return { command: process.execPath, args: ["--import", loader, source, file] }
}

/**
 * Migrations run in a short-lived process so the V8/JS working set of the
 * migration never stays in the long-lived service. The child owns the data lock.
 */
export function runMigrationChild(file: string, timeoutMs = 600_000, options: { quickCheck?: boolean } = {}): Promise<ChildMigrationResult> {
  return new Promise((resolve, reject) => {
    let child: ReturnType<typeof spawn>
    const { command, args } = childCommand(file)
    try {
      child = spawn(command, args, {
        env: {
          ...process.env,
          ELECTRON_RUN_AS_NODE: "1",
          AGENTHUB_MIGRATION_PARENT_PID: String(process.pid),
          AGENTHUB_MIGRATION_TIMEOUT_MS: String(timeoutMs),
          AGENTHUB_MIGRATION_QUICK_CHECK: options.quickCheck ? "1" : "0",
        },
        stdio: ["ignore", "pipe", "pipe", "ipc"],
        windowsHide: true,
      })
    } catch (error) {
      reject(new MemoryMigrationError(`spawn: ${error instanceof Error ? error.message : String(error)}`))
      return
    }
    let stdout = "", stderr = "", settled = false
    const timer = setTimeout(() => {
      if (settled) return
      settled = true
      child.kill("SIGKILL")
      reject(new MemoryMigrationError("timeout"))
    }, timeoutMs)
    const finish = (action: () => void) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      action()
    }
    child.stdout!.setEncoding("utf8")
    child.stderr!.setEncoding("utf8")
    child.stdout!.on("data", chunk => { stdout += chunk })
    child.stderr!.on("data", chunk => { stderr += chunk })
    child.on("error", error => finish(() => reject(new MemoryMigrationError(`spawn: ${error.message}`))))
    child.on("exit", (code, signal) => finish(() => {
      const line = stdout.trim().split("\n").at(-1) ?? ""
      let result: (Partial<ChildMigrationResult> & { error?: string; code?: string }) | null = null
      try { result = JSON.parse(line) } catch { /* reported below */ }
      if (code !== 0 || !result?.ok) {
        const detail = result?.error || stderr.trim().slice(-2000) || line.slice(-2000)
        reject(new MemoryMigrationError(`exit=${code} signal=${signal ?? ""} ${detail}`.trim(), result?.code))
        return
      }
      if (!Array.isArray(result.versions) || typeof result.dev !== "string" || typeof result.ino !== "string"
        || !/^\d+$/.test(result.dev) || !/^\d+$/.test(result.ino) || result.dev === "0" || result.ino === "0") {
        reject(new MemoryMigrationError("resultado inválido del hijo"))
        return
      }
      resolve(result as ChildMigrationResult)
    }))
  })
}