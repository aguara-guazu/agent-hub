import { execFileSync } from 'node:child_process'
import { createRequire } from 'node:module'
import { cp, mkdir, readFile, symlink, writeFile } from 'node:fs/promises'
import path from 'node:path'
import { pathToFileURL } from 'node:url'

/** Agent Hub 1.0.2, the parity reference. */
const REFERENCE = '4eb24578'

const [repository, output] = process.argv.slice(2)
if (!repository || !output) throw new Error('usage: build-reference.mjs <repository> <output>')

const require = createRequire(path.join(repository, 'package.json'))
let esbuild
try { esbuild = await import(pathToFileURL(require.resolve('esbuild')).href) } catch {
  throw new Error(`faltan dependencias para el fixture de referencia; ejecutá \`npm ci --prefix ${repository}\``)
}

const source = path.join(output, 'source')
await mkdir(source, { recursive: true })
const names = execFileSync('git', ['ls-tree', '-r', '--name-only', REFERENCE, 'packages/memory/src', 'packages/shared/src', 'packages/gateway/src'], { cwd: repository, encoding: 'utf8' })
  .trim().split('\n').filter(Boolean)
for (const name of names) {
  const target = path.join(source, name)
  await mkdir(path.dirname(target), { recursive: true })
  const contents = execFileSync('git', ['show', `${REFERENCE}:${name}`], { cwd: repository })
  await writeFile(target, contents)
}

const options = {
  bundle: true,
  platform: 'node',
  format: 'esm',
  target: 'node22',
  nodePaths: [path.join(repository, 'node_modules')],
  external: ['hyperdht', 'hyperswarm'],
  logLevel: 'silent',
}
await esbuild.build({ ...options, entryPoints: [path.join(source, 'packages/memory/src/sharing/network.ts')], outfile: path.join(output, 'real-network.mjs') })
await esbuild.build({ ...options, entryPoints: [path.join(source, 'packages/memory/src/sharing/crypto.ts')], outfile: path.join(output, 'real-crypto.mjs') })
await esbuild.build({ ...options, entryPoints: [path.join(source, 'packages/memory/src/sharing/invitation-code.ts')], outfile: path.join(output, 'real-invitation.mjs') })
const schemaEntry = path.join(output, 'schema-entry.ts')
await writeFile(schemaEntry, `export { eventSchema, invitationSchema, payloadSchema, policySchema } from ${JSON.stringify(path.join(source, 'packages/memory/src/sharing/schema.ts'))}\n`)
await esbuild.build({ ...options, entryPoints: [schemaEntry], outfile: path.join(output, 'real-schema.mjs') })
const interhubEntry = path.join(output, 'interhub-entry.ts')
const interhubSource = await readFile(path.join(source, 'packages/memory/src/interhub/network.ts'), 'utf8')
const proofStart = interhubSource.indexOf('/** DHT rendezvous')
const proofEnd = interhubSource.indexOf('/** Role a join code')
if (proofStart < 0 || proofEnd <= proofStart) throw new Error('no se encontró el bloque de proofs de la referencia')
const cryptoSource = path.join(source, 'packages/memory/src/sharing/crypto.ts')
await writeFile(interhubEntry, `import { createHmac, timingSafeEqual } from 'node:crypto'\nimport { canonical, digest } from ${JSON.stringify(cryptoSource)}\n${interhubSource.slice(proofStart, proofEnd)}\n`)
await esbuild.build({ ...options, entryPoints: [interhubEntry], outfile: path.join(output, 'real-interhub.mjs') })
await esbuild.build({ ...options, entryPoints: [path.join(source, 'packages/memory/src/sharing/events.ts')], outfile: path.join(output, 'real-events.mjs'),
  banner: { js: "import { createRequire as hubRequire } from 'node:module'; const require = hubRequire(import.meta.url);" } })
