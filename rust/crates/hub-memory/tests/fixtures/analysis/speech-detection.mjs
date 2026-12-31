// The detector of the steps: what each track finds is written beside the recording.
import { pathToFileURL } from "node:url"
import { found } from "./sidecar.mjs"
const detector = `${process.env.REPOSITORY}/packages/memory/dist/speech-detection.js`
export const { speechWindows } = await import(pathToFileURL(detector).href)

export async function detectSpeech(_assets, pcm) {
  globalThis.calls.push(["speech", found(pcm).track])
  return found(pcm).read("speech", [])
}
