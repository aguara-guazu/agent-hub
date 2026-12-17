import type { ModuleEnabled } from '@agenthub/shared/modules'
import { pdfPreview } from '../pdf.js'
import { readFileAttachment } from './attachments.js'
import type { FastifyInstance } from 'fastify'
import { createReadStream } from "node:fs"
import { z } from 'zod'
import { MemoryService } from '../service.js'
import { extractionClis, validCliModel } from '../cli-extraction.js'
import { reasoningEffortSchema } from '../reasoning.js'
import { check, id, MemoryError, parse, localPath } from "../contracts.js"
import { MemoryMigrationError } from "../migration-runner.js"
import { previousData } from "../upgrade.js"
import { streamBackup } from "../backup.js"
import { importLegacyJson } from "../legacy-import.js"
import { restoreError } from "./restore-error.js"
import { setProjectArchive } from './archive.js'
import { globalSearch } from './global-search.js'
import type { OwnerGuard } from '../http.js'

function previousBackupError(error: unknown) {
  const cause = error instanceof MemoryMigrationError ? error.detail
    : (error as NodeJS.ErrnoException)?.code ?? (error instanceof Error ? error.message : "")
  switch (cause) {
    case "upgrade_legacy_busy":
      return new MemoryError(409, "La base de 0.15 está en uso. Cerrá la versión anterior y volvé a intentarlo.", false, "upgrade_legacy_busy")
    case "upgrade_attempt_changed":
      return new MemoryError(409, "El respaldo cambió. Volvé a revisar los datos actualizados.", false, "upgrade_attempt_changed")
    case "ENOSPC": case "EDQUOT":
      return new MemoryError(507, "Falta espacio en el disco. Liberá espacio y volvé a intentarlo.", false, "upgrade_disk_full")
    case "EPERM": case "EACCES": case "EROFS":
      return new MemoryError(403, "Revisá los permisos de la carpeta de datos.", false, "upgrade_permission_denied")
    case "EIO":
      return new MemoryError(500, "Falló el acceso al disco. Revisá la unidad y volvé a intentarlo.", false, "upgrade_disk_io")
    case "upgrade_retirement_blocked":
      return new MemoryError(409, "Hay una migración o restauración pendiente. Reiniciá Agent Hub.", false, "upgrade_retirement_blocked")
    case "upgrade_runtime_unconfirmed": case "upgrade_proc_unavailable":
      return new MemoryError(409, "No se pudo comprobar el acceso exclusivo a la base. Revisá los permisos.", false, "upgrade_access_unknown")
    case "upgrade_source_changed": case "upgrade_cleanup_changed":
      return new MemoryError(409, "Los datos cambiaron. Reiniciá Agent Hub para volver a comprobarlos.", false, "upgrade_data_changed")
    default:
      return new MemoryError(409, "No se pudo verificar el respaldo. Revisá los archivos y volvé a intentarlo.", false, "upgrade_backup_unavailable")
  }
}

