import { prepareModelFiles } from "./model-download.js"
import { parentPort, workerData as threadWorkerData } from "node:worker_threads"
import { AutoConfig, AutoModel, AutoTokenizer, AutoProcessor, RawImage, RawVideo, Tensor, matmul, WhisperForConditionalGeneration, AutomaticSpeechRecognitionPipeline, env } from "@huggingface/transformers"
import sharp from "sharp"
import { deflateSync } from "node:zlib"
import { embeddingInput } from "./embedding-model.js"
import { isSpeechProfile, modelProfile, type MediaEmbedding, type InferenceProfile } from "./transcriptions/media-models.js"
import { audioSamples, embeddingMedia, embeddingTexts, speechLanguage } from "./native-embedding-protocol.js"

type WorkerPort = { postMessage(value: any): void; on(event: "message", listener: (message: any) => void): void; close(): void }
const workerData = threadWorkerData ?? JSON.parse(process.env.AGENTHUB_EMBEDDING_WORKER_DATA ?? "{}")
const processPort: WorkerPort = {
  postMessage: value => { process.send?.(value) },
  on: (_event, listener) => { process.on("message", listener) },
  close: () => { process.exit(0) },
}
const port: WorkerPort = (parentPort as WorkerPort | null) ?? processPort

const finish = (message: object) => {
  if (parentPort) { port.postMessage(message); port.close(); return }
  if (process.send) process.send(message, () => process.exit(0))
  else process.exit(0)
}

let disposeModel: (() => Promise<void>) | undefined
let closing = false
let chain: Promise<unknown> = Promise.resolve()
const enqueue = <T>(task: () => Promise<T>): Promise<T> => {
  const next = chain.then(task, task)
  chain = next.catch(() => undefined)
  return next
}
const requestShutdown = (notify: boolean) => {
  if (closing) return
  closing = true
  void enqueue(async () => {
    try { await disposeModel?.() } catch { /* el cierre debe terminar igual */ }
    try {
      if (notify) finish({ type: "stopped" })
      else process.exit(0)
    } catch { process.exit(0) }
  })
}
process.on("disconnect", () => {
  // A native call can block the message queue; disconnect must not wait behind it indefinitely.
  const timer = setTimeout(() => process.exit(0), 5_000)
  timer.unref?.()
  requestShutdown(false)
})

const profile: InferenceProfile = workerData.profile ?? "text", definition = modelProfile(profile)
env.allowRemoteModels = workerData.install === true
// Defense against library metadata lookups that ignore local_files_only: inference cannot make HTTP requests.
if (!workerData.install) globalThis.fetch = async () => { throw new Error("La inferencia local no tiene acceso a la red") }
env.cacheDir = workerData.cache
env.useBrowserCache = false
env.useFSCache = true
let lastProgress = 0
const options = { revision: definition.revision, cache_dir: workerData.cache, local_files_only: !workerData.install,
  progress_callback: (progress: any) => { if (progress.status === "progress_total") return; if (progress.status !== "progress" || Date.now() - lastProgress > 200) { lastProgress = Date.now(); port.postMessage({ type: "progress", progress }) } } }
