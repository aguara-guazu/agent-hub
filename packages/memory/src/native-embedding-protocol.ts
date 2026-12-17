import type { MediaEmbedding, SpeechResult } from "./transcriptions/media-models.js"

export const MAX_EMBED_TEXTS = 64
export const MAX_EMBED_TEXT_CHARS = 20_000
export const MAX_AUDIO_SAMPLES = 30 * 16_000
export const MAX_MEDIA_BYTES = 64 * 1024 * 1024
export const MAX_VIDEO_FRAMES = 360
export const MAX_VIDEO_TOTAL_BYTES = 512 * 1024 * 1024
export const MAX_VIDEO_SECONDS = 30 * 60

function invalid(field: string): never {
  throw new Error(`El motor local recibió ${field} inválido`)
}

function bytes(value: unknown, field: string): Uint8Array {
  // Buffer is a Uint8Array with a pooled backing store; copy the visible bytes instead of its whole slab.
  if (!(value instanceof Uint8Array)) invalid(field)
  if (value.byteLength === 0 || value.byteLength > MAX_MEDIA_BYTES) invalid(field)
  const copy = new Uint8Array(value.byteLength)
  copy.set(value)
  return copy
}

export function audioSamples(value: unknown): Float32Array {
  if (!(value instanceof Float32Array)) invalid("audio")
  if (value.length === 0 || value.length > MAX_AUDIO_SAMPLES) invalid("audio")
  for (let index = 0; index < value.length; index++) if (!Number.isFinite(value[index])) invalid("audio")
  return new Float32Array(value)
}

export function embeddingTexts(value: unknown): string[] {
  if (!Array.isArray(value) || value.length === 0 || value.length > MAX_EMBED_TEXTS) invalid("textos")
  return value.map(text => {
    if (typeof text !== "string" || text.length > MAX_EMBED_TEXT_CHARS) invalid("textos")
    return text
  })
}

export function embeddingMedia(value: unknown): MediaEmbedding {
  if (!value || typeof value !== "object") invalid("contenido multimedia")
  const media = value as Record<string, unknown>
  if (media.kind === "image") return { kind: "image", image: bytes(media.image, "imagen") }
  if (media.kind === "audio") return { kind: "audio", audio: audioSamples(media.audio) }
  if (media.kind === "video") {
    if (!Array.isArray(media.frames) || media.frames.length === 0 || media.frames.length > MAX_VIDEO_FRAMES) invalid("video")
    if (typeof media.duration !== "number" || !Number.isFinite(media.duration) || media.duration <= 0 || media.duration > MAX_VIDEO_SECONDS) invalid("video")
    let total = 0
    for (const frame of media.frames) {
      if (!(frame instanceof Uint8Array) || frame.byteLength === 0 || frame.byteLength > MAX_MEDIA_BYTES) invalid("video")
      total += frame.byteLength
      if (total > MAX_VIDEO_TOTAL_BYTES) invalid("video")
    }
    return { kind: "video", frames: media.frames.map(frame => bytes(frame, "video")), duration: media.duration }
  }
  return invalid("contenido multimedia")
}

export function speechLanguage(value: unknown): string {
  if (typeof value !== "string" || value.length === 0 || value.length > 20) invalid("idioma")
  return value
}

export function speechResult(value: unknown): SpeechResult {
  if (!value || typeof value !== "object") invalid("transcripción")
  const result = value as Record<string, unknown>
  if (typeof result.text !== "string" || !Array.isArray(result.chunks)) invalid("transcripción")
  const chunks = result.chunks.map(chunk => {
    if (!chunk || typeof chunk !== "object") invalid("transcripción")
    const item = chunk as Record<string, unknown>
    const timestamp = item.timestamp
    if (typeof item.text !== "string" || !Array.isArray(timestamp) || timestamp.length !== 2) invalid("transcripción")
    const start = timestamp[0], end = timestamp[1]
    if (typeof start !== "number" || !Number.isFinite(start) || (end !== null && (typeof end !== "number" || !Number.isFinite(end)))) invalid("transcripción")
    return { text: item.text, timestamp: [start, end] as [number, number | null] }
  })
  return { text: result.text, chunks }
}