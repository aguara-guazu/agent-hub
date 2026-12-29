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

  record(map, key, succeeded, label) {
    if (!map.has(key)) map.set(key, { success: new Set(), error: new Set() })
    map.get(key)[succeeded ? "success" : "error"].add(label)
  }

  route(method, url, status, label) {
    const path = url.split("?")[0]
    const found = this.patterns.find(candidate => candidate.route.method === method && candidate.expression.test(path))
    if (found) this.record(this.routes, `${method} ${found.route.path}`, status < 400, label)
  }

  tool(name, failed, label) {
    this.record(this.tools, name, !failed, label)
  }

  command(name, succeeded, label) {
    this.record(this.commands, name, succeeded, label)
  }

  matrix(excluded) {
    const entry = (map, key) => {
      const seen = map.get(key)
      if (!seen) return { level: "uncovered", reason: excluded(key) ?? "no case exercises it", cases: [] }
      const flow = labels => [...labels].filter(label => !label.startsWith("sweep:"))
      const level = flow(seen.success).length ? "flow-success" : flow(seen.error).length ? "flow-error" : "sweep-only"
      return { level, cases: [...flow(seen.success), ...flow(seen.error), ...seen.success, ...seen.error].filter((label, index, all) => all.indexOf(label) === index).slice(0, 6) }
    }
    const rows = [
      ...this.inventory.routes.map(route => ({ kind: "route", key: `${route.method} ${route.path}`, modules: route.modules })),
      ...this.inventory.tools.map(tool => ({ kind: "tool", key: tool.name, modules: tool.modules })),
      ...this.inventory.commands.map(command => ({ kind: "command", key: command.name, modules: [] })),
    ].map(row => ({ ...row, ...entry(row.kind === "route" ? this.routes : row.kind === "tool" ? this.tools : this.commands, row.key) }))
    const totals = {}
    for (const row of rows) {
      totals[row.kind] ??= { total: 0, "flow-success": 0, "flow-error": 0, "sweep-only": 0, uncovered: 0 }
      totals[row.kind].total += 1
      totals[row.kind][row.level] += 1
    }
    return { totals, rows }
  }
}
