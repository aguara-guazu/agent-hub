// Runs the update formats of desktop/dist over one scenario read from stdin and prints what they did.
import { readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const repository = process.env.REPOSITORY
const load = (name) => import(pathToFileURL(join(repository, "desktop/dist", name)).href)

const input = await new Promise((resolve) => {
  let text = ""
  process.stdin.setEncoding("utf8")
  process.stdin.on("data", (chunk) => { text += chunk })
  process.stdin.on("end", () => resolve(JSON.parse(text)))
})

const message = (error) => (error instanceof Error ? error.message : String(error))
const attempt = (run) => {
  try { return { ok: run() ?? null } } catch (error) { return { error: message(error) } }
}
const optional = (text) => (text === null ? undefined : JSON.parse(text))

/** Every file of the folder, with its mode and contents. */
function snapshot(folder) {
  let names
  try { names = readdirSync(folder).sort() } catch { return [] }
  return names.map((name) => {
    const path = join(folder, name)
    const info = statSync(path)
    if (info.isDirectory()) return [`${name}/`, snapshot(path)]
    return [name, (info.mode & 0o777).toString(8), readFileSync(path, "utf8")]
  })
}

const modes = {
  async contract({ journals, layouts, lists, blocks, markers }) {
    const contract = await load("update-contract.js")
    const phases = [...contract.PHASES, ...contract.TERMINAL_PHASES]
    return {
      journals: journals.map((raw) => attempt(() => JSON.stringify(contract.parseTransaction(JSON.parse(raw))))),
      layouts: layouts.map(({ raw, stateDir }) => attempt(() => contract.validateLayout(contract.parseTransaction(JSON.parse(raw)), stateDir))),
      advance: phases.map((from) => phases.map((to) => contract.canAdvance(from, to))),
      ranks: phases.map((phase) => contract.phaseRank(phase)),
      lists: lists.map((raw) => contract.parseBlacklist(optional(raw))),
      blocks: blocks.map(({ entries, version }) =>
        [undefined, null, "a".repeat(64), "b".repeat(64)].map((digest) => contract.blocked(entries, version, digest))),
      markers: markers.map((raw) => [contract.parseStartedMarker(JSON.parse(raw)), contract.parseHealthyMarker(JSON.parse(raw))]),
      crosses: journals.map((raw) => attempt(() => contract.crossesMemoryUpgrade(contract.parseTransaction(JSON.parse(raw))))),
    }
  },

  async trust({ sets, manifests, bundled }) {
    const trust = await load("update-trust.js")
    const { t } = await load("i18n.js")
    const rejected = { [t("updater.manifestInvalid")]: "manifest", [t("updater.signatureInvalid")]: "signature" }
    return {
      sets: sets.map(({ raw, requireActive, schema }) => trust.parseTrustSet(JSON.parse(raw), { requireActive, schema })),
      manifests: manifests.map(({ raw, signature, set, require }) => {
        try {
          const found = trust.verifyManifest(Buffer.from(raw), signature === null ? null : Buffer.from(signature), set, require)
          return { ok: [found.manifest, found.trust, found.keyId ?? null] }
        } catch (error) { return { error: rejected[message(error)] ?? message(error) } }
      }),
      bundled: bundled.map((path) => trust.loadBundledTrust(path)),
      effective: sets.flatMap(({ raw }) => {
        const set = trust.parseTrustSet(JSON.parse(raw))
        if (!set) return []
        const other = { keys: [], revoked: ["old", "shared"] }
        return [trust.effectiveTrust(set, null), trust.effectiveTrust(other, set), trust.effectiveTrust(set, other)]
      }),
    }
  },

  async store({ stateDir, operations }) {
    const { UpdateStore, UpdateStateCorruptError } = await load("update-state.js")
    const journal = await load("update-transaction.js")
    const store = new UpdateStore(stateDir)
    const run = {
      read: () => store.read(),
      noteInstalled: (version) => store.noteInstalled(version),
      allows: (candidate, current, digest) => store.allows(candidate, current, digest === "any" ? undefined : digest),
      enabled: (value) => { store.setEnabled(value); return store.isEnabled() },
      requireSignature: () => store.setRequireSignature(),
      adopt: (trust) => store.adoptTrust(trust),
      writeIntent: (intent) => store.writeStopIntent(intent),
      readIntent: () => store.readStopIntentState(),
      clearIntent: () => store.clearStopIntent(),
      stage: (transaction) => store.stageTransaction(transaction),
      journal: () => journal.readTransaction(store.dir),
      advance: (id, phase, patch) => { const written = journal.advancePhase(store.dir, id, phase, patch); return written.phase },
      blacklist: (entry, id) => journal.addToBlacklist(store.dir, entry, id),
      merge: () => journal.mergeBlacklistSidecars(store.dir),
      clear: (id) => journal.clearTransactionFiles(store.dir, id),
      raw: (name, text) => writeFileSync(join(store.dir, name), text, { mode: 0o600 }),
      lock: (owner) => {
        const first = journal.acquireSwapBackLock(store.dir, owner, () => true)
        const second = journal.acquireSwapBackLock(store.dir, owner, () => true)
        first?.release()
        const third = journal.acquireSwapBackLock(store.dir, owner, () => true)
        third?.release()
        return [first !== null, second !== null, third !== null]
      },
      drop: (name) => rmSync(join(store.dir, name)),
      remnants: (installed) => journal.hasIncomingRemnants(installed),
    }
    return operations.map(([name, ...args]) => {
      let result
      try { result = { ok: run[name](...args) ?? null } } catch (error) {
        result = { error: error instanceof UpdateStateCorruptError ? "corrupt-state" : message(error) }
      }
      return { result, files: snapshot(store.dir) }
    })
  },
}

process.stdout.write(JSON.stringify(await modes[input.mode](input)))
