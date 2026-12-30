// The tools of the TypeScript build named by REPOSITORY, as `src/tools.json` keeps them.
import { pathToFileURL } from "node:url"

const { memoryTools } = await import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/operations.js`).href)
process.stdout.write(`${JSON.stringify(memoryTools, null, 1)}\n`)
