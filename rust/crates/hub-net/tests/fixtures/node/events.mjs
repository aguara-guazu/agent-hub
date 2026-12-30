// Runs `SharedEvents.receive` of 1.0.1 over events built here, with storage replaced by the values of each case.
import { createHash } from 'node:crypto'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { digest, encrypt, identity, publicIdentity, signature } from '../real-crypto.mjs'
import { SharedEvents } from '../real-events.mjs'

const now = Date.now()
const at = offset => new Date(now + offset).toISOString()
const PROJECT = '018f47f2-a662-7ba4-a43f-f4ac61844f4f'
const EPOCH = '018f47f2-a661-7b7d-a847-327e7928e912'
const DAY = 86_400_000
const key = Buffer.alloc(32, 9).toString('base64url')
const [owner, writer, reader, foreign, recovery] = await Promise.all([1, 2, 3, 4, 5].map(n => identity(Buffer.alloc(32, n).toString('base64url'), `Hub ${n}`)))
const member = (who, role, extra = {}) => ({ identity: publicIdentity(who), role, invite: false, expires_at: role === 'owner' ? null : at(DAY), revoked: false, ...extra })
const policy = (members, extra = {}) => ({ project: PROJECT, revision: 0, parent: null, issuer: owner.id, epoch: EPOCH, created_at: at(-3 * DAY), members,
  keys: {}, recovery_keys: {}, history: [], supersedes: [], signature: 'unchecked', ...extra })
const base = policy([member(owner, 'owner'), member(writer, 'maintainer'), member(reader, 'reader')])

const envelope = { enc: 'enc', ciphertext: 'cipher' }
const message = extra => ({ kind: 'message', text: 'synthetic', agent: null, agent_label: 'label', to_member: null, to_agent: null,
  expires_at: at(DAY), reply_to: null, private_body: null, sender_body: null, ...extra })
const bytes = Buffer.from('synthetic attachment')
const attachment = extra => ({ format: 'agenthub-file-v1', filename: 'a.txt', mime_type: 'text/plain', size: bytes.length,
  sha256: createHash('sha256').update(bytes).digest('hex'), data_base64: bytes.toString('base64'), ...extra })
const publication = extra => ({ kind: 'publication', key: 'k', previous: [], title: 't', source_kind: 'document',
  fragments: [{ text: 'one', speaker: 's', offset_ms: 0 }, { text: 'two' }], url: null, occurred_at: null, attachment: null,
  facts: [{ text: 'f', category: 'c', evidence: [0, 1] }], agent: null, processing_key: null, ...extra })
const object = value => ({ kind: 'object', key: 'k', previous: [], agent: null, value })
const task = extra => object({ kind: 'task', title: 't', description: '', status: 'todo', external_url: null, ...extra })
const fields = [{ key: 'name', label: '  Name  ', type: 'text', required: true }, { key: 'count', label: 'Count', type: 'number' },
  { key: 'on', label: 'On', type: 'boolean' }, { key: 'day', label: 'Day', type: 'date' }, { key: 'when', label: 'When', type: 'datetime' },
  { key: 'extra', label: 'Extra', type: 'json' }]
const collection = (values, extra = {}) => object({ kind: 'collection', title: 't', description: '', fields, rows: [{ key: 'r', values }], ...extra })
const row = { name: 'n', count: 2, on: false, day: '2026-01-31', when: '2026-01-31T10:00:00+03:00', extra: { b: [1, { a: null }], a: '\ud800' } }
const claim = offset => ({ kind: 'claim', key: 'k', expires_at: at(-1000 + offset), agent: null })

const payloads = {
  message: message(), surrogates: message({ text: 'cut \ud83d', agent_label: '\udc00' }), private: message({ to_member: writer.id, to_agent: 'a', private_body: envelope, sender_body: envelope }),
  'private without envelopes': message({ to_member: writer.id }), 'envelopes without recipient': message({ private_body: envelope, sender_body: envelope }),
  'agent without member': message({ to_agent: 'a' }), 'foreign recipient': message({ to_member: foreign.id, private_body: envelope, sender_body: envelope }),
  'empty recipient': message({ to_member: '' }), 'already expired': message({ expires_at: at(-1000) }), 'thirty days': message({ expires_at: at(-1000 + 30 * DAY) }),
  'over thirty days': message({ expires_at: at(30 * DAY) }), 'unknown key': message({ extra: 1 }), 'unknown kind': { kind: 'other' },
  publication: publication(), 'no fragments': publication({ fragments: [], facts: [] }), 'event without fragments': publication({ source_kind: 'event', fragments: [], facts: [] }),
  'fact without evidence': publication({ facts: [{ text: 'f', category: 'c', evidence: [] }] }), 'evidence out of range': publication({ facts: [{ text: 'f', category: 'c', evidence: [2] }] }),
  'web url': publication({ url: '  HTTPS://example.invalid/a ' }), 'empty url': publication({ url: '' }), 'ftp url': publication({ url: 'ftp://example.invalid' }),
  'not a url': publication({ url: 'nonsense' }), 'url after a no-break space': publication({ url: '\u00a0http://example.invalid' }), 'url with a newline': publication({ url: 'ht\ntp://example.invalid' }),
  'occurred with offset': publication({ occurred_at: '2026-01-01T10:00:00+03:00' }), 'occurred as a date': publication({ occurred_at: '2026-01-01' }), 'occurred empty': publication({ occurred_at: '' }),
  attachment: publication({ attachment: attachment() }), 'attachment size': publication({ attachment: attachment({ size: 1 }) }),
  'attachment digest': publication({ attachment: attachment({ sha256: '0'.repeat(64) }) }),
  'attachment with spaces': publication({ attachment: attachment({ data_base64: ` ${bytes.toString('base64').replace(/(.{4})/g, '$1\n')}` }) }),
  'attachment url alphabet': publication({ attachment: attachment({ data_base64: bytes.toString('base64url') }) }),
  'attachment data after padding': publication({ attachment: attachment({ data_base64: `${bytes.toString('base64')}=QUJD` }) }),
  'attachment dangling symbol': publication({ attachment: attachment({ data_base64: `${Buffer.from('synthetic attachment!').toString('base64')}A` }) }),
  task: task(), 'task url': task({ external_url: 'http://example.invalid' }), 'task mail url': task({ external_url: 'mailto:a@example.invalid' }),
  collection: collection(row), 'entity field': collection({}, { fields: [{ key: 'ref', label: 'Ref', type: 'entity' }] }),
  'repeated rows': collection(row, { rows: [{ key: 'r', values: row }, { key: 'r', values: row }] }), 'repeated fields': collection({}, { fields: [fields[1], fields[1]] }),
  'unknown field': collection({ ...row, other: 1 }), 'missing required': collection({ count: 1 }), 'empty required': collection({ name: '' }),
  'null optional': collection({ name: 'n', count: null, day: '' }), 'text as number': collection({ name: 1 }), 'number as text': collection({ name: 'n', count: '1' }),
  'boolean as number': collection({ name: 'n', on: 0 }), 'bad date': collection({ name: 'n', day: '2026-02-30' }), 'bad datetime': collection({ name: 'n', when: '2026-01-31 10:00' }),
  'blank label': collection({}, { fields: [{ key: 'name', label: '   ', type: 'text' }] }),
  observation: { kind: 'observation', publication: 'a'.repeat(64), agent: null }, 'short observation': { kind: 'observation', publication: 'a', agent: null },
  receipt: { kind: 'receipt', message: 'm', agent: null, state: 'read' }, claim: claim(600_000), 'long claim': claim(600_001),
}

