// The object 1.0.2 reads from each TOML text of stdin, or null when its parser rejects it.
import { createRequire } from "node:module"
import { join } from "node:path"

const toml = createRequire(join(process.env.REPOSITORY, "packages/daemon/dist/adapters/atomic.js"))("@iarna/toml")
let input = ""
for await (const chunk of process.stdin) input += chunk
process.stdout.write(JSON.stringify(JSON.parse(input).map((text) => {
  try {
    return toml.parse(text)
  } catch {
    return null
  }
})))
