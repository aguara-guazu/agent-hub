#!/usr/bin/env node
import { existsSync } from 'node:fs'
import { resolve } from 'node:path'
import staticPlugin from '@fastify/static'
import { serveUpgrade } from "./upgrade-server.js"
import { loadSettings } from "./config.js"
import { buildApp } from './app.js'
import { exitWithParent } from "@agenthub/gateway"

// Node consumes the cache directory before imports. Keep it out of connector environments.
if (process.env.ELECTRON_RUN_AS_NODE === "1") delete process.env.NODE_COMPILE_CACHE

const host = process.env.AGENTHUB_HUB_HOST?.trim() || '127.0.0.1'
const port = Number.parseInt(process.env.AGENTHUB_HUB_PORT || '8765', 10)
let stopCore: () => void = () => { process.exit(0) }
let parentGone = false
const exitAfterParent = (): void => {
  if (parentGone) return
  parentGone = true
  console.error("[core] el proceso padre terminó; apagado ordenado")
  setTimeout(() => process.exit(1), 10_000).unref()
  stopCore()
}
if (process.env.AGENTHUB_STDIN_LIFELINE === '1') {
  // La app de escritorio mantiene abierto stdin. Si muere sin poder detenernos, el EOF
  // apaga el core y libera el puerto en vez de dejar un huérfano que bloquee el
  // próximo arranque.
  process.stdin.resume()
  process.stdin.once('end', exitAfterParent)
  process.stdin.once('close', exitAfterParent)
}
exitWithParent(exitAfterParent)

const settings = loadSettings()
await serveUpgrade(host, port, settings)
const core = buildApp({ settings })

if (core.settings.consoleDist && existsSync(core.settings.consoleDist)) {
  await core.fastify.register(staticPlugin, {
    root: resolve(core.settings.consoleDist),
    prefix: '/',
    wildcard: false,
  })
  core.fastify.setNotFoundHandler((request, reply) => {
    if (request.url.startsWith('/api/')) return reply.code(404).send({ detail: 'ruta inexistente' })
    return reply.sendFile('index.html')
  })
}

try {
  await core.fastify.listen({ host, port })
} catch (error) {
  const code = (error as NodeJS.ErrnoException).code
  // EACCES without a listener is a port inside a Windows excluded range (Hyper-V, WSL, Docker).
  if (code === 'EACCES' || code === 'EADDRINUSE') {
    console.error(`[core] error: no se pudo escuchar en ${host}:${port} (${code}). ` +
      (code === 'EACCES' ? 'En Windows, revise «netsh interface ipv4 show excludedportrange protocol=tcp».' : 'Otro proceso usa ese puerto.'))
  }
  throw error
}
// Un server que no conectó se vuelve a sondear solo mientras esté habilitado y configurado.
core.probeRetry.start()

let closing: Promise<void> | null = null
const shutdown = (): Promise<void> => {
  closing ??= (async () => {
    core.probeRetry.stop()
    await core.fastify.close()
    core.db.close()
  })()
  return closing
}
const exitAfterShutdown = (): void => void shutdown().then(() => process.exit(0))
process.once('SIGINT', exitAfterShutdown)
process.once('SIGTERM', exitAfterShutdown)
stopCore = exitAfterShutdown
