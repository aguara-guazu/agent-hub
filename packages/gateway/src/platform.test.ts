import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { expect, it, afterEach, vi } from 'vitest'
import { secretFilePath, childEnv, renameRetry, killTree, codexNativeLaunch } from './platform.js'
import { mkdtemp, mkdir, readFile, realpath, writeFile, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

afterEach(() => vi.unstubAllEnvs())
it('convierte rutas Windows y POSIX una sola vez, incluidos espacios, Unicode y porcentajes', () => {
  expect(secretFilePath('/C:/Users/Ana%20P%C3%A9rez/secret%2520%23.txt', true)).toBe('C:\\Users\\Ana Pérez\\secret%20#.txt')
  expect(secretFilePath('/tmp/secret%2520%23.txt', false)).toBe('/tmp/secret%20#.txt')
})
it.each(['server/share', '//server/share', '/\\server/share', '/tmp/%00', '/tmp/%2fsecret', '/tmp/%zz'])('rechaza referencias inválidas o remotas: %s', raw => {
  expect(() => secretFilePath(raw, true)).toThrow()
  expect(() => secretFilePath(raw, false)).toThrow()
})
it('no hereda secretos internos y aplica las sustituciones de entorno', () => {
  vi.stubEnv('AGENTHUB_JWT_SECRET', 'private')
  vi.stubEnv('ELECTRON_RUN_AS_NODE', '1')
  vi.stubEnv('HUB_TEST_DELETE', 'remove')
  const env = childEnv({ HUB_TEST_DELETE: undefined, HUB_TEST_VALUE: 'ok' })
  expect(env.AGENTHUB_JWT_SECRET).toBeUndefined()
  expect(env.ELECTRON_RUN_AS_NODE).toBeUndefined()
  expect(env.HUB_TEST_DELETE).toBeUndefined()
  expect(env.HUB_TEST_VALUE).toBe('ok')
})
it('reemplaza un archivo existente sin dejar la versión anterior', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'rename-test-'))
  try {
    const from = join(dir, 'temp'), to = join(dir, 'target')
    await writeFile(from, 'new'); await writeFile(to, 'old')
    await renameRetry(from, to)
    expect(await readFile(to, 'utf8')).toBe('new')
  } finally { await rm(dir, { recursive: true, force: true }) }
})