const stackEntry = path.join(output, 'stack-entry.ts')
const stack = name => JSON.stringify(path.join(source, 'packages/memory/src', name))
await writeFile(stackEntry, [
  `export { openMemoryDatabase } from ${stack('database.ts')}`,
  `export { MemoryStore } from ${stack('store.ts')}`,
  `export { SharedPublications } from ${stack('sharing/publications.ts')}`,
  `export { SharedNetwork } from ${stack('sharing/network.ts')}`,
  `export { createInterhubServices } from ${stack('interhub/services.ts')}`,
  `export { publicIdentity } from ${stack('sharing/crypto.ts')}`,
  ''
].join('\n'))
const gateway = name => path.join(source, 'packages/gateway/src', name)
const stackOptions = {
  ...options,
  alias: {
    '@agenthub/shared': path.join(source, 'packages/shared/src/index.ts'),
    '@agenthub/gateway/platform': gateway('platform.ts'),
    '@agenthub/gateway': gateway('index.ts'),
  },
  banner: { js: "import { createRequire as hubRequire } from 'node:module'; const require = hubRequire(import.meta.url);" },
}
await esbuild.build({ ...stackOptions, entryPoints: [stackEntry], outfile: path.join(output, 'real-stack.mjs') })
await esbuild.build({ ...stackOptions, entryPoints: [path.join(source, 'packages/memory/src/database-engine.ts')], outfile: path.join(output, 'database-engine.js') })
await writeFile(path.join(output, 'package.json'), '{ "type": "module" }\n')
await symlink(path.join(repository, 'node_modules'), path.join(output, 'node_modules'), 'dir')
await mkdir(path.join(output, 'node'), { recursive: true })
await cp(new URL('./node/bootstrap.mjs', import.meta.url), path.join(output, 'node/bootstrap.mjs'))
await cp(new URL('./node/real-hub.mjs', import.meta.url), path.join(output, 'node/real-hub.mjs'))
await cp(new URL('./node/invitation.mjs', import.meta.url), path.join(output, 'node/invitation.mjs'))
await cp(new URL('./node/schema.mjs', import.meta.url), path.join(output, 'node/schema.mjs'))
await cp(new URL('./node/surrogate.mjs', import.meta.url), path.join(output, 'node/surrogate.mjs'))
await cp(new URL('./node/events.mjs', import.meta.url), path.join(output, 'node/events.mjs'))
await cp(new URL('./node/stack.mjs', import.meta.url), path.join(output, 'node/stack.mjs'))
await cp(new URL('./node/mute.mjs', import.meta.url), path.join(output, 'node/mute.mjs'))

const readSource = name => readFile(path.join(source, 'packages/memory/src', name), 'utf8')
const transportSource = await readSource('interhub/transport.ts')
const offersSource = await readSource('interhub/network.ts')
const literal = (text, name, separator = '=') => {
  const found = text.match(new RegExp(`\\b${name}(?:: [^=]+)? ?${separator} ?(\\{[^}]*\\}|\\[[^\\]]*\\]|[0-9_]+)`))
  if (!found) throw new Error(`no se encontró ${name} en la referencia`)
  return new Function('MAX_FRAME', `return ${found[1]}`)(55_000_000)
}
await writeFile(path.join(output, 'limits.json'), JSON.stringify({
  frames: literal(transportSource, 'FRAME_LIMITS'),
  redial_ms: literal(transportSource, 'JOIN_REDIAL_MS'),
  answer_ms: literal(transportSource, 'JOIN_REQUEST_ANSWER_MS'),
  redial_gap_ms: literal(transportSource, 'JOIN_REDIAL_GAP_MS'),
  attempts_per_minute: literal(transportSource, 'JOIN_ATTEMPTS_PER_MINUTE'),
  attempts_per_connection: literal(transportSource, 'JOIN_ATTEMPTS_PER_CONNECTION'),
  offer_backoff_max_ms: literal(offersSource, 'OFFER_BACKOFF_MAX_MS'),
}))
