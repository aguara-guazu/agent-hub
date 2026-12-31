// Runs the same steps over `window.agentHub` of 1.0.3 (desktop/dist/preload.cjs) and of bridge.js,
// each with its transport replaced, and prints what each one asked and told.
import { readFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"
import vm from "node:vm"

const repository = process.env.REPOSITORY
const { IPC } = await import(pathToFileURL(join(repository, "desktop/dist/ipc.js")).href)
const nameOf = channel => Object.keys(IPC).find(name => IPC[name] === channel)
// The channels of the recordings have names of their own in the page.
const CALLS = {
  recordingEnabled: "setRecordingEnabled", recordingStatus: "getRecordingStatus", recordingStart: "startRecording",
  recordingCalendar: "chooseRecordingCalendar", recordingStop: "stopRecording", recordingDismiss: "dismissRecordingOffer",
}

function theirs(trace, answers) {
  const handlers = new Map()
  let bridge
  const ipcRenderer = {
    invoke: async (channel, ...args) => {
      const name = CALLS[nameOf(channel)] ?? nameOf(channel)
      trace.push(["call", name, ...args])
      return answers(name)
    },
    on: (channel, handler) => handlers.set(channel, [...(handlers.get(channel) ?? []), handler]),
    removeListener: (channel, handler) => {
      const left = [...(handlers.get(channel) ?? [])]
      const at = left.lastIndexOf(handler)
      handlers.set(channel, left.filter((_, other) => other !== at))
    },
  }
  const electron = { ipcRenderer, contextBridge: { exposeInMainWorld: (name, value) => { bridge = value } } }
  const source = readFileSync(join(repository, "desktop/dist/preload.cjs"), "utf8")
  new Function("require", "process", "module", "exports", source)(() => electron, { platform: "darwin" }, { exports: {} }, {})
  return { bridge, push: (event, value) => { for (const handler of [...(handlers.get(IPC[event]) ?? [])]) handler({}, value) } }
}

function ours(trace, answers) {
  const window = {
    __TAURI_INTERNALS__: {
      invoke: async (command, { name, args }) => {
        if (command !== "bridge") throw new Error(command)
        trace.push(["call", name, ...args])
        return answers(name)
      },
    },
  }
  const context = vm.createContext({ window, navigator: {}, location: { href: "http://core/" }, URL, DOMException, reportError: () => {} })
  vm.runInContext(readFileSync(process.env.BRIDGE, "utf8").replace("__PLATFORM__", "darwin"), context)
  return { bridge: window.agentHub, push: window.__agentHubPush, window, navigator: context.navigator }
}

const settle = () => new Promise(resolve => setTimeout(resolve, 5))

async function steps(make) {
  const trace = []
  let pending = "/deliveries"
  const { bridge, push } = make(trace, name => name === "attachNavigation" ? pending : `answer of ${name}`)
  trace.push(["has", ...Object.keys(bridge).sort()], ["platform", bridge.platform])
  const values = { setAutostart: [true], setLanguage: ["en"], setAutoUpdate: [false], restartClient: ["claude_desktop"], openStoredPdf: ["id"],
    setRecordingEnabled: [true], startRecording: ["key"], chooseRecordingCalendar: ["id", null], dismissRecordingOffer: ["key"] }
  for (const name of Object.keys(bridge).sort()) {
    if (typeof bridge[name] !== "function" || name.startsWith("on")) continue
    trace.push(["answer", await bridge[name](...(values[name] ?? []))])
  }
  for (const [on, event, value] of [
    ["onCoreStateChanged", "coreStateChanged", { state: "running" }],
    ["onWindowVisibilityChanged", "windowVisibilityChanged", true],
    ["onRecordingChanged", "recordingChanged", { phase: "idle" }],
  ]) {
    const hear = who => heard => trace.push([on, who, heard])
    const same = hear("same")
    const stops = [bridge[on](hear("one")), bridge[on](same), bridge[on](same)]
    push(event, value)
    stops[1]()
    stops[1]()
    push(event, value)
    stops[0]()
    stops[2]()
    push(event, value)
  }
  // React mounts, unmounts and mounts again before the pending route arrives.
  const stop = bridge.onNavigate(route => trace.push(["gone", route]))
  stop()
  const again = bridge.onNavigate(route => trace.push(["first", route]))
  bridge.onNavigate(route => trace.push(["second", route]))
  await settle()
  push("navigate", "/home")
  again()
  push("navigate", "/schedules")
  pending = "/settings"
  bridge.onNavigate(route => trace.push(["third", route]))
  await settle()
  return trace
}

// Nobody listens when the pending route arrives: it waits for the next one.
async function late(make) {
  const trace = []
  const { bridge } = make(trace, () => "/home")
  bridge.onNavigate(route => trace.push(["gone", route]))()
  await settle()
  bridge.onNavigate(route => trace.push(["late", route]))
  await settle()
  return trace
}

// What only bridge.js has.
async function own() {
  const trace = []
  const { window, navigator, bridge } = ours(trace, name => {
    if (name === "syncNow") throw "no core"
    return name === "pickFile" ? "place" : null
  })
  const failure = await bridge.syncNow().catch(error => [error.name, error.message])
  trace.push(["failure", ...failure], ["frozen", Object.isFrozen(bridge)])
  trace.push(["opened", window.open("/x?y=1", "_blank", "noopener")])
  await navigator.clipboard.writeText("text")
  const file = await window.showSaveFilePicker({ suggestedName: "a.ahb" })
  await file.download("/api/file")
  const refused = ours([], () => null).window.showSaveFilePicker()
  trace.push(["refused", await refused.catch(error => error.name)])
  return trace
}

process.stdout.write(JSON.stringify({
  theirs: [await steps(theirs), await late(theirs)],
  ours: [await steps(ours), await late(ours)],
  own: await own(),
}))
