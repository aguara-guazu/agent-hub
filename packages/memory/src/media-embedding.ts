import type { MemoryStore } from "./store.js"

/** True when a fragment still needs its text embedding; media fragments are embedded separately. */
export const MEDIA_EMBEDDING_PENDING = `COALESCE(f.metadata->>'media_embedding','false') NOT IN ('true','1',1)`

export function hasMediaEmbedding(value: unknown): boolean {
  return value === true || value === 1 || value === "1" || value === "true"
}

/** Models currently in use, so wildcard dirty hints fan out without scanning embedding rows. */
export async function catalogModels(store: MemoryStore, models: string[]): Promise<void> {
  const unique = [...new Set(models.filter(Boolean))]
  if (!unique.length) return
  await store.db.query("INSERT INTO index_models(model) SELECT value FROM json_each($1) WHERE true ON CONFLICT(model) DO NOTHING", [JSON.stringify(unique)])
}