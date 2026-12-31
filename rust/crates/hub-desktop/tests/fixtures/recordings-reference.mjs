// Runs the recordings of the desktop of 1.0.3 over the scenarios read from stdin, each in its folder.
import { EventEmitter } from "node:events"
import { appendFileSync, existsSync, linkSync, lstatSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, utimesSync, writeFileSync } from "node:fs"
import { registerHooks } from "node:module"
import { dirname, join } from "node:path"
import { mock } from "node:test"
import { pathToFileURL } from "node:url"

const { REPOSITORY } = process.env
const load = (path) => import(pathToFileURL(join(REPOSITORY, path)).href)
const START = Date.parse("2026-12-30T12:00:00.000Z")

/** The modules keep what they import, so what each scenario needs hangs from `world`. */
let world
const contents = () => {
  const ipc = Object.assign(new EventEmitter(), { handle() {} })
  return Object.assign(new EventEmitter(), {
    ipc, mainFrame: {}, isDestroyed: () => false, setWindowOpenHandler() {}, executeJavaScript: async () => {},
  })
}
class BrowserWindow extends EventEmitter {
  static getAllWindows() { return [] }
  constructor({ title }) {
    super()
    if (title && !world.is("asks")) throw new Error("no window")
    this.title = title
    this.webContents = contents()
    this.webContents.send = (_channel, command) => {
      if (command === "start") world.write("capture", "start")
      if (command === "stop") {
        world.write("capture", "stop")
        if (world.is("stops")) this.webContents.ipc.emit("agenthub-recorder:stopped", {})
      }
    }
  }
  isDestroyed() { return Boolean(this.gone) }
  isVisible() { return false }
  setVisibleOnAllWorkspaces() {}
  showInactive() {}
  async loadFile() {
    world.recorder = this
    const end = () => {
      if (world.is("opens")) this.webContents.ipc.emit("agenthub-recorder:ready", {})
      else this.webContents.emit("did-fail-load", {}, 1, "broken")
    }
    if (world.state.opens_after) setTimeout(end, world.state.opens_after)
    else end()
  }
  async loadURL(url) {
    const page = decodeURIComponent(url.slice(url.indexOf(",") + 1))
    const body = /<p>(.*)<\/p>/s.exec(page)[1].replaceAll("&lt;", "<").replaceAll("&gt;", ">").replaceAll("&amp;", "&")
    world.question = this
    world.write("ask", this.title, body)
  }
  destroy() {
    if (this.gone) return
    this.gone = true
    if (this.title) world.write("unask")
    else world.write("capture", "close")
  }
}
class Notification extends EventEmitter {
  static isSupported() { return true }
  constructor({ title, body }) { super(); Object.assign(this, { title, body }) }
  close() { if (!this.closed) world.write("untell"); this.closed = true }
}
const area = { workArea: { x: 0, y: 0, width: 1000, height: 800 } }
globalThis.electron = {
  app: { getVersion: () => "9.9.9" },
  BrowserWindow,
  Notification,
  ipcMain: { handle: (channel, answer) => { world.handlers[channel] = answer } },
  Menu: { buildFromTemplate: (items) => ({ popup: () => { world.menu = items; world.write("menu") } }) },
  powerSaveBlocker: { start: () => { world.write("awake", true); return 1 }, stop: () => world.write("awake", false) },
  screen: { getPrimaryDisplay: () => area, getDisplayNearestPoint: () => area, getCursorScreenPoint: () => ({ x: 0, y: 0 }) },
  systemPreferences: {
    getMediaAccessStatus: () => world.state.microphone ?? "granted",
    askForMediaAccess: async () => { world.write("microphone"); return world.is("accepts") },
  },
  desktopCapturer: { getSources: async () => { throw new Error("no permission") } },
  session: { fromPartition: () => ({ setPermissionRequestHandler() {}, setPermissionCheckHandler() {}, setDisplayMediaRequestHandler() {} }) },
  shell: { openExternal: async () => { throw new Error("no browser") } },
}
const stub = Object.keys(globalThis.electron).map((name) => `export const ${name} = globalThis.electron.${name}`).join("\n")
registerHooks({
  resolve: (name, context, next) => (name === "electron" ? { url: "data:text/javascript," + encodeURIComponent(stub), shortCircuit: true } : next(name, context)),
})