/** An npm prefix with the Codex package; `files` are created relative to node_modules/@openai. */
async function codexInstall(files: string[], name = '@openai/codex') {
  const prefix = await realpath(await mkdtemp(join(tmpdir(), 'codex npm-'))), scope = join(prefix, 'node_modules', '@openai')
  for (const file of ['codex/bin/codex.js', ...files]) {
    await mkdir(join(scope, file, '..'), { recursive: true })
    await writeFile(join(scope, file), file.endsWith('.json') ? '{}' : '')
  }
  await writeFile(join(scope, 'codex', 'package.json'), JSON.stringify({ name, bin: { codex: 'bin/codex.js' } }))
  return { prefix, scope, script: join(scope, 'codex', 'bin', 'codex.js') }
}
it('inicia el binario del paquete por plataforma de Codex en lugar del lanzador npm, que abre una consola en Windows', async () => {
  const { prefix, scope, script } = await codexInstall(['codex-win32-x64/package.json', 'codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin/codex.exe',
    'codex-win32-arm64/package.json', 'codex-win32-arm64/vendor/aarch64-pc-windows-msvc/bin/codex.exe'])
  try {
    expect(codexNativeLaunch(script, { Path: 'C:\\bin' }, 'x64', true)).toEqual({
      command: join(scope, 'codex-win32-x64', 'vendor', 'x86_64-pc-windows-msvc', 'bin', 'codex.exe'),
      env: { CODEX_MANAGED_BY_NPM: '1', CODEX_MANAGED_PACKAGE_ROOT: join(scope, 'codex') } })
    expect(codexNativeLaunch(script, {}, 'arm64', true)?.command).toBe(join(scope, 'codex-win32-arm64', 'vendor', 'aarch64-pc-windows-msvc', 'bin', 'codex.exe'))
    // Elsewhere the launcher replaces itself with the binary and no console is involved.
    expect(codexNativeLaunch(script, {}, 'x64', false)).toBeUndefined()
    expect(codexNativeLaunch(script, {}, 'ia32', true)).toBeUndefined()
  } finally { await rm(prefix, { recursive: true, force: true }) }
})
it('admite el paquete de Codex que incluye todos los binarios y agrega sus herramientas al PATH como el lanzador', async () => {
  const { prefix, scope, script } = await codexInstall(['codex/vendor/x86_64-pc-windows-msvc/codex/codex.exe', 'codex/vendor/x86_64-pc-windows-msvc/path/rg.exe'])
  try {
    const target = join(scope, 'codex', 'vendor', 'x86_64-pc-windows-msvc')
    expect(codexNativeLaunch(script, { Path: 'C:\\bin;C:\\tools' }, 'x64', true)).toEqual({ command: join(target, 'codex', 'codex.exe'),
      env: { CODEX_MANAGED_BY_NPM: '1', CODEX_MANAGED_PACKAGE_ROOT: join(scope, 'codex'), PATH: `${join(target, 'path')};C:\\bin;C:\\tools` } })
    // Node gives the child the first of PATH/Path in sort order; the same one is extended.
    expect(codexNativeLaunch(script, { Path: 'C:\\ignored', PATH: 'C:\\bin' }, 'x64', true)?.env.PATH).toBe(`${join(target, 'path')};C:\\bin`)
    expect(codexNativeLaunch(script, {}, 'x64', true)?.env.PATH).toBe(join(target, 'path'))
  } finally { await rm(prefix, { recursive: true, force: true }) }
})
it('conserva el lanzador cuando no es el de Codex o su instalación no trae el binario esperado', async () => {
  const other = await codexInstall(['codex/vendor/x86_64-pc-windows-msvc/codex/codex.exe'], 'otro-paquete')
  const incomplete = await codexInstall(['codex/vendor/x86_64-pc-windows-msvc/README.md'])
  try {
    expect(codexNativeLaunch(other.script, {}, 'x64', true)).toBeUndefined()
    expect(codexNativeLaunch(incomplete.script, {}, 'x64', true)).toBeUndefined()
    expect(codexNativeLaunch(join(incomplete.scope, 'codex', 'bin', 'missing', 'codex.js'), {}, 'x64', true)).toBeUndefined()
    expect(codexNativeLaunch(join(incomplete.scope, 'codex', 'package.json'), {}, 'x64', true)).toBeUndefined()
    expect(codexNativeLaunch('C:\\Program Files\\codex\\codex.exe', {}, 'x64', true)).toBeUndefined()
  } finally { await Promise.all([other, incomplete].map(install => rm(install.prefix, { recursive: true, force: true }))) }
})

it.runIf(process.platform === 'win32')('termina el proceso y su descendiente en Windows', async () => {
  const child = spawn(process.execPath, ['-e', `
    const { spawn } = require('node:child_process');
    const nested = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { stdio: 'ignore' });
    console.log(nested.pid); setInterval(() => {}, 1000);
  `], { stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true })
  let nested = 0
  try {
    const [data] = await once(child.stdout!, 'data')
    nested = Number(String(data).trim())
    expect(nested).toBeGreaterThan(0)
    const exited = once(child, 'exit')
    killTree(child)
    await exited
    await vi.waitFor(() => expect(() => process.kill(nested, 0)).toThrow(), { timeout: 3000 })
  } finally {
    if (child.exitCode === null && child.signalCode === null) killTree(child)
    if (nested) try { process.kill(nested) } catch { /* already gone */ }
  }
}, 15_000)
