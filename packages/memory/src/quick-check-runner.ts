import { lstatFileIdentity } from "./migration-identity.js"
import { spawn } from "node:child_process"
import { existsSync } from "node:fs"
import { fileURLToPath } from "node:url"

function childCommand(file: string): { command: string; args: string[] } {
  const compiled = new URL("./quick-check-child.js", import.meta.url)
  if (existsSync(fileURLToPath(compiled))) return { command: process.execPath, args: [fileURLToPath(compiled), file] }
  const source = fileURLToPath(new URL("./quick-check-child.ts", import.meta.url))
  let loader = "tsx"
  try { loader = import.meta.resolve("tsx") } catch { /* resolved by the child's cwd */ }
  return { command: process.execPath, args: ["--import", loader, source, file] }
}

/** Runs quick_check outside the service so its cache and worker heap never stay resident. */
export function runQuickCheckChild(file: string, timeoutMs = 600_000): Promise<string[]> {
  return new Promise((resolve, reject) => {
    const { command, args } = childCommand(file)
    let child: ReturnType<typeof spawn>
    try {
      const identity = lstatFileIdentity(file)
      if (!identity) throw new Error("quick_check_identity_unavailable")
      child = spawn(command, [...args, identity.dev, identity.ino, String(process.pid)], {
        env: { ...process.env, ELECTRON_RUN_AS_NODE: "1" },
        stdio: ["ignore", "pipe", "pipe", "ipc"],
        windowsHide: true,
      })
    } catch (error) {
      reject(error instanceof Error ? error : new Error(String(error)))
      return
    }
    let stdout = "", stderr = "", settled = false
    const timer = setTimeout(() => {
      if (settled) return
      settled = true
      child.kill("SIGKILL")
      reject(new Error("quick_check_timeout"))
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
    child.on("error", error => finish(() => reject(error)))
    child.on("close", code => finish(() => {
      const line = stdout.trim().split("\n").at(-1) ?? ""
      let result: { ok?: boolean; result?: string[]; error?: string } | null = null
      try { result = JSON.parse(line) } catch { /* reported below */ }
      if (code !== 0 || !result?.ok || !Array.isArray(result.result)) {
        reject(new Error(result?.error || stderr.trim().slice(-2000) || line.slice(-2000) || `quick_check_exit_${code}`))
        return
      }
      resolve(result.result)
    }))
  })
}
