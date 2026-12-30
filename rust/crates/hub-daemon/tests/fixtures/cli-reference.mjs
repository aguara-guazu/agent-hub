// The command line of the 1.0.x daemon, as the packaged desktop app runs it: with Electron as its
// runtime, which is what gives the command with the stable launcher.
import { pathToFileURL } from "node:url"

Object.defineProperty(process.versions, "electron", { value: "1" })
Object.defineProperty(process, "execPath", { value: process.env.REFERENCE_EXECUTABLE })
const { main } = await import(pathToFileURL(`${process.env.REPOSITORY}/packages/daemon/dist/cli.js`).href)
try {
  process.exit(await main(process.argv.slice(2)))
} catch (error) {
  process.stderr.write(`${error.message}\n`)
  process.exit(1)
}
