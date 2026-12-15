import { migrations } from "./migrations.js"

export interface MigrationExecutor {
  exec(sql: string): void | Promise<void>
  query<T = Record<string, unknown>>(sql: string, params?: unknown[]): T[] | Promise<T[]>
}

/** Applies the missing migrations. The caller owns the transaction. */
export async function applyMigrations(executor: MigrationExecutor, applied: ReadonlySet<number>): Promise<number> {
  let count = 0
  for (let i = 0; i < migrations.length; i++) {
    if (applied.has(i + 1)) continue
    await executor.exec(migrations[i]!)
    await executor.query("INSERT INTO schema_versions(version) VALUES($1)", [i + 1])
    count++
  }
  return count
}