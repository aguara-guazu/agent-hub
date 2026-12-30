import { execFileSync } from 'node:child_process'
import { createRequire } from 'node:module'
import { cp, mkdir, symlink, writeFile } from 'node:fs/promises'
import path from 'node:path'
import { pathToFileURL } from 'node:url'

const [repository, output] = process.argv.slice(2)
if (!repository || !output) throw new Error('usage: build-1.0.1.mjs <repository> <output>')

const require = createRequire(path.join(repository, 'package.json'))
let esbuild
try { esbuild = await import(pathToFileURL(require.resolve('esbuild')).href) } catch {
  throw new Error(`faltan dependencias para el fixture 1.0.1; ejecutá \`npm ci --prefix ${repository}\``)
}

const source = path.join(output, 'source')
await mkdir(source, { recursive: true })
const names = execFileSync('git', ['ls-tree', '-r', '--name-only', 'v1.0.1', 'packages/memory/src', 'packages/shared/src'], { cwd: repository, encoding: 'utf8' })
  .trim().split('\n').filter(Boolean)
for (const name of names) {
  const target = path.join(source, name)
  await mkdir(path.dirname(target), { recursive: true })
  const contents = execFileSync('git', ['show', `v1.0.1:${name}`], { cwd: repository })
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
await symlink(path.join(repository, 'node_modules'), path.join(output, 'node_modules'), 'dir')
await mkdir(path.join(output, 'node'), { recursive: true })
await cp(new URL('./node/bootstrap.mjs', import.meta.url), path.join(output, 'node/bootstrap.mjs'))
await cp(new URL('./node/real-hub.mjs', import.meta.url), path.join(output, 'node/real-hub.mjs'))
await cp(new URL('./node/invitation.mjs', import.meta.url), path.join(output, 'node/invitation.mjs'))
