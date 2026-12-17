import { fstatSync, lstatSync, statSync, type BigIntStats } from "node:fs"

/** Portable physical identity: exact bigint values serialized as decimal strings. */
export interface DurableFileIdentity {
  dev: string
  ino: string
}

export function identityFromBigIntStats(info: Pick<BigIntStats, "dev" | "ino">): DurableFileIdentity | null {
  if (info.dev === 0n || info.ino === 0n) return null
  return { dev: info.dev.toString(10), ino: info.ino.toString(10) }
}

export function statFileIdentity(path: string): DurableFileIdentity | null {
  const info = statSync(path, { bigint: true })
  if (!info.isFile() || info.isSymbolicLink()) return null
  return identityFromBigIntStats(info)
}

export function lstatFileIdentity(path: string): DurableFileIdentity | null {
  const info = lstatSync(path, { bigint: true })
  if (!info.isFile() || info.isSymbolicLink()) return null
  return identityFromBigIntStats(info)
}

export function fstatFileIdentity(fd: number): DurableFileIdentity | null {
  const info = fstatSync(fd, { bigint: true })
  if (!info.isFile()) return null
  return identityFromBigIntStats(info)
}

export function sameDurableIdentity(
  left: DurableFileIdentity | null | undefined,
  right: DurableFileIdentity | null | undefined,
): boolean {
  if (!left || !right) return left === right
  return left.dev === right.dev && left.ino === right.ino
}

export function isDurableIdentity(value: { dev?: string; ino?: string } | null | undefined): boolean {
  return Boolean(value && value.dev !== undefined && value.ino !== undefined && value.dev !== "0" && value.ino !== "0")
}