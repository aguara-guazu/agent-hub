import { cp, rm } from "node:fs/promises"
import { join } from "node:path"
import { backupMask } from "../lib.mjs"
import { compareDatabases, compareStateFiles, homeFiles, recordingTracks } from "../state.mjs"

/**
 * Restores on an empty memory, under the same sandbox root so stored paths stay comparable. The hubs
 * arrive stopped; the snapshot named by `ctx.snapshot` comes from the main run.
 */
export async function restorePhase(s, ctx, seed) {
  const sides = Object.entries(s.hubs)
  await Promise.all(sides.map(async ([side, hub]) => {
    await cp(join(hub.root, "state/memory/backups", `${ctx.snapshot(side)}.ahb`), join(hub.root, "tmp/snapshot.ahb"))
    await rm(join(hub.root, "state"), { recursive: true, force: true })
    await cp(seed, join(hub.root, "state"), { recursive: true })
    await hub.start()
  }))
  const path = name => side => join(s.hubs[side].root, "tmp", name)
  const reads = async label => {
    await s.tool(`${label}: projects`, "list_entities", { kind: "project", limit: 100, offset: 0 })
    await s.tool(`${label}: documents`, "list_entities", { kind: "document", limit: 100, offset: 0 })
    await s.http(`${label}: recordings`, "GET", "/api/memory/recordings", { expect: 200 })
    await s.http(`${label}: backups`, "GET", "/api/memory/backups", { expect: 200, mask: backupMask })
  }
  await s.http("restore snapshot", "POST", "/api/memory/restore", { body: side => ({ path: path("snapshot.ahb")(side), allow_unauthenticated: true }), expect: 200, mask: backupMask })
  await s.http("request before restarting", "GET", "/api/memory/backups", { expect: "any", mask: backupMask })
  await Promise.all(sides.map(([, hub]) => hub.stop()))
  await Promise.all(sides.map(([, hub]) => hub.start()))
  await s.tamper?.(s.hubs.right.root, "restore")
  await reads("after restart")
  await s.http("after restart: original", "GET", side => `/api/memory/originals/${ctx.version(side)}`, { expect: 200 })
  s.same("recordings read after the restore", await s.both(hub => recordingTracks(hub.root)))
  s.same("files under HOME after the restore", await s.both(hub => homeFiles(hub.root)))
  await compareStateFiles(s, "files of the memory directory after the restore")
  await Promise.all(sides.map(([, hub]) => hub.stop()))
  await compareDatabases(s)
}
