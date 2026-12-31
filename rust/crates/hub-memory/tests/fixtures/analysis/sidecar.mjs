// models.json of a recording says, by track and by model, what is found in it, or "fail".
import { readFileSync } from "node:fs"
import { basename, dirname, join } from "node:path"
const { MemoryError } = await import(`file://${process.env.REPOSITORY}/packages/memory/dist/contracts.js`)

export function found(pcm) {
  const track = basename(pcm, ".f32")
  const all = JSON.parse(readFileSync(join(dirname(pcm), "models.json"), "utf8"))
  return {
    track,
    read(model, otherwise) {
      const value = all[track]?.[model]
      if (value === "fail") throw new MemoryError(422, `no ${model}`)
      return value === undefined ? otherwise : value
    },
  }
}
