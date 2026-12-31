// Runs what the desktop of 1.0.3 does without windows over the scenarios read from stdin.
import { readFileSync } from "node:fs"
import { registerHooks } from "node:module"
import { join } from "node:path"
import { mock } from "node:test"
import { pathToFileURL } from "node:url"

const dist = join(process.env.REPOSITORY, "desktop/dist")
const load = (name) => import(pathToFileURL(join(dist, name)).href)

/** The modules keep what they import, so what each scenario needs hangs from `now`. */
const now = {}
globalThis.electron = { powerSaveBlocker: { start: (kind) => now.start(kind), stop: (id) => now.stop(id) } }
const names = ["app", "BrowserWindow", "ipcMain", "Menu", "Notification", "powerSaveBlocker", "screen", "systemPreferences", "desktopCapturer", "session", "shell"]
const stub = names.map((name) => `export const ${name} = globalThis.electron.${name}`).join("\n")
registerHooks({
  resolve: (name, context, next) => (name === "electron" ? { url: "data:text/javascript," + encodeURIComponent(stub), shortCircuit: true } : next(name, context)),
})

const immediate = setImmediate
const settle = async () => { for (let turn = 0; turn < 6; turn++) await new Promise((resolve) => immediate(resolve)) }
const START = Date.parse("2026-12-30T12:00:00.000Z")
const STEP = 50

async function dictionaries() {
  const source = readFileSync(join(dist, "i18n.js"), "utf8") + "\nexport { es, en }"
  return import("data:text/javascript," + encodeURIComponent(source))
}

const flat = (node, start = "") => Object.entries(node)
  .flatMap(([key, value]) => (typeof value === "string" ? [start + key] : flat(value, start + key + ".")))

/** The modules with a core that answers what the scenario says, under a clock that only moves when told. */
async function app({ language, answers, steps }) {
  const { setActiveLanguage } = await load("i18n.js")
  setActiveLanguage(language ?? "es")
  const trace = [], state = { available: true, shows: true, offers: true }
  const write = (...entry) => trace.push([Date.now() - START, ...entry])
  const queues = structuredClone(answers)
  const call = (path, init = {}) => new Promise((resolve, reject) => {
    write("call", init.method ?? "GET", path, init.body ? JSON.parse(init.body) : null, init.headers?.["Content-Type"] ?? null)
    const queue = queues[path.split("?")[0]] ?? [{ error: true }]
    const answer = queue.length > 1 ? queue.shift() : queue[0]
    const end = () => (answer.error ? reject(new Error("no core")) : resolve(new Response(answer.raw ?? JSON.stringify(answer.body), { status: answer.status ?? 200 })))
    if (answer.delay) setTimeout(end, answer.delay)
    else end()
  })
  let blockers = 0
  now.start = (kind) => { write("awake", kind === "prevent-app-suspension"); return ++blockers }
  now.stop = (id) => write("awake", id !== blockers)
  const show = (notice) => { write("show", notice.title, notice.body, notice.route); return state.shows }
  const available = () => state.available
  const { createDesktopSchedules } = await load("modules/schedules/desktop.js")
  const { assistantFeed } = await load("modules/assistants/desktop.js")
  const { claudeSessionFeed } = await load("modules/agents/desktop.js")
  const { AutostartOffer } = await load("autostart-offer.js")
  const offer = new AutostartOffer({ isEnabled: () => false, wasOffered: () => false, markOffered: () => write("offer"), ask: async () => false })
  mock.timers.enable({ apis: ["setTimeout", "setInterval", "Date"], now: START })
  const parts = {
    schedules: createDesktopSchedules({
      coreFetch: call,
      canPoll: available,
      notifyOpening: show,
      offerAutostart: (events) => offer.consider(events),
    }),
    assistants: assistantFeed(call, show, available),
    agents: claudeSessionFeed(call, show, available),
  }
  for (const [name, ...values] of steps) {
    if (name === "advance") {
      for (let gone = 0; gone < values[0]; gone += STEP) { mock.timers.tick(STEP); await settle() }
    } else if (name === "answer") queues[values[0]] = structuredClone(values[1])
    else if (name === "available" || name === "shows") state[name] = values[0]
    else if (name === "language") setActiveLanguage(values[0])
    else void parts[values[0]][name]()
    await settle()
  }
  mock.timers.reset()
  return trace
}

