/* global AbortSignal, Buffer */
import { createHash } from "node:crypto"
import { inflateRawSync } from "node:zlib"

const END_OF_DIRECTORY = 0x06054b50
const FIRST_EVENT_MS = 3_000

export const digest = data => createHash("sha256").update(data).digest("hex")

/** Text stays text so that identifiers inside it are aliased; anything else is compared by digest. */
export function content(data) {
  const text = data.toString("utf8")
  return Buffer.from(text).equals(data) && !text.includes("\0") ? text : { sha256: digest(data), binary_bytes: data.length }
}

/** Names, modes and contents of the entries of a ZIP, read from its central directory. */
export function zipEntries(bytes) {
  let end = bytes.length - 22
  while (end >= 0 && bytes.readUInt32LE(end) !== END_OF_DIRECTORY) end -= 1
  if (end < 0) return { invalid_zip: digest(bytes) }
  let at = bytes.readUInt32LE(end + 16)
  return Array.from({ length: bytes.readUInt16LE(end + 10) }, () => {
    const method = bytes.readUInt16LE(at + 10)
    const size = bytes.readUInt32LE(at + 20)
    const nameLength = bytes.readUInt16LE(at + 28)
    const local = bytes.readUInt32LE(at + 42)
    const name = bytes.toString("utf8", at + 46, at + 46 + nameLength)
    const mode = (bytes.readUInt32LE(at + 38) >>> 16).toString(8)
    const start = local + 30 + bytes.readUInt16LE(local + 26) + bytes.readUInt16LE(local + 28)
    const stored = bytes.subarray(start, start + size)
    at += 46 + nameLength + bytes.readUInt16LE(at + 30) + bytes.readUInt16LE(at + 32)
    return { name, mode, content: content(method === 8 ? inflateRawSync(stored) : stored) }
  })
}

/** A ZIP with stored entries, as `zipEntries` reads it; checksums are left empty. */
export function storedZip(entries) {
  const locals = []
  const centrals = []
  let offset = 0
  for (const { name, mode, content: body } of entries) {
    const file = Buffer.from(name)
    const data = Buffer.from(typeof body === "string" ? body : JSON.stringify(body))
    const local = Buffer.alloc(30)
    local.writeUInt32LE(0x04034b50, 0)
    local.writeUInt32LE(data.length, 18)
    local.writeUInt32LE(data.length, 22)
    local.writeUInt16LE(file.length, 26)
    const central = Buffer.alloc(46)
    central.writeUInt32LE(0x02014b50, 0)
    central.writeUInt32LE(data.length, 20)
    central.writeUInt32LE(data.length, 24)
    central.writeUInt16LE(file.length, 28)
    central.writeUInt32LE((parseInt(mode, 8) << 16) >>> 0, 38)
    central.writeUInt32LE(offset, 42)
    locals.push(local, file, data)
    centrals.push(central, file)
    offset += local.length + file.length + data.length
  }
  const directory = Buffer.concat(centrals)
  const end = Buffer.alloc(22)
  end.writeUInt32LE(END_OF_DIRECTORY, 0)
  end.writeUInt16LE(entries.length, 8)
  end.writeUInt16LE(entries.length, 10)
  end.writeUInt32LE(directory.length, 12)
  end.writeUInt32LE(offset, 16)
  return Buffer.concat([...locals, directory, end])
}

/** First event of a server-sent stream, or null when none arrives while the stream is open. */
export async function firstEvent(body) {
  const reader = body.getReader()
  const signal = AbortSignal.timeout(FIRST_EVENT_MS)
  const expired = new Promise(done => signal.addEventListener("abort", () => done({ done: true }), { once: true }))
  let received = ""
  try {
    while (!/\r?\n\r?\n/.test(received)) {
      const chunk = await Promise.race([reader.read(), expired])
      if (chunk.done) break
      received += Buffer.from(chunk.value).toString("utf8")
    }
  } finally { await reader.cancel().catch(() => {}) }
  const event = received.split(/\r?\n\r?\n/)[0]
  return event ? event.split(/\r?\n/) : null
}
