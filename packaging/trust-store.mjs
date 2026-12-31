import { Buffer } from "node:buffer"
import { createPublicKey } from "node:crypto"

const KEY_ID = /^[A-Za-z0-9._-]{1,64}$/

/**
 * The public trust store of the updates in its canonical form, or null when there is none. The rules are the ones
 * that the updater applies when it loads it: a store that it would reject must never ship.
 */
export function canonicalTrustStore(source) {
  // An unset variable of GitHub expands to an empty string.
  if (!source) return null
  const fail = (reason) => { throw new Error(`AGENTHUB_UPDATE_TRUST: ${reason}`) }
  const only = (value, names) => value && typeof value === "object" && Object.keys(value).every(name => names.includes(name))
  const trust = JSON.parse(source)
  if (!only(trust, ["schema", "keys", "revoked"]) || trust.schema !== 1 || !Array.isArray(trust.keys) || !Array.isArray(trust.revoked)) fail("expected {schema:1, keys:[], revoked:[]}")
  const keys = trust.keys.map(entry => {
    if (!only(entry, ["id", "ed25519_spki_b64"]) || typeof entry.id !== "string" || !KEY_ID.test(entry.id)) fail("every key is {id, ed25519_spki_b64}")
    let key
    try { key = createPublicKey({ key: Buffer.from(entry.ed25519_spki_b64, "base64"), format: "der", type: "spki" }) } catch { key = null }
    if (key?.asymmetricKeyType !== "ed25519") fail(`${entry.id} is not an Ed25519 key in DER SPKI`)
    return { id: entry.id, ed25519_spki_b64: entry.ed25519_spki_b64 }
  })
  if (new Set(keys.map(key => key.id)).size !== keys.length) fail("repeated key")
  if (!trust.revoked.every(id => typeof id === "string" && KEY_ID.test(id)) || new Set(trust.revoked).size !== trust.revoked.length) fail("invalid or repeated revocation")
  if (!keys.some(key => !trust.revoked.includes(key.id))) fail("every key is revoked")
  const order = (a, b) => (a < b ? -1 : a > b ? 1 : 0)
  return JSON.stringify({ schema: 1, keys: keys.sort((a, b) => order(a.id, b.id)), revoked: [...trust.revoked].sort() })
}