async function restart({ platform, local, runs, files, language }) {
  const { restartClient, isClientRunning, supportsClientRestart } = await load("clients.js")
  const { setActiveLanguage } = await load("i18n.js")
  setActiveLanguage(language ?? "es")
  const trace = [], queues = structuredClone(runs), real = Date.now
  let clock = START
  Date.now = () => clock
  const deps = {
    platform,
    env: local === null ? {} : { LOCALAPPDATA: local },
    run: async (command, args) => {
      trace.push(["run", command, args])
      const queue = queues[command] ?? [1]
      return { code: queue.length > 1 ? queue.shift() : queue[0], stdout: "" }
    },
    launch: (command, args) => trace.push(["launch", command, args]),
    exists: (path) => files.includes(path),
    sleep: async (ms) => { clock += ms },
  }
  const answers = []
  for (const kind of ["claude_desktop", "kiro"]) {
    answers.push(supportsClientRestart(kind, platform), await isClientRunning(kind, deps), await restartClient(kind, deps))
  }
  Date.now = real
  return { answers, trace, waited: clock - START }
}

const modes = {
  app,
  restart,
  async texts() {
    const { es } = await dictionaries()
    const { t, setActiveLanguage } = await load("i18n.js")
    const said = {}
    for (const language of ["es", "en"]) {
      setActiveLanguage(language)
      said[language] = flat(es).filter((key) => !key.startsWith("updater.")).map((key) => {
        const values = Object.fromEntries([...t(key).matchAll(/\{(\w+)\}/g)].map(([, name]) => [name, `<{title} ${name}>`]))
        const many = key.match(/^(.*)_(one|other)$/)
        return [key, t(key), t(key, values), ...(many ? [1, 2, 0].map((count) => t(many[1], { ...values, count })) : [])]
      })
    }
    return { said, unknown: [t("no.such.{key}", { key: "x" }), t("no.such", { count: 2 })] }
  },
  async routes({ routes }) {
    const { allowedRoute, NavigationRelay } = await load("navigation.js")
    const sent = [], relay = new NavigationRelay((route) => sent.push(route)), log = []
    for (const route of routes) {
      log.push([route, allowedRoute(route) !== null, relay.request(route), relay.listening])
      if (log.length % 5 === 0) log.push(relay.attach())
      if (log.length % 11 === 0) relay.detach()
    }
    return { log, sent }
  },
  async tray({ views, shortcuts }) {
    const { buildTrayTemplate, trayTooltip } = await load("tray.js")
    const { setActiveLanguage } = await load("i18n.js")
    return ["es", "en"].map((language) => {
      setActiveLanguage(language)
      return { menus: views.map((view) => buildTrayTemplate(view)), tips: shortcuts.map((shortcut) => trayTooltip(shortcut)) }
    })
  },
  async version({ current, steps }) {
    const { createVersionInfoReader } = await load("version-info.js")
    let clock = START, next, asked = 0
    const read = createVersionInfoReader({
      currentVersion: current,
      now: () => clock,
      fetchRelease: async () => { asked++; if (next === "fail") throw new Error("x"); return next },
    })
    const told = []
    for (const [after, release] of steps) {
      clock += after
      next = release
      told.push(...(await Promise.all([read(), read()])), asked)
    }
    return told
  },
  async offer({ steps }) {
    const { AutostartOffer } = await load("autostart-offer.js")
    const trace = [], state = {}
    const offer = new AutostartOffer({
      isEnabled: () => state.enabled,
      setEnabled: (enabled) => trace.push(["enable", enabled]),
      wasOffered: () => state.offered,
      markOffered: () => trace.push("mark"),
      ask: async () => { trace.push("ask"); await settle(); return state.accepts },
    })
    for (const { events, ...changed } of steps) {
      Object.assign(state, changed)
      await Promise.all([offer.consider(events), offer.consider(events)])
      trace.push("end")
    }
    return trace
  },
  async tiles({ pictures }) {
    const { activeTile } = await load("active-tile.js")
    return pictures.map(({ points, width, height }) => activeTile(new Uint8ClampedArray(Buffer.from(points, "base64")), width, height))
  },
  async monitor({ folder, stopAfter }) {
    process.env.PATH = folder
    const { openLinuxMonitor } = await load("linux-monitor.js")
    const heard = []
    let lost = 0
    await new Promise((resolve) => {
      const stop = openLinuxMonitor((data) => { heard.push(Buffer.from(data)); if (stopAfter) { stop(); setTimeout(resolve, 300) } },
        () => { lost++; setTimeout(resolve, 100) })
    })
    return { heard: Buffer.concat(heard).toString(), lost }
  },
}

const input = JSON.parse(readFileSync(0, "utf8"))
const answers = []
for (const { mode, ...scenario } of input) answers.push(await modes[mode](scenario))
process.stdout.write(JSON.stringify(answers), () => process.exit())
