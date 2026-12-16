import { createHash } from "node:crypto"
import { closeSync, existsSync, fstatSync, openSync, readSync } from "node:fs"

function readAt(fd: number, buffer: Buffer, offset: number) {
  let done = 0
  while (done < buffer.length) {
    const n = readSync(fd, buffer, done, buffer.length - done, offset + done)
    if (!n) throw new Error("upgrade_source_changed")
    done += n
  }
}

// SQLite suma las palabras de a pares. El magic del WAL indica el orden de
// los bytes de esas palabras. Los checksums almacenados siempre son big-endian.
function frames(fd: number, baseSize: number, progress?: (bytes: number) => void) {
  const offsets = new Map<number, number>()
  const size = fstatSync(fd).size
  if (size <= 32) return
  const damaged = (): never => { throw new Error("upgrade_wal_invalid") }
  const header = Buffer.alloc(32)
  readAt(fd, header, 0)
  const magic = header.readUInt32BE(0), pageSize = header.readUInt32BE(8)
  if ((magic !== 0x377f0682 && magic !== 0x377f0683) || pageSize < 512 ||
      pageSize > 65536 || (pageSize & (pageSize - 1)) || header.readUInt32BE(4) !== 3007000) damaged()
  const word = magic === 0x377f0682 ? Buffer.prototype.readUInt32LE : Buffer.prototype.readUInt32BE
  let a = 0, b = 0
  const sum = (buf: Buffer, start: number, end: number) => {
    for (let i = start; i < end; i += 8) {
      a = (a + word.call(buf, i) + b) >>> 0
      b = (b + word.call(buf, i + 4) + a) >>> 0
    }
  }
  sum(header, 0, 24)
  if (a !== header.readUInt32BE(24) || b !== header.readUInt32BE(28)) damaged()
  const frame = Buffer.alloc(24 + pageSize)
  const pending = new Map<number, number>()
  let pages = 0, invalid = false
  for (let pos = 32; pos + frame.length <= size; pos += frame.length) {
    readAt(fd, frame, pos)
    progress?.(pos + frame.length)
    if (!frame.subarray(8, 16).equals(header.subarray(16, 24))) break
    const page = frame.readUInt32BE(0)
    const committed = frame.readUInt32BE(4)
    if (!invalid) {
      sum(frame, 0, 8)
      sum(frame, 24, frame.length)
      invalid = !page || a !== frame.readUInt32BE(16) || b !== frame.readUInt32BE(20)
    }
    // Un frame incompleto al final de una escritura se puede ignorar. Un
    // commit del mismo ciclo, incluso en ese frame, hace dudosa la imagen.
    if (invalid) {
      if (committed) damaged()
      continue
    }
    pending.set(page, pos + 24)
    if (committed) {
      pages = committed
      for (const [number, offset] of pending) offsets.set(number, offset)
      pending.clear()
    }
  }
  if (!pages) return
  if (pages * pageSize > baseSize + size) throw new Error("upgrade_wal_invalid")
  return { offsets, pageSize, pages }
}

// La misma imagen debe dar el mismo SHA-256 antes y después de un checkpoint.
// Leer sin abrir SQLite evita crear auxiliares o modificar el perfil de 0.15.
export function logicalDigest(path: string, progress?: (bytes: number) => void) {
  const db = openSync(path, "r")
  let wal: number | undefined
  try {
    const base = fstatSync(db).size
    if (existsSync(path + "-wal")) wal = openSync(path + "-wal", "r")
    let scanned = 0
    const image = wal === undefined ? undefined : frames(wal, base, bytes => {
      scanned = bytes
      progress?.(scanned)
    })
    const size = image ? image.pages * image.pageSize : base
    const hash = createHash("sha256")
    const buffer = Buffer.alloc(4 * 1024 ** 2)
    for (let pos = 0; pos < size; pos += buffer.length) {
      const chunk = buffer.subarray(0, Math.min(buffer.length, size - pos))
      const available = Math.max(0, Math.min(chunk.length, base - pos))
      readAt(db, chunk.subarray(0, available), pos)
      if (image && wal !== undefined) {
        for (let i = 0; i < chunk.length; i += image.pageSize) {
          const offset = image.offsets.get((pos + i) / image.pageSize + 1)
          if (offset !== undefined) readAt(wal, chunk.subarray(i, i + image.pageSize), offset)
          else if (i + image.pageSize > available) throw new Error("upgrade_wal_invalid")
        }
      }
      hash.update(chunk)
      progress?.(scanned + pos + chunk.length)
    }
    return hash.digest("hex")
  } finally {
    closeSync(db)
    if (wal !== undefined) closeSync(wal)
  }
}
