// The page of the tab of 1.0.3, driven by one command for each line of stdin.
import { join } from "node:path"
import { createInterface } from "node:readline"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(join(process.env.REPOSITORY, path)).href)
const { openSpeakerTab } = await load("desktop/dist/modules/transcriptions/speaker-tab-server.js")
const { setActiveLanguage } = await load("desktop/dist/i18n.js")

const calls = []
const tab = await openSpeakerTab(process.env.SCRIPT, async (at, tile, image, connected) => {
  const width = new DataView(image).getUint32(16)
  if (width === 99) await new Promise(resolve => setTimeout(resolve, 600))
  calls.push([tile, image.byteLength, connected()])
  return tile
})
process.stdout.write(`${JSON.stringify(tab.url)}\n`)
for await (const line of createInterface({ input: process.stdin })) {
  const [command, value] = JSON.parse(line)
  if (command === "sample") tab.sample(value)
  if (command === "language") setActiveLanguage(value)
  if (command === "close") tab.close()
  process.stdout.write(`${JSON.stringify(command === "calls" ? calls.splice(0) : null)}\n`)
}
