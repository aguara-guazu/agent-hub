// The diarization of the steps: what each track holds is written beside the recording.
import { found } from "./sidecar.mjs"

export async function diarize(_assets, pcm, _signal, speech) {
  globalThis.calls.push(["diarize", found(pcm).track, speech ?? null])
  return { turns: found(pcm).read("turns", []), voices: found(pcm).read("voices", []) }
}
export async function voiceprint(_assets, pcm, intervals) {
  globalThis.calls.push(["voiceprint", found(pcm).track, intervals])
  return found(pcm).read("voiceprint", null)
}
