// The library scan and the unmanaged inventory of 1.0.x over a synthetic home.
import { pathToFileURL } from "node:url"

const dist = (file) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/daemon/dist/${file}`).href)
const external = await dist("external_skills.js")
const { readUnmanaged } = await dist("unmanaged.js")
const { adapterFor, CLI_KINDS } = await dist("adapters/index.js")

const home = process.argv[2]
const scan = external.scanExternalSkills(home)
const inventories = CLI_KINDS.map((kind) => readUnmanaged(kind, adapterFor(kind), home, () => new Date(0)))
process.stdout.write(JSON.stringify({ scan, digest: external.scanDigest(scan), inventories }), () => process.exit(0))