export function registerProjectRoutes(app: FastifyInstance, service: MemoryService, auth: OwnerGuard, enabled: ModuleEnabled, trackingChanged?: (project: string) => Promise<void>) {
  app.put('/api/memory/projects/:id/archive', { preHandler: auth }, async request => {
    const { id: project } = parse(z.object({ id }), request.params)
    return setProjectArchive((await service.get()).store, project, request.body, trackingChanged)
  })
  app.post('/api/memory/search', { preHandler: auth }, async (request, reply) => {
    const controller = new AbortController(), abort = () => controller.abort()
    reply.raw.once('close', abort)
    try { const { db, ai } = await service.get(); return await globalSearch(db, ai, request.body, controller.signal) }
    finally { reply.raw.off('close', abort) }
  })
  app.post('/api/memory/defaults/provider', { preHandler: auth }, () => service.defaults.recommendProvider())
  app.get('/api/memory/embeddings/native', { preHandler: auth }, () => service.nativeEmbeddings.status())
  app.post('/api/memory/embeddings/native/install', { preHandler: auth }, async (_request, reply) => reply.code(202).send(await service.defaults.resume()))
  app.post('/api/memory/embeddings/native/cancel', { preHandler: auth }, () => service.defaults.pause())
  app.get('/api/memory/opencode', { preHandler: auth }, () => service.openCode.status())
  app.post('/api/memory/opencode/test', { preHandler: auth }, async (request, reply) => {
    const { model, reasoning_effort } = parse(z.object({ model: z.string().min(1).max(200).regex(/^[^/\s]+\/\S+$/), reasoning_effort: reasoningEffortSchema }).strict(), request.body)
    const controller = new AbortController(), abort = () => controller.abort()
    reply.raw.once('close', abort)
    try { return await service.openCode.test(model, controller.signal, reasoning_effort) }
    finally { reply.raw.off('close', abort) }
  })
  app.get('/api/memory/extraction-cli/:provider', { preHandler: auth }, request => {
    const { provider } = parse(z.object({ provider: z.enum(extractionClis) }), request.params)
    return service.cliExtraction.status(provider)
  })
  app.post('/api/memory/extraction-cli/:provider/test', { preHandler: auth }, async (request, reply) => {
    const { provider } = parse(z.object({ provider: z.enum(extractionClis) }), request.params)
    const { model, reasoning_effort } = parse(z.object({ model: z.string().refine(validCliModel), reasoning_effort: reasoningEffortSchema }).strict(), request.body)
    const controller = new AbortController(), abort = () => controller.abort()
    reply.raw.once('close', abort)
    try { return await service.cliExtraction.test(provider, model, controller.signal, reasoning_effort) }
    finally { reply.raw.off('close', abort) }
  })
  app.put('/api/memory/ai', { preHandler: auth }, async (request, reply) => {
    const controller = new AbortController(), abort = () => controller.abort()
    reply.raw.once('close', abort)
    try { return await service.saveAI(request.body, controller.signal) }
    finally { reply.raw.off('close', abort) }
  })
  app.get('/api/memory/credentials/kiro', { preHandler: auth }, (_request, reply) => {
    const stored = service.vault.has('kiro'), environment = Boolean(process.env.KIRO_API_KEY?.trim())
    return reply.header('Cache-Control', 'no-store').send({ configured: stored || environment, stored })
  })
  app.delete('/api/memory/credentials/kiro', { preHandler: auth }, (_request, reply) => {
    service.vault.delete('kiro')
    return reply.code(204).send()
  })
  for (const [key, schema] of [
    ['kiro', z.string().trim().min(1).max(4000).regex(/^[^\s\x00-\x1f\x7f]+$/)],
    ['deepseek', z.string().min(1).max(2000)],
  ] as const) {
    app.put('/api/memory/credentials/' + key, { preHandler: auth }, async request => {
      if (!enabled('memory')) throw new MemoryError(409, 'Módulo desactivado en Ajustes', false, 'module_disabled')
      service.vault.save(key, parse(z.object({ api_key: schema }).strict(), request.body))
      return { configured: true }
    })
  }
  const previous = (action: Parameters<typeof previousData>[1]) => service.admission.track("backup", async () => {
    if (!enabled("memory")) throw new MemoryError(409, "Módulo desactivado en Ajustes", false, "module_disabled")
    await service.get()
    try { return { backup: await previousData(service.directory, action) } }
    catch (error) { throw previousBackupError(error) }
  })
  app.get("/api/memory/backups/previous", { preHandler: auth }, () => previous({ kind: "status" }))
  for (const kind of ["notice", "retire"] as const) {
    app.post("/api/memory/backups/previous/" + kind, { preHandler: auth }, request => {
      const { attempt, confirmation } = parse(z.object({
        attempt: z.uuid(), confirmation: z.string().regex(/^[0-9a-f]{64}$/).optional(),
      }).strict(), request.body)
      return previous({ kind, attempt, ...(confirmation ? { confirmation } : {}) })
    })
  }
  app.get("/api/memory/backups", { preHandler: auth }, async () => (await service.get()).snapshots.list())
  app.post("/api/memory/backups", { preHandler: auth }, async () => service.createSnapshot())
  app.get("/api/memory/backups/:id/download", { preHandler: auth }, async (request, reply) => {
    const backupId = parse(id, (request.params as { id: string }).id)
    const item = (await (await service.get()).snapshots.list()).find(snapshot => snapshot.id === backupId)
    if (!item) throw new MemoryError(404, "Respaldo inexistente")
    return reply.header("Content-Type", "application/octet-stream")
      .header("Content-Disposition", `attachment; filename="agenthub-snapshot-${backupId}.ahb"`).send(createReadStream(item.path))
  })
  app.get('/api/memory/backups/:id', { preHandler: auth }, async (request, reply) => {
    const backupId = parse(id, (request.params as { id: string }).id)
    const data = streamBackup((await service.get()).store, backupId)
    return reply.header('Content-Type', 'application/json').header('Content-Disposition', `attachment; filename="agenthub-memory-${backupId}.json"`).send(data)
  })
  app.post("/api/memory/restore", { preHandler: auth }, async request => service.admission.track("backup", async () => {
    const input = parse(z.object({ path: z.string().min(1).max(4000), allow_unauthenticated: z.boolean().optional() }).strict(), request.body)
    const path = localPath(input.path, "La ruta del respaldo debe ser absoluta")
    return (await service.get()).snapshots.prepareRestore(path, { allowUnauthenticated: input.allow_unauthenticated === true })
      .catch(error => { throw restoreError(error) })
  }))
  app.post("/api/memory/restore/legacy", { preHandler: auth }, async request => service.admission.track("backup", async () => {
    const input = parse(z.object({ path: z.string().min(1).max(4000) }).strict(), request.body)
    const path = localPath(input.path, "La ruta del respaldo debe ser absoluta")
    return importLegacyJson((await service.get()).store, path)
  }))
  app.get('/api/memory/files/:version/pages/:page', { preHandler: auth }, async (request, reply) => {
    const input = parse(z.object({ version: id, page: z.coerce.number().int().min(1).max(200) }), request.params)
    const file = await readFileAttachment((await service.get()).store, input.version)
    check(file.mime_type === 'application/pdf', 'El archivo no es un PDF', 422)
    const controller = new AbortController(), abort = () => controller.abort()
    reply.raw.once('close', abort)
    try {
      const preview = await pdfPreview(file.data, input.page, controller.signal)
      return reply.header('Content-Type', 'image/png').header('Cache-Control', 'no-store').header('X-Content-Type-Options', 'nosniff').send(preview.data)
    } finally { reply.raw.off('close', abort) }
  })
  app.get('/api/memory/files/:version', { preHandler: auth }, async (request, reply) => {
    const file = await readFileAttachment((await service.get()).store, (request.params as { version: string }).version)
    return reply.header('Content-Type', file.mime_type).header('Content-Disposition', `attachment; filename*=UTF-8''${encodeURIComponent(file.filename)}`)
      .header('X-Content-Type-Options', 'nosniff').header('Cache-Control', 'no-store').send(file.data)
  })
  app.get('/api/memory/originals/:version', { preHandler: auth }, async request => (await service.get()).store.original((request.params as { version: string }).version))
}
