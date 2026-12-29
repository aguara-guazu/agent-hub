import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { spawn, type ChildProcess } from 'node:child_process'
import { mkdtemp, readFile, readdir, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { z } from 'zod'
import { CliExtractionRuntime, extractionClis, type ExtractionCli } from '../src/cli-extraction.js'
import { MemoryAI } from '../src/ai.js'
import { defaultAI, usesRemoteExtraction, Vault } from '../src/config.js'
import { aiConfigSchema, MemoryService } from '../src/service.js'
import { kiroEfforts } from '../src/reasoning.js'

let directory: string, runtime: CliExtractionRuntime, children: ChildProcess[]
const schema = { type: 'object', properties: { code: { type: 'string' } }, required: ['code'], additionalProperties: false }
beforeEach(async () => { directory = await mkdtemp(join(tmpdir(), 'memory-cli-test-')); children = []; vi.stubEnv('KIRO_API_KEY', 'fixture-key') })
afterEach(async () => { vi.unstubAllEnvs(); await runtime?.close(); for (const child of children) child.kill('SIGKILL'); await rm(directory, { recursive: true, force: true }) })
function setup(requestMs = 3000, kiroApiKey?: () => string | undefined) {
  const launch = vi.fn((command, args, options) => {
    expect(args.join(' ')).not.toContain('private transcript')
    expect(options.shell).toBeUndefined()
    const child = spawn(command, [fileURLToPath(new URL('../src/cli-host.ts', import.meta.url)), fileURLToPath(new URL('./fixtures/extraction-cli.mjs', import.meta.url)), ...args.slice(1)], {
      ...options, env: { ...options.env, FIXTURE_REQUESTS: join(directory, 'requests') },
    })
    children.push(child)
    return child
  })
  runtime = new CliExtractionRuntime(directory, { executable: provider => provider, launch, requestMs, discoveryMs: 3000, kiroApiKey })
  return launch
}
async function requests() { return (await readFile(join(directory, 'requests'), 'utf8')).trim().split('\n').map(line => JSON.parse(line)) }

it.each(extractionClis)('descubre modelos de %s usando su protocolo y limpia los procesos', async provider => {
  setup()
  const status = await runtime.status(provider)
  const extra = provider === 'codex_cli' ? [{ id: 'second', name: 'Fixture' }] : provider === 'kiro' ? [{ id: 'gpt-5.6-sol', name: 'GPT Fixture' }] : []
  expect(status).toMatchObject({ installed: true, models: [{ id: 'fixture', name: 'Fixture' }, ...extra] })
  expect(status.source).toBe('native')
  expect(Number.isNaN(Date.parse(status.checked_at))).toBe(false)
  expect(status.models[0]?.reasoning_efforts).toEqual(['low', 'high'])
  expect(status.models[0]?.reasoning_efforts_source).toBe('native')
  expect(status.models[0]?.description).toBe('Native fixture description')
  if (provider === 'kiro') {
    expect(status.models[0]).toMatchObject({ context_window_tokens: 200000, rate_multiplier: 1.5 })
    expect(status.models[1]).toMatchObject({ reasoning_efforts: ['low', 'medium', 'high', 'xhigh', 'max'], reasoning_efforts_source: 'fallback' })
  }
  expect(children.every(child => child.exitCode !== null || child.signalCode !== null)).toBe(true)
  expect(await readdir(join(directory, 'cli-extraction'))).toEqual([])
})
it('descubre los modelos del motor v3 de Kiro para la flota sin cambiar el catálogo de extracción', async () => {
  setup()
  const fleet = await runtime.fleetStatus('kiro')
  expect(fleet).toMatchObject({ installed: true, source: 'native' })
  expect(fleet.models).toEqual([
    { id: 'auto', name: 'Auto', description: 'Native auto', rate_multiplier: 1, default: true, reasoning_efforts: [], reasoning_efforts_source: 'native' },
    { id: 'claude-opus-5.5', name: 'Claude Opus 5.5', description: 'Native v3 description', rate_multiplier: 2, reasoning_efforts: ['low', 'medium', 'high', 'xhigh', 'max'], reasoning_efforts_source: 'native' },
    { id: 'claude-sonnet-5', name: 'Claude Sonnet 5', reasoning_efforts: kiroEfforts('claude-sonnet-5'), reasoning_efforts_source: 'fallback' },
  ])
  const v3 = (await requests()).filter(call => call.args?.includes('--agent-engine=v3'))
  expect(v3).toHaveLength(1)
  expect(v3[0].args).toEqual(['acp', '--agent-engine=v3'])
  expect((await runtime.status('kiro')).models.map(model => model.id)).toEqual(['fixture', 'gpt-5.6-sol'])
  expect(children.every(child => child.exitCode !== null || child.signalCode !== null)).toBe(true)
  expect(await readdir(join(directory, 'cli-extraction'))).toEqual([])
})
it('usa el mismo catálogo para la flota de Claude Code y Codex', async () => {
  setup()
  for (const provider of ['claude_code', 'codex_cli'] as const)
    expect((await runtime.fleetStatus(provider)).models).toEqual((await runtime.status(provider)).models)
})
it('informa sin texto crudo cuando el motor v3 de Kiro no responde', async () => {
  setup(); vi.stubEnv('FIXTURE_KIRO_V3', 'broken')
  const fleet = await runtime.fleetStatus('kiro')
  expect(fleet).toMatchObject({ installed: true, models: [] })
  expect(fleet.detail).toContain('motor v3')
  expect(fleet.detail).not.toContain('SECRET')
})
it.each(extractionClis)('aplica el esfuerzo de %s tanto en la prueba como en los trabajos', async provider => {
  setup()
  await runtime.test(provider, 'fixture', undefined, 'high')
  const config = { ...defaultAI, extraction: provider, extraction_model: 'fixture', extraction_reasoning_effort: 'low', remote_processing_enabled: true }
  const ai = new MemoryAI(async () => config, new Vault(directory), fetch, undefined, undefined, undefined, undefined, runtime)
  await ai.extract('', {}, z.object({ code: z.string() }))
  const calls = (await requests()).filter(c => c.args?.includes('--model'))
  expect(calls).toHaveLength(2)
  for (const [index, effort] of ['high', 'low'].entries()) {
    const args = calls[index].args
    if (provider === 'codex_cli') expect(args).toContain(`model_reasoning_effort="${effort}"`)
    else expect(args[args.indexOf('--effort') + 1]).toBe(effort)
  }
  await expect(runtime.test(provider, 'fixture', undefined, 'xhigh')).rejects.toThrow('no ofrece ese esfuerzo')
  expect((await requests()).filter(c => c.args?.includes('--model'))).toHaveLength(2)
})
it('requiere la autenticación documentada para Kiro headless antes de iniciar la CLI', async () => {
  vi.stubEnv('KIRO_API_KEY', '')
  const launch = setup()
  await expect(runtime.test('kiro', 'fixture')).rejects.toMatchObject({ statusCode: 409, transient: false })
  expect(launch).not.toHaveBeenCalled()
})
it('recarga la clave local sin reiniciar y sólo la entrega al entorno del proceso Kiro', async () => {
  vi.stubEnv('KIRO_API_KEY', 'ksk_old_environment')
  const vault = new Vault(directory), workerVault = new Vault(directory)
  const launch = setup(3000, () => workerVault.read<{ api_key: string }>('kiro')?.api_key)
  for (const key of ['ksk_saved_first', 'ksk_saved_replacement']) {
    vault.save('kiro', { api_key: key })
    await runtime.test('kiro', 'fixture')
    const call = launch.mock.calls.findLast(c => c[1].includes('--model'))!
    expect(call[2].env.KIRO_API_KEY).toBe(key)
    expect(call[1].join(' ')).not.toContain(key)
    expect(await readFile(join(directory, 'requests'), 'utf8')).not.toContain(key)
    await runtime.test('codex_cli', 'fixture')
    expect(launch.mock.calls.at(-1)![2].env.KIRO_API_KEY).toBeUndefined()
  }
  vault.delete('kiro'); vi.stubEnv('KIRO_API_KEY', '')
  const calls = launch.mock.calls.length
  await expect(runtime.test('kiro', 'fixture')).rejects.toMatchObject({ statusCode: 409 })
  expect(launch.mock.calls).toHaveLength(calls)
}, 15_000)
it('sólo ofrece esfuerzos documentados en Kiro si el catálogo no los informa', () => {
  expect(kiroEfforts('claude-opus-4.6')).toEqual(['low', 'medium', 'high', 'max'])
  expect(kiroEfforts('claude-sonnet-5')).toContain('xhigh')
  expect(kiroEfforts('auto')).toEqual([])
  expect(kiroEfforts('unknown')).toEqual([])
})
it('conserva configuraciones antiguas y rechaza valores de esfuerzo malformados', () => {
  const { extraction_reasoning_effort: _effort, ...oldConfig } = defaultAI
  expect(aiConfigSchema.parse(oldConfig).extraction_reasoning_effort).toBe('')
  expect(aiConfigSchema.safeParse({ ...defaultAI, extraction_reasoning_effort: 'high\n-c' }).success).toBe(false)
})
it('guarda el esfuerzo únicamente tras verificar la combinación elegida', async () => {
  const service = new MemoryService(directory, 'http://localhost/callback')
  const test = vi.spyOn(service.cliExtraction, 'test').mockResolvedValue({ ok: true, model: 'fixture' })
  const config = { ...defaultAI, extraction: 'codex_cli', extraction_model: 'fixture', extraction_reasoning_effort: 'high', remote_processing_enabled: true }
  try {
    await service.saveAI(config)
    expect(test).toHaveBeenCalledWith('codex_cli', 'fixture', undefined, 'high')
    expect(await service.aiSettings()).toMatchObject(config)
    test.mockRejectedValueOnce(new Error('Esfuerzo no admitido'))
    await expect(service.saveAI({ ...config, extraction_reasoning_effort: 'max' })).rejects.toThrow('Esfuerzo no admitido')
    expect((await service.aiSettings()).extraction_reasoning_effort).toBe('high')
  } finally { await service.close() }
})
it.each(extractionClis)('extrae JSON con %s, aísla herramientas y no pone evidencia en argumentos', async provider => {
  setup()
  const result = await runtime.extract(provider, 'fixture', '', { text: 'private transcript' }, schema)
  expect(result.value).toEqual({ code: 'AGENTHUB_OK' })
  expect(result.usage).toEqual({ model: 'fixture', input_tokens: provider === 'kiro' ? 0 : 15, output_tokens: provider === 'kiro' ? 0 : 3 })
  const calls = await requests(), args = calls[0].args
  if (provider === 'claude_code') { expect(args).toContain('--safe-mode'); expect(args[args.indexOf('--tools') + 1]).toBe(''); expect(args).toContain('--strict-mcp-config') }
  if (provider === 'codex_cli') { expect(args).toContain('--ignore-user-config'); expect(args).toContain('read-only'); expect(args).toContain('features.shell_tool=false'); expect(args).toContain('--ephemeral') }
  if (provider === 'kiro') { expect(args).toContain('--trust-tools='); expect(calls.some(c => c.args?.includes('--delete-session'))).toBe(true) }
  expect(calls.find(c => c.input)?.input).toContain('private transcript')
  expect(await readdir(join(directory, 'cli-extraction'))).toEqual([])
})
it.each(extractionClis)('rechaza JSON inválido y resultados que incumplen el esquema en %s', async provider => {
  setup()
  await expect(runtime.extract(provider, 'bad-json', '', {}, schema)).rejects.toThrow('JSON válido')
  await expect(runtime.extract(provider, 'bad-schema', '', {}, schema)).rejects.toThrow('esquema')
})
it.each(['codex_cli', 'kiro'] as const)('rechaza respuestas incompletas de %s', async provider => {
  setup()
  await expect(runtime.extract(provider, 'incomplete', '', {}, schema)).rejects.toThrow('no completó')
})
it('clasifica acceso y límites sin revelar stderr ni evidencia', async () => {
  setup()
  await expect(runtime.extract('claude_code', 'auth-error', '', {}, schema)).rejects.toMatchObject({ statusCode: 409, transient: false })
  await expect(runtime.extract('codex_cli', 'rate-limit', '', {}, schema)).rejects.toMatchObject({ statusCode: 503, transient: true })
  await expect(runtime.test('codex_cli', 'rate-limit')).rejects.toThrow('Volvé a probar')
})
it.each(['cancelación', 'plazo'] as const)('termina el árbol de procesos por %s después de iniciar la CLI', async cause => {
  setup(10_000)
  const controller = new AbortController()
  // Trigger the deadline only after the fixture has booted; CPU contention is not
  // part of this assertion. Keep the real process tree and production abort path.
  const deadline = cause === 'plazo' ? vi.spyOn(AbortSignal, 'timeout').mockReturnValueOnce(controller.signal) : undefined
  const result = runtime.extract(cause === 'plazo' ? 'claude_code' : 'codex_cli', 'hang', '', {}, schema,
    cause === 'cancelación' ? controller.signal : undefined).catch(error => error)
  try {
    await vi.waitFor(async () => expect((await requests()).some(c => c.input)).toBe(true), { timeout: 8000 })
    if (deadline) expect(deadline).toHaveBeenCalledWith(10_000)
    controller.abort()
    expect(await result).toMatchObject(cause === 'cancelación' ? { name: 'AbortError' } : { statusCode: 503, transient: true })
    expect(children[0]!.exitCode !== null || children[0]!.signalCode !== null).toBe(true)
    const pid = (await requests())[0].pid
    expect(() => process.kill(pid, 0)).toThrow()
    expect(await readdir(join(directory, 'cli-extraction'))).toEqual([])
  } finally {
    controller.abort()
    await runtime.close()
    deadline?.mockRestore()
  }
}, 15_000)
it('espera el cierre del proceso y la limpieza al cerrar el runtime', async () => {
  setup(10_000)
  const result = runtime.extract('claude_code', 'hang', '', {}, schema).catch(error => error)
  await vi.waitFor(async () => expect((await requests()).some(c => c.input)).toBe(true), { timeout: 8000 })
  await runtime.close()
  expect(await result).toMatchObject({ name: 'AbortError' })
  expect(await readdir(join(directory, 'cli-extraction'))).toEqual([])
}, 15_000)
it('no inicia procesos si se cierra mientras prepara la carpeta temporal', async () => {
  const launch = setup()
  const result = runtime.extract('claude_code', 'hang', '', {}, schema).catch(error => error)
  await runtime.close()
  expect(await result).toMatchObject({ name: 'AbortError' })
  expect(launch).not.toHaveBeenCalled()
  expect(await readdir(join(directory, 'cli-extraction'))).toEqual([])
})
it('no ejecuta una CLI ausente ni un modelo inválido', async () => {
  const launch = vi.fn()
  runtime = new CliExtractionRuntime(directory, { executable: () => undefined, launch })
  expect(await runtime.status('kiro')).toMatchObject({ installed: false, models: [] })
  await expect(runtime.extract('kiro', 'fixture', '', {}, schema)).rejects.toThrow('No se encontró')
  await expect(runtime.extract('kiro', '--unsafe', '', {}, schema)).rejects.toThrow('modelo válido')
  expect(launch).not.toHaveBeenCalled()
})
it.each(extractionClis)('conserva proveedor/modelo de %s por trabajo y respeta el permiso remoto', async provider => {
  setup()
  const config = { ...defaultAI, extraction: provider, extraction_model: 'fixture', remote_processing_enabled: true }
  expect(usesRemoteExtraction(config)).toBe(true)
  expect(aiConfigSchema.safeParse(config).success).toBe(true)
  const ai = new MemoryAI(async () => defaultAI, new Vault(directory), vi.fn(), undefined, undefined, undefined, [], runtime)
  const pinned = ai.forJob(config, new AbortController().signal)
  expect((await pinned.extract('', {}, z.object({ code: z.string() }))).value).toEqual({ code: 'AGENTHUB_OK' })
  const before = children.length
  await expect(ai.forJob({ ...config, remote_processing_enabled: false }, new AbortController().signal).extract('', {}, z.object({}))).rejects.toThrow('remoto está desactivado')
  expect(children).toHaveLength(before)
})
it.each(extractionClis)('no reemplaza la configuración si falla la prueba de %s', async (provider: ExtractionCli) => {
  const service = new MemoryService(directory, 'http://localhost/callback')
  const test = vi.spyOn(service.cliExtraction, 'test').mockRejectedValue(new Error('No hay acceso'))
  const get = vi.spyOn(service, 'get')
  try {
    await expect(service.saveAI({ ...defaultAI, extraction: provider, extraction_model: 'fixture', remote_processing_enabled: true })).rejects.toThrow('No hay acceso')
    expect(test).toHaveBeenCalledWith(provider, 'fixture', undefined, '')
    expect(get).not.toHaveBeenCalled()
  } finally { await service.close() }
})

it('la síntesis programada informa el proceso anfitrión y el de la CLI y conserva los argumentos sin herramientas ni MCP', async () => {
  const launch = setup()
  const reports: Array<Record<string, unknown>> = []
  const result = await runtime.synthesize('claude_code', 'fixture', 'Resumí.', { text: 'dato' }, schema, { onSpawn: info => reports.push(info) })
  expect(result.value).toBeTruthy()
  const call = launch.mock.calls.findLast(c => c[1].includes('--model'))!
  expect(call[1].slice(2)).toEqual(['-p', '--output-format', 'stream-json', '--verbose', '--tools', '', '--strict-mcp-config', '--mcp-config', '{"mcpServers":{}}', '--setting-sources', '', '--safe-mode', '--no-session-persistence', '--model', 'fixture'])
  expect(call[2].stdio).toHaveLength(4)
  expect(call[2].env.AGENTHUB_CONTROL_FD).toBe('3')
  await vi.waitFor(() => { expect(Object.assign({}, ...reports)).toMatchObject({ host_pid: expect.any(Number), cli_pid: expect.any(Number) }) })
  const merged = Object.assign({}, ...reports) as { host_pid: number; cli_pid: number }
  expect(merged.cli_pid).not.toBe(merged.host_pid)
})

it('una extracción común no abre canal de control ni pasa su variable al proceso', async () => {
  const launch = setup()
  await runtime.extract('claude_code', 'fixture', '', { text: 'dato' }, schema)
  const call = launch.mock.calls.findLast(c => c[1].includes('--model'))!
  expect(call[2].stdio).toHaveLength(3)
  expect(call[2].env.AGENTHUB_CONTROL_FD).toBeUndefined()
})

it('distingue el límite de uso de un fallo transitorio con un código cerrado', async () => {
  setup()
  await expect(runtime.extract('codex_cli', 'rate-limit', '', {}, schema)).rejects.toMatchObject({ statusCode: 503, transient: true, code: 'quota_exhausted' })
})

it('desactiva los conectores de cuenta de claude.ai solo para Claude Code', async () => {
  const launch = setup()
  await runtime.extract('claude_code', 'fixture', '', { text: 'dato' }, schema)
  expect(launch.mock.calls.findLast(c => c[1].includes('--model'))![2].env.ENABLE_CLAUDEAI_MCP_SERVERS).toBe('false')
  vi.stubEnv('ENABLE_CLAUDEAI_MCP_SERVERS', '')
  await runtime.extract('codex_cli', 'fixture', '', { text: 'dato' }, schema)
  expect(launch.mock.calls.findLast(c => c[1].includes('--model'))![2].env.ENABLE_CLAUDEAI_MCP_SERVERS).not.toBe('false')
})
