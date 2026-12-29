import process from "node:process"
import { URL } from "node:url"
import { readFileSync, readdirSync, writeFileSync } from "node:fs"
import { join } from "node:path"

// Run with the Electron binary of the reference, passing the `tz` directory of the chrono-tz crate:
// ELECTRON_RUN_AS_NODE=1 electron tests/fixtures/zones.mjs <cargo registry>/chrono-tz-<version>/tz
const source = process.argv[2]
const names = new Set()
for (const file of readdirSync(source)) {
  if (file === "LICENSE" || file === "NEWS") continue
  for (const line of readFileSync(join(source, file), "utf8").split("\n")) {
    const words = line.replace(/#.*/, "").split(/\s+/)
    if (words[0] === "Zone") names.add(words[1])
    if (words[0] === "Link") names.add(words[2])
  }
}
// Identifiers ICU accepts that the tz database does not declare.
const legacy = [
  ..."ACT AET AGT ART AST BET BST CAT CNT CST CTT EAT ECT IET IST JST MIT NET NST PLT PNT PRT PST SST VST".split(" "),
  ..."AST4 AST4ADT CST6 CST6CDT EST5 EST5EDT HST10 MST7 MST7MDT PST8 PST8PDT YST9 YST9YDT".split(" ").map(name => `SystemV/${name}`),
  "Factory", "US/Pacific-New", "Canada/East-Saskatchewan",
]
const rejected = ["", "Z", "GMT+3", "UTC+3", "Etc/Unknown", "Etc/GMT+15", "+24:00", "+05:60", "+05:30:00", "America/Nowhere"]
const offsets = ["+05", "+0500", "-03:00", "\u221203:00", "+00:00", "-00:00", "+23:59"]

const resolve = name => {
  try { return new Intl.DateTimeFormat("en", { timeZone: name }).resolvedOptions().timeZone } catch { return null }
}
const all = [...names].sort()
const table = [...all, ...legacy, ...rejected, ...offsets].map(name => [name, resolve(name)])
writeFileSync(new URL("zones.json", import.meta.url), JSON.stringify({ icu: process.versions.icu, tz: process.versions.tz, table }))

const aliases = table.filter(([name, canonical]) => canonical !== null && canonical !== name && (names.has(name) || legacy.includes(name)))
const known = legacy.filter(name => resolve(name) === name)
writeFileSync(new URL("../../src/zone_aliases.tsv", import.meta.url), [...aliases, ...known.map(name => [name, name])].map(pair => pair.join("\t")).join("\n") + "\n")
