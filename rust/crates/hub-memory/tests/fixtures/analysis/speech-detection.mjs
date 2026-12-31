// The detector of the steps: what each track finds is written beside the recording.
import { found } from "./sidecar.mjs"
export { speechWindows } from "../../../../../../packages/memory/dist/speech-detection.js"

export async function detectSpeech(_assets, pcm) {
  globalThis.calls.push(["speech", found(pcm).track])
  return found(pcm).read("speech", [])
}
