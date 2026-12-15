import { createRequire } from "node:module"

const load = createRequire(import.meta.url)

// Synchronous validation stays on the extraction path, outside core startup.
export function jsonValidator2020() {
  return (load("ajv/dist/2020.js") as typeof import("ajv/dist/2020.js")).Ajv2020
}