function build(payload, { author = writer, signer = author, created = -1000, document = base, origin } = {}) {
  const header = { project: PROJECT, policy: 'policy', author: author.id, created_at: at(created), nonce: EPOCH, ...(origin ? { origin_seq: origin } : {}) }
  const unsigned = { ...header, body: encrypt(payload, key, `event:${digest(header)}`) }
  return { event: { ...unsigned, id: digest(unsigned), signature: signature(unsigned, signer) }, policy: document }
}

const cases = Object.entries(payloads).map(([name, payload]) => ({ name, ...build(payload) }))
const without = (who, extra) => policy([member(owner, 'owner'), member(who, 'maintainer', extra)])
const add = (name, built, extra = {}) => cases.push({ name, ...built, ...extra })
add('reader publishes', build(message(), { author: reader }))
add('reader receipt', build(payloads.receipt, { author: reader }))
add('revoked author', build(message(), { document: without(writer, { revoked: true }) }))
add('expired author', build(message(), { document: without(writer, { expires_at: at(-DAY) }) }))
add('foreign author', build(message(), { author: foreign }))
add('future date', build(message(), { created: 400_000 }))
add('before the policy', build(message(), { created: -4 * DAY }))
add('other signer', build(message(), { signer: owner }))
add('missing policy', { ...build(message()), policy: null })
add('origin sequence', build(message(), { origin: 7 }))
const changed = build(message())
add('altered event', { ...changed, event: { ...changed.event, author: owner.id } })
add('current revoked', build(message()), { current: without(writer, { revoked: true }) })
const kept = build(message())
add('current revoked but confirmed', kept, { current: { ...without(writer, { revoked: true }), history: [kept.event.id] } })
add('current reader', build(message()), { current: policy([member(owner, 'owner'), member(writer, 'reader')]) })
const archive = { policy_hash: 'taken', policies: ['policy'], exported_at: at(0) }
add('archived', build(message()), { current: without(writer, { revoked: true }), current_hash: 'taken', archive })
add('archived under recovery', build(message()), { current: { ...without(writer, { revoked: true }), issuer: recovery.id, parent: 'taken' }, archive })
add('archived elsewhere', build(message()), { current: without(writer, { revoked: true }), archive })

// The sequence floors of 1.0.1 live in a database of their own inside the vault directory.
const directory = mkdtempSync(join(tmpdir(), 'agenthub-events-'))
const results = []
for (const item of cases) {
  const current = item.current ?? base
  const current_hash = item.current_hash ?? 'current'
  let stored = null
  const sql = { query: async (text, args) => {
    if (!text.startsWith('INSERT INTO shared_events')) return [{ seq: 0 }]
    stored = args[3]
    return []
  } }
  const events = Object.create(SharedEvents.prototype)
  Object.assign(events, {
    store: { db: { query: async text => text.includes('shared_policies') && item.policy ? [{ document: item.policy }] : [], transaction: async work => work(sql) } },
    vault: { directory, read: () => undefined, save: () => {} },
    get: async () => ({ policy: current, policy_hash: current_hash, genesis: { recovery: { id: recovery.id } } }),
    keys: async () => ({ [EPOCH]: key }),
  })
  let outcome
  try {
    await events.receive(item.event, 'peer', item.archive)
    outcome = { ok: true, stored }
  } catch (error) {
    outcome = { ok: false, status: error.status ?? error.statusCode ?? 500, message: String(error.message) }
  }
  results.push({ name: item.name, event: JSON.stringify(item.event), policy: item.policy && JSON.stringify(item.policy), current: JSON.stringify(current),
    current_hash, archive: item.archive ? JSON.stringify(item.archive) : null, ...outcome })
}
rmSync(directory, { recursive: true, force: true })
process.stdout.write(JSON.stringify({ now: Date.now(), key, recovery_id: recovery.id, results }))