const immediate = setImmediate, timeout = setTimeout
/** Until nothing is read or written. */
async function settle() {
  for (let quiet = 0; quiet < 5;) {
    await new Promise((resolve) => immediate(resolve))
    quiet = process.getActiveResourcesInfo().some((name) => name.startsWith("FSReq")) ? 0 : quiet + 1
  }
}

const { setActiveLanguage } = await load("desktop/dist/i18n.js")
const { createDesktopRecording } = await load("desktop/dist/modules/transcriptions/desktop.js")
const { IPC } = await load("desktop/dist/ipc.js")
const locks = await load("packages/memory/dist/file-lock.js")

function files(folder) {
  const found = {}
  for (const entry of existsSync(folder) ? readdirSync(folder, { withFileTypes: true, recursive: true }) : []) {
    const path = join(entry.parentPath, entry.name), name = path.slice(folder.length + 1).replaceAll("\\", "/")
    if (entry.isDirectory()) { found[name] = null; continue }
    if (name.startsWith(".backup-pause-")) { found[name] = "asked"; continue }
    const text = readFileSync(path, "utf8")
    found[name] = name.endsWith(".json") || name.includes("backup-paused-") ? tolerant(text) : text
  }
  return found
}
const tolerant = (text) => { try { return JSON.parse(text) } catch { return text } }

