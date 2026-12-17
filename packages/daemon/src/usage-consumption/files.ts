import { StringDecoder } from "node:string_decoder"
import { open } from "node:fs/promises"
import type { ConsumptionEvent } from "@agenthub/shared"

/** Events read from one session file plus the cursor to store after they are sent. */
export interface SessionReadResult {
  events: ConsumptionEvent[]
  cursor: { file_path: string; file_offset: number; scan_state: unknown }
}

/** Non-negative finite numbers only; anything else counts as zero. */
export function num(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : 0
}

export type Block = { type?: string; text?: string; thinking?: string; id?: string; name?: string; input?: unknown; tool_use_id?: string; content?: unknown }

export function blocks(content: unknown): Block[] {
  return Array.isArray(content) ? (content as Block[]) : []
}

/** Length of text in a string or a list of text blocks. The text itself is never kept. */
export function textLength(content: unknown): number {
  if (typeof content === "string") return content.length
  return blocks(content).reduce((total, block) => total + (typeof block.text === "string" ? block.text.length : 0), 0)
}

export function parseLine(line: string): Record<string, any> | null {
  try {
    const row = JSON.parse(line) as unknown
    return row && typeof row === "object" ? (row as Record<string, any>) : null
  } catch {
    return null
  }
}

/**
 * Reads complete lines from `offset`. A file smaller than the offset was truncated or replaced,
 * so the read restarts at zero. The returned offset never points inside a line.
 */
export async function readFrom(path: string, offset: number, consume: (text: string, restarted: boolean) => void): Promise<number> {
  const handle = await open(path, "r")
  try {
    const { size } = await handle.stat()
    const start = size < offset ? 0 : offset
    if (start !== offset) consume("", true)
    if (start === size) return start
    const buffer = Buffer.allocUnsafe(Math.min(1024 * 1024, size - start))
    const decoder = new StringDecoder("utf8")
    let pos = start, complete = start, carry = ""
    while (pos < size) {
      const { bytesRead } = await handle.read(buffer, 0, Math.min(buffer.length, size - pos), pos)
      if (!bytesRead) break
      const part = buffer.subarray(0, bytesRead)
      let from = 0
      for (let lf = part.indexOf(10); lf !== -1; lf = part.indexOf(10, from)) {
        const line = carry + decoder.write(part.subarray(from, lf + 1))
        consume(line.slice(0, -1), false)
        carry = ""
        from = lf + 1
        complete = pos + from
      }
      if (from < bytesRead) carry += decoder.write(part.subarray(from))
      pos += bytesRead
    }
    return complete
  } finally { await handle.close() }
}
