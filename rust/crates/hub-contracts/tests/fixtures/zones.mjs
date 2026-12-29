import process from "node:process"
import { URL } from "node:url"
import { readFileSync, readdirSync, writeFileSync } from "node:fs"
import { join } from "node:path"
import { gzipSync } from "node:zlib"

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

// Offset changes of every accepted name from 1970 to 2037, as [seconds since the epoch, offset in seconds].
const FROM = 0
const TO = Date.UTC(2038, 0, 1) / 1000
const DAY = 86_400
function transitions(name) {
  const format = new Intl.DateTimeFormat("en-US", { timeZone: name, hourCycle: "h23", year: "numeric", month: "numeric", day: "numeric", hour: "numeric", minute: "numeric", second: "numeric" })
  const offset = at => {
    const part = {}
    for (const { type, value } of format.formatToParts(at * 1000)) part[type] = Number(value)
    return Date.UTC(part.year, part.month - 1, part.day, part.hour, part.minute, part.second) / 1000 - at
  }
  let previous = offset(FROM)
  const found = [[FROM, previous]]
  for (let day = FROM + DAY; day < TO; day += DAY) {
    if (offset(day) === previous) continue
    let low = day - DAY
    let high = day
    while (high - low > 1) {
      const middle = Math.floor((low + high) / 2)
      if (offset(middle) === previous) low = middle
      else high = middle
    }
    previous = offset(day)
    found.push([high, offset(high)])
  }
  return found
}
const lists = []
const seen = new Map()
const zones = [...all, ...legacy].filter(name => resolve(name) !== null).map(name => {
  const list = transitions(name)
  const key = JSON.stringify(list)
  if (!seen.has(key)) seen.set(key, lists.push(list) - 1)
  return [name, seen.get(key)]
})
writeFileSync(new URL("offsets.json.gz", import.meta.url), gzipSync(JSON.stringify({ zones, lists }), { level: 9 }))
