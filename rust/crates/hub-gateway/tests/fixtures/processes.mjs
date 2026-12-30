// What 1.0.1 answers about processes, for the same input.
import { pathToFileURL } from "node:url"

const dist = (file) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/gateway/dist/${file}`).href)
const { legacyGateways } = await dist("legacy-gateways.js")
const { inspectNativeProcess } = await dist("native-process.js")
const { listing, runtime, self, pids } = JSON.parse(process.argv[2])
process.stdout.write(`${JSON.stringify({
  legacy: await legacyGateways(runtime, async () => listing, self),
  processes: await Promise.all(pids.map(async (pid) => (await inspectNativeProcess(pid)) ?? null)),
})}\n`)
