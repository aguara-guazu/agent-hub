/** Cases run with a module, or all of them, switched off. */
const OFF = /^(\S+ on\/off\/on: off |all modules off: )/

/** What the reference said when it refused. */
const LEVELS = ["success", "error-only", "off-only", "sweep-only", "uncovered"]

const answered = body => String(body?.detail ?? body?.error?.message ?? body?.message ?? JSON.stringify(body) ?? "").slice(0, 160)

const pattern = path => new RegExp(`^${path.replace(/:[A-Za-z]+/g, "[^/]+")}$`)

export class Coverage {
  constructor(inventory) {
    this.inventory = inventory
    // Literal segments win over parameters, as in the router.
    this.patterns = inventory.routes
      .map(route => ({ route, expression: pattern(route.path), params: route.path.split(":").length }))
      .sort((a, b) => a.params - b.params)
    this.routes = new Map()
    this.tools = new Map()
    this.commands = new Map()
  }

  record(map, key, succeeded, label, answer) {
    if (!map.has(key)) map.set(key, { success: new Set(), error: new Set(), answers: new Set() })
    if (!succeeded && answer && !OFF.test(label) && !label.startsWith("sweep:")) map.get(key).answers.add(answer)
    map.get(key)[succeeded ? "success" : "error"].add(label)
  }

  route(method, url, status, label, body) {
    const path = url.split("?")[0]
    const found = this.patterns.find(candidate => candidate.route.method === method && candidate.expression.test(path))
    if (found) this.record(this.routes, `${method} ${found.route.path}`, status < 400, label, `${status} ${answered(body)}`)
  }

  tool(name, failed, label, text) {
    this.record(this.tools, name, !failed, label, String(text ?? "").slice(0, 160))
  }

  command(name, succeeded, label) {
    this.record(this.commands, name, succeeded, label)
  }

  matrix(excluded) {
    const entry = (map, key) => {
      const seen = map.get(key)
      if (!seen) return { level: "uncovered", reason: excluded(key) ?? "no case exercises it", cases: [] }
      const flow = labels => [...labels].filter(label => !label.startsWith("sweep:"))
      const level = flow(seen.success).length ? "success" : flow(seen.error).some(label => !OFF.test(label)) ? "error-only" : flow(seen.error).length ? "off-only" : "sweep-only"
      const cases = [...flow(seen.success), ...flow(seen.error), ...seen.success, ...seen.error].filter((label, index, all) => all.indexOf(label) === index).slice(0, 6)
      return { level, cases, ...(level === "success" ? {} : { answers: [...seen.answers].slice(0, 3) }) }
    }
    const rows = [
      ...this.inventory.routes.map(route => ({ kind: "route", key: `${route.method} ${route.path}`, modules: route.modules })),
      ...this.inventory.tools.map(tool => ({ kind: "tool", key: tool.name, modules: tool.modules })),
      ...this.inventory.commands.map(command => ({ kind: "command", key: command.name, modules: [] })),
    ].map(row => ({ ...row, ...entry(row.kind === "route" ? this.routes : row.kind === "tool" ? this.tools : this.commands, row.key) }))
    const empty = () => ({ total: 0, ...Object.fromEntries(LEVELS.map(level => [level, 0])) })
    const count = (table, name, level) => {
      table[name] ??= empty()
      table[name].total += 1
      table[name][level] += 1
    }
    const totals = {}
    const modules = {}
    for (const row of rows) {
      count(totals, row.kind, row.level)
      if (row.kind !== "command") for (const module of row.modules?.length ? row.modules : ["no module"]) count(modules, module, row.level)
    }
    return { totals, modules, rows }
  }
}