// The CPU arena extends in power-of-two blocks; under Electron's allocator a block over ~2 GiB aborts the whole
// process (SIGTRAP, not a catchable error). With the arena, EmbeddingGemma 2 crossed it at ~2.5k input tokens.
const session_options = { intraOpNumThreads: 1, interOpNumThreads: 1, enableCpuMemArena: false }
/** Without the arena, 4096 tokens peak at ~2.6 GB RSS per engine and 8192 still aborts the process. */
const MAX_INPUT_TOKENS = 4096
/** A fragment holds ≤1800 characters (≈1300 tokens of prose); text tokenizing past this is invisible padding or encoded data. */
const MAX_TEXT_TOKENS = 2048
const failure = (error: unknown) => port.postMessage({ type: "error", error: error instanceof Error ? error.message : "No se pudo cargar el modelo local" })
async function decodeImage(data: Uint8Array) {
  const { data: pixels, info } = await sharp(Buffer.from(data), { limitInputPixels: 40_000_000 }).rotate().removeAlpha().toColourspace("srgb").raw().toBuffer({ resolveWithObject: true })
  return new RawImage(new Uint8ClampedArray(pixels), info.width, info.height, info.channels)
}
if (workerData.checkRuntime) {
  // Generation (Whisper) also initializes ONNX graphs from bytes rather than file paths.
  const input = new Tensor("float32", [2], [1, 1]), output = await matmul(input, input)
  if (Number(output.data[0]) !== 4) throw new Error("El motor ONNX no pudo ejecutar una operación local")
  input.dispose(); output.dispose()
  finish({ type: "runtime-ready" })
} else try {
  await prepareModelFiles(workerData.cache, profile, workerData.install === true, options.progress_callback)
  if (isSpeechProfile(profile)) {
    const [tokenizer, processor, model] = await Promise.all([
      AutoTokenizer.from_pretrained(definition.repository, options), AutoProcessor.from_pretrained(definition.repository, options),
      WhisperForConditionalGeneration.from_pretrained(definition.repository, { ...options, device: "cpu", dtype: "q8", session_options }),
    ])
    const transcriber = new AutomaticSpeechRecognitionPipeline({ task: "automatic-speech-recognition", tokenizer, processor, model })
    // Load and execute both ONNX sessions before marking the module ready.
    port.postMessage({ type: "validating" })
    await transcriber(new Float32Array(16000), { max_new_tokens: 8, language: "es" })
    disposeModel = async () => { await model.dispose() }
    if (!closing) port.postMessage({ type: "ready" })
    port.on("message", message => {
      if (closing) return
      void enqueue(async () => {
        if (closing) return
        const { audio, language, shutdown: stop } = message && typeof message === "object" ? message : {}
        if (stop) { requestShutdown(true); return }
        try {
          const samples = audioSamples(audio), lang = speechLanguage(language)
          // The caller/pipeline already windows the audio. Transformers.js's seek loop also visits the padded
          // silence and may invent repeated speech there. One bounded decode per window avoids that second pass.
          const config = { language: lang, return_timestamps: true as const, task: "transcribe", chunk_length_s: 30, stride_length_s: 5, max_new_tokens: 440 }
          let result = await transcriber(samples, config)
          const text = (Array.isArray(result) ? result[0]?.text : result.text) ?? ""
          if (text.length > 160 && Buffer.byteLength(text) / deflateSync(text).length > 2.4) {
            // Retry a pathological decode once. Ordinary repeated greetings are not edited or deduplicated.
            result = await transcriber(samples, { ...config, no_repeat_ngram_size: 6 })
          }
          const normalized = Array.isArray(result) ? result[0] : result
          if (!closing) port.postMessage({ type: "result", result: { text: normalized?.text ?? "", chunks: normalized?.chunks ?? [] } })
        }
        catch (error) { failure(error) }
      })
    })
  } else {
    const config: any = await AutoConfig.from_pretrained(definition.repository, options)
    if (profile !== "vision") config.vision_config = null
    if (profile !== "audio") config.audio_config = null
    const tokenizer = await AutoTokenizer.from_pretrained(definition.repository, options)
    const processor = profile === "text" ? null : await AutoProcessor.from_pretrained(definition.repository, options)
    const model = await AutoModel.from_pretrained(definition.repository, { ...options, config, device: "cpu", dtype: "q8", session_options })
    const infer = async (inputs: any) => {
      if (inputs.input_ids.dims[1]! > MAX_INPUT_TOKENS) throw new Error(`El contenido supera el límite de ${MAX_INPUT_TOKENS} tokens de EmbeddingGemma 2`)
      let output: any
      try {
        output = await model(inputs)
        const vector = (output.sentence_embedding.tolist() as number[][])[0]!
        if (vector.length !== 768 || !vector.every(Number.isFinite) || Math.abs(vector.reduce((sum, v) => sum + v * v, 0) - 1) > 0.01) throw new Error("EmbeddingGemma 2 devolvió un vector inválido")
        return vector
      } finally {
        for (const tensor of [...Object.values(output ?? {}), ...Object.values(inputs)] as { dispose?: () => void }[]) tensor?.dispose?.()
      }
    }
    const embedMedia = async (media: MediaEmbedding) => {
      if (!processor) throw new Error("Falta el encoder multimedia")
      if (media.kind === "image") return infer(await (processor as any)(null, await decodeImage(media.image)))
      if (media.kind === "audio") return infer(await (processor as any)(null, null, media.audio))
      const frames: Awaited<ReturnType<typeof decodeImage>>[] = []
      for (let offset = 0; offset < media.frames.length; offset += 6) {
        frames.push(...await Promise.all(media.frames.slice(offset, offset + 6).map(decodeImage)))
      }
      return infer(await (processor as any)(null, null, null, new RawVideo(frames, media.duration)))
    }
    const embed = async (texts: string[], query: boolean) => {
      const vectors: number[][] = []
      for (const text of texts) vectors.push(await infer(tokenizer(embeddingInput(text, query), { truncation: true, max_length: MAX_TEXT_TOKENS })))
      return vectors
    }
    port.postMessage({ type: "validating" })
    await embed(["Comprobación local del modelo de búsqueda."], false)
    if (profile === "vision") await embedMedia({ kind: "image", image: await sharp({ create: { width: 96, height: 96, channels: 3, background: "white" } }).png().toBuffer() })
    if (profile === "audio") await embedMedia({ kind: "audio", audio: new Float32Array(16000) })
    disposeModel = async () => { await model.dispose() }
    if (!closing) port.postMessage({ type: "ready" })
    port.on("message", message => {
      if (closing) return
      void enqueue(async () => {
        if (closing) return
        const { texts, query, media, shutdown: stop } = message && typeof message === "object" ? message : {}
        if (stop) { requestShutdown(true); return }
        try {
          if (media !== undefined) {
            const vectors = [await embedMedia(embeddingMedia(media))]
            if (!closing) port.postMessage({ type: "result", vectors })
          } else {
            if (typeof query !== "boolean") throw new Error("El motor local recibió una consulta inválida")
            const vectors = await embed(embeddingTexts(texts), query)
            if (!closing) port.postMessage({ type: "result", vectors })
          }
        }
        catch (error) { failure(error) }
      })
    })
  }
} catch (error) { if (!closing) failure(error) }