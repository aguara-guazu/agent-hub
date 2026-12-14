import { Worker } from "node:worker_threads"
import { fork } from "node:child_process"
import { createRequire } from "node:module"
import { resolve, dirname, join } from "node:path"
import { pathToFileURL } from "node:url"
import { setTimeout, clearTimeout } from "node:timers"

// No model download: verify the exact packaged worker and all of its runtime dependencies.
const path = process.argv[2] ?? "packages/memory/dist/embedding-worker.js"
for (const forceWasm of [false, true]) await new Promise((resolveCheck, reject) => {
  const child = fork(resolve(path), [], {
    env: { ...process.env, ELECTRON_RUN_AS_NODE: "1", AGENTHUB_EMBEDDING_WORKER_DATA: JSON.stringify({ checkRuntime: true, install: false, forceWasm }) },
    execArgv: [],
    serialization: "advanced",
    stdio: ["ignore", "ignore", "ignore", "ipc"],
  })
  let settled = false
  const finish = error => {
    if (settled) return
    settled = true
    clearTimeout(timeout)
    child.kill()
    if (error) reject(error)
    else resolveCheck()
  }
  const timeout = setTimeout(() => finish(new Error("Embedding runtime startup timed out")), 20_000)
  child.once("error", finish)
  child.once("exit", code => { if (!settled) finish(new Error(`Embedding runtime exited before ready (${code})`)) })
  child.on("message", message => {
    if (message?.type !== "runtime-ready") return finish(new Error("Unexpected embedding runtime response"))
    console.log(`Embedding runtime ready (${forceWasm ? "WASM" : "platform default"})`)
    finish()
  })
})

// The bundled PDF reader must initialize offline with its packaged WASM and Sharp.
await new Promise((resolveCheck, reject) => {
  const worker = new Worker(pathToFileURL(join(dirname(resolve(path)), "pdf-worker.js")), { workerData: { checkRuntime: true } })
  const timeout = setTimeout(() => { void worker.terminate(); reject(new Error("PDF runtime startup timed out")) }, 20_000)
  worker.once("error", error => { clearTimeout(timeout); reject(error) })
  worker.once("message", async message => {
    clearTimeout(timeout); await worker.terminate()
    if (message.type !== "runtime-ready") reject(new Error("Bundled PDF runtime failed to initialize"))
    else { console.log("PDF runtime ready (bundled WASM)"); resolveCheck() }
  })
})

// The diarization addon resolves from the packaged node_modules and brings its own ONNX runtime.
if (typeof createRequire(resolve(path))("sherpa-onnx-node").OfflineSpeakerDiarization !== "function") throw new Error("Diarization runtime failed to load")
console.log("Diarization runtime ready")