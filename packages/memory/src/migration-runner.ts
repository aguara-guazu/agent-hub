import { spawn } from 'node:child_process'
import { existsSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

export interface ChildMigrationResult {
  ok: true
  dev: number
  ino: number
  versions: number[]
  quick_check: string
}

/** Every child-side migration failure crosses the same typed boundary. */
export class MemoryMigrationError extends Error {
  readonly code = 'memory_migration_failed'
  constructor(readonly detail: string) {
    super('memory_migration_failed')
    this.name = 'MemoryMigrationError'
  }
}

function childScript(): string {
  const compiled = new URL('./migration-child.js', import.meta.url)
  return fileURLToPath(existsSync(fileURLToPath(compiled)) ? compiled : new URL('./migration-child.ts', import.meta.url))
}

/**
 * Migrations run in a short-lived process so the V8/JS working set of the
 * migration never stays in the long-lived service. The child owns the data lock.
 */
export function runMigrationChild(file: string, timeoutMs = 600_000): Promise<ChildMigrationResult> {
  return new Promise((resolve, reject) => {
    let child: ReturnType<typeof spawn>
    try {
      child = spawn(process.execPath, [childScript(), file], {
        env: { ...process.env, ELECTRON_RUN_AS_NODE: '1' },
        stdio: ['ignore', 'pipe', 'pipe'],
        windowsHide: true,
      })
    } catch (error) {
      reject(new MemoryMigrationError(`spawn: ${error instanceof Error ? error.message : String(error)}`))
      return
    }
    let stdout = '', stderr = '', settled = false
    const timer = setTimeout(() => {
      if (settled) return
      settled = true
      child.kill('SIGKILL')
      reject(new MemoryMigrationError('timeout'))
    }, timeoutMs)
    const finish = (action: () => void) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      action()
    }
    child.stdout!.setEncoding('utf8')
    child.stderr!.setEncoding('utf8')
    child.stdout!.on('data', chunk => { stdout += chunk })
    child.stderr!.on('data', chunk => { stderr += chunk })
    child.on('error', error => finish(() => reject(new MemoryMigrationError(`spawn: ${error.message}`))))
    child.on('exit', (code, signal) => finish(() => {
      const line = stdout.trim().split('\n').at(-1) ?? ''
      let result: Partial<ChildMigrationResult> & { error?: string } | null = null
      try { result = JSON.parse(line) } catch { /* reported below */ }
      if (code !== 0 || !result?.ok) {
        const detail = result?.error || stderr.trim().slice(-2000) || line.slice(-2000)
        reject(new MemoryMigrationError(`exit=${code} signal=${signal ?? ''} ${detail}`.trim()))
        return
      }
      if (result.quick_check !== 'ok' || !Array.isArray(result.versions)
        || typeof result.dev !== 'number' || typeof result.ino !== 'number') {
        reject(new MemoryMigrationError('resultado inválido del hijo'))
        return
      }
      resolve(result as ChildMigrationResult)
    }))
  })
}