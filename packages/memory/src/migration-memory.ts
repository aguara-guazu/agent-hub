import { applyMigrations, type MigrationExecutor } from "./migration-apply.js"
import { validateMigrationVersions } from "./migration-state.js"

/** In-process path for private in-memory databases, which no child can share. */
export async function migrateMemorySchema(executor: MigrationExecutor, versions: readonly number[]): Promise<number> {
  if (validateMigrationVersions(versions) === "current") return 0
  return applyMigrations(executor, new Set(versions))
}