async function run({ folder, language, platform, answers, steps }) {
  const recordings = join(folder, "recordings"), memory = join(folder, "memory"), trace = [], held = {}
  mkdirSync(memory, { recursive: true })
  setActiveLanguage(language ?? "es")
  mock.timers.enable({ apis: ["setTimeout", "setInterval", "Date"], now: START })
  const real = Object.getOwnPropertyDescriptor(process, "platform")
  if (platform) Object.defineProperty(process, "platform", { ...real, value: platform })
  const queues = structuredClone(answers)
  world = {
    state: {}, handlers: {}, live: [],
    is: (name) => world.state[name] !== false,
    write: (...entry) => trace.push([Date.now() - START, ...entry]),
  }
  const fetch = (path, init = {}) => new Promise((resolve, reject) => {
    const body = init.body ? JSON.parse(init.body) : null
    world.write("call", init.method ?? "GET", path, body)
    const queue = queues[path] ?? [{ error: true }]
    const answer = queue.length > 1 ? queue.shift() : queue[0]
    const end = () => {
      if (answer.removes) rmSync(body.directory, { recursive: true, force: true })
      if (answer.error) reject(new Error("no core"))
      else resolve(new Response(answer.raw ?? JSON.stringify(answer.body), { status: answer.status ?? 200 }))
    }
    if (answer.delay) setTimeout(end, answer.delay)
    else end()
  })
  const own = createDesktopRecording({
    stateDir: folder,
    paths: { recorderPreloadPath: "/none/preload.cjs", recorderPagePath: "/none/page.html" },
    log() {},
    showRetained(notice) { world.live.push(notice); world.write("tell", notice.title, notice.body) },
    openRoute: (route) => world.write("open", route),
    liveNotifications: world.live,
    refreshTray() {},
    coreFetch: fetch,
    broadcast: (status) => world.write("status", status),
    isQuitting: () => world.state.leaving === true,
    isCoreRunning: () => world.is("core"),
    setTrayTitle() {},
  })
  own.registerIpc()
  const hear = (channel, ...values) => world.recorder.webContents.ipc.emit(`agenthub-recorder:${channel}`, {}, ...values)
  const kinds = {
    async advance(whole, step) {
      for (let gone = 0; gone < whole; gone += step) { mock.timers.tick(step); await settle() }
    },
    answer: (path, queue) => { queues[path] = structuredClone(queue) },
    set: (name, value) => { world.state[name] = value },
    language: (name) => setActiveLanguage(name),
    start: () => own.start(),
    leave: () => void own.stopForQuit(),
    wake: (asks) => own.onWake(asks),
    tray: (action) => own.handleTrayAction(action),
    ipc: (name, ...values) => {
      const answered = (value) => world.write("answered", name, value)
      void Promise.resolve(world.handlers[IPC[name]]({}, ...values)).then((value) => answered(value ?? null), () => answered("error"))
    },
    began: (track, at) => hear("track-started", track, START + at),
    failed: (track, message) => hear("track-failed", track, message),
    audio: (track, text) => hear("chunk", track, new TextEncoder().encode(text)),
    levels: (levels) => hear("levels", levels),
    unreadable: () => hear("visual-failed"),
    question: (choice) => world.question.webContents.ipc.emit("agenthub:calendar-end-choice", {}, choice),
    broken: () => world.question.webContents.emit("render-process-gone", {}, {}),
    click: () => world.live.findLast((notice) => !notice.closed).emit("click"),
    source: (at) => world.menu[at].click(),
    files: () => world.write("files", files(recordings)),
    write(path, text) { mkdirSync(dirname(join(folder, path)), { recursive: true }); writeFileSync(join(folder, path), text) },
    add: (path, text) => appendFileSync(join(folder, path), text),
    remove: (path) => rmSync(join(folder, path), { recursive: true, force: true }),
    touch: (path, at) => utimesSync(join(folder, path), (START + at) / 1000, (START + at) / 1000),
    async pause(generation, change = {}) {
      const path = join(memory, "backups", `.capture-${generation}.lock`)
      mkdirSync(dirname(path), { recursive: true })
      held[generation] = await locks.acquireFileLock(path)
      const identity = locks.lockFileIdentity(path), owner = locks.lockOwner(path)
      const marker = { pid: 1, generation, at: "x", lock: identity.path, lock_identity: identity, owner, ...change }
      mkdirSync(recordings, { recursive: true })
      writeFileSync(join(recordings, `.backup-pause-${generation}`), JSON.stringify(marker))
    },
    unpause: async (generation) => { await held[generation](); delete held[generation] },
    async abandon(generation) {
      const backups = join(memory, "backups"), lock = join(backups, `.capture-${generation}.lock`)
      linkSync(lock, join(backups, "kept"))
      await kinds.unpause(generation)
      renameSync(join(backups, "kept"), lock)
    },
    wait: (ms) => new Promise((resolve) => timeout(resolve, ms)),
  }
  /** Where the recording of now is written. */
  const current = () => {
    const names = existsSync(recordings) ? readdirSync(recordings).filter((name) => /^[0-9a-f-]{36}$/.test(name) && lstatSync(join(recordings, name)).isDirectory()) : []
    return names.find((name) => tolerant(readFileSync(join(recordings, name, "meta.json"), "utf8"))?.ended_at === null)
  }
  let tray
  for (const [name, ...values] of steps) {
    if (values.some((value) => typeof value === "string" && value.includes("@id"))) world.id = current()
    await kinds[name](...values.map((value) => (typeof value === "string" ? value.replace("@id", world.id) : value)))
    await settle()
    const now = JSON.stringify(own.trayState)
    if (now !== tray) world.write("tray", own.trayState)
    tray = now
  }
  for (const release of Object.values(held)) await release()
  mock.timers.reset()
  if (platform) Object.defineProperty(process, "platform", real)
  return trace
}

const answers = []
for (const scenario of JSON.parse(readFileSync(0, "utf8"))) answers.push(await run(scenario))
process.stdout.write(JSON.stringify(answers), () => process.exit())
