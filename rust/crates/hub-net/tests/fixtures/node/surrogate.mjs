import { canonical, digest, encrypt, identity, publicIdentity, signature } from '../real-crypto.mjs'
import { eventSchema, payloadSchema, policySchema } from '../real-schema.mjs'

const who = await identity(Buffer.alloc(32, 7).toString('base64url'), 'Hub \ud800')
const author = publicIdentity(who)
const key = Buffer.alloc(32, 9).toString('base64url')
const created_at = '2026-12-29T20:00:00.000Z'

const payload = payloadSchema.parse({ kind: 'message', text: 'cut 😀'.slice(0, 5), agent: null, agent_label: 'label \udc00', to_member: null,
  to_agent: null, expires_at: '2026-12-30T20:00:00.000Z', reply_to: null, private_body: null, sender_body: null })
const header = { project: '018f47f2-a662-7ba4-a43f-f4ac61844f4f', policy: 'policy', author: who.id, created_at, nonce: '018f47f2-a661-7b7d-a847-327e7928e912' }
const unsigned = { ...header, body: encrypt(payload, key, `event:${digest(header)}`) }
const event = eventSchema.parse({ ...unsigned, id: digest(unsigned), signature: signature(unsigned, who) })

const policy = { project: header.project, revision: 0, parent: null, issuer: who.id, epoch: header.nonce, created_at,
  members: [{ identity: author, role: 'owner', invite: true, expires_at: null, revoked: false }],
  keys: {}, recovery_keys: {}, history: [], supersedes: [] }
const signed = policySchema.parse({ ...policy, signature: signature(policy, who) })

process.stdout.write(JSON.stringify({ key, author: JSON.stringify(author), header: JSON.stringify(header), event: JSON.stringify(event),
  payload: canonical(payload), stored: JSON.stringify(payload), payload_digest: digest(payload), policy: JSON.stringify(signed), policy_digest: digest(policy) }))
