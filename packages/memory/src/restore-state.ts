import { existsSync, readdirSync, readFileSync } from "node:fs"
import { dirname, join } from "node:path"

const BLOCKING = new Set(["restore_prepared", "restoring", "indeterminate"])

function stateDirectories(file: string): string[] {
  const directories = new Set<string>()
  if (process.env.AGENTHUB_MEMORY_DIR) directories.add(join(process.env.AGENTHUB_MEMORY_DIR, "backups"))
  directories.add(join(dirname(file), "backups"))
  directories.add(join(dirname(file), "memory", "backups"))
  return [...directories]
}

/**
 * Returns a blocking restore state for a database file, if any. The shared data lock must
 * already be held by the caller so the answer cannot change before the open.
 */
export function restoreStateBlock(file: string): string | null {
  for (const directory of stateDirectories(file)) {
    if (!existsSync(directory)) continue
    for (const name of readdirSync(directory)) {
      if (name !== "journal.json" && !/^journal-[0-9a-f-]+\.json$/.test(name)) continue
      let state: { state?: unknown; restore_intents?: unknown }
      try {
        state = JSON.parse(readFileSync(join(directory, name), "utf8")) as { state?: unknown; restore_intents?: unknown }
      } catch {
        return "journal_invalid"
      }
      if (typeof state.state !== "string") return "journal_invalid"
      if (BLOCKING.has(state.state)) return state.state
      if (state.restore_intents && state.state !== "restore_complete" && state.state !== "rolled_back" && state.state !== "failed") {
        return "intent_pending"
      }
    }
  }
  return null
}