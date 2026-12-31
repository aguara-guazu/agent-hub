// Runs the parts of desktop/dist/main.js that have no windows over each scenario read from stdin.
// Their declarations are cut out of the compiled file, with electron and the core replaced.
import { existsSync, readFileSync, statSync, writeFileSync } from "node:fs"
import { mkdir, writeFile } from "node:fs/promises"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const repository = process.env.REPOSITORY
const from = (path) => import(pathToFileURL(join(repository, path)).href)

const DECLARED = [
  "readLanguagePreference", "applyLanguagePreference", "saveLanguagePreference", "openStoredPdf",
  "describePending", "fetchPendingRestarts", "pollPendingRestarts", "confirmAndRestartClient",
  "recordDesktopVisibility", "pendingClientRestart", "offeredRestarts", "restartingClient",
]

const ts = (await from("node_modules/typescript/lib/typescript.js")).default
const source = readFileSync(join(repository, "desktop/dist/main.js"), "utf8")
const file = ts.createSourceFile("main.js", source, ts.ScriptTarget.Latest, true, ts.ScriptKind.JS)
const named = (statement) => {
  if (ts.isFunctionDeclaration(statement)) return [statement.name.text]
  if (!ts.isVariableStatement(statement)) return []
  return statement.declarationList.declarations.map((one) => one.name.getText(file))
}
const cut = file.statements.filter((statement) => named(statement).some((name) => DECLARED.includes(name)))
const lacks = DECLARED.filter((name) => !cut.flatMap(named).includes(name))
if (lacks.length) throw new Error(`main.js lacks ${lacks.join(", ")}`)
const declarations = cut.map((statement) => statement.getText(file)).join("\n")

const i18n = await from("desktop/dist/i18n.js")
const clients = await from("desktop/dist/clients.js")

async function run(scenario) {
  const trace = []
  const world = {
    ...i18n, ...clients, existsSync, readFileSync, statSync, writeFileSync, mkdir, writeFile, join,
    stateDir: scenario.folder,
    languageFile: scenario.languageFile ?? "",
    desktopStarted: 1_767_182_400_123.5,
    CORE_BASE_URL: "http://core",
    coreSupervisor: { state: "running" },
    coreLog: { write: (line) => trace.push(["log", line.replace(/: [A-Z]+: .*$/s, "")]) },
    app: { getLocale: () => scenario.locale, getPath: () => scenario.folder },
    shell: { openPath: async (path) => { trace.push(["open", path]); return scenario.refuses ?? "" } },
    process: { pid: 7, argv: scenario.silent ? ["--updated"] : [], platform: scenario.platform ?? "darwin" },
    clientDeps: {
      platform: scenario.platform ?? "darwin",
      run: async (command, args) => {
        trace.push(["run", command, args])
        if (command === "pgrep") return { code: world.running ? 0 : 1, stdout: "" }
        if (command === "osascript") world.running = false
        return { code: 0, stdout: "" }
      },
      launch: () => {}, exists: () => false, sleep: async () => {}, env: {},
    },
    dialog: {
      showMessageBox: async ({ message, detail, buttons }) => {
        trace.push(["ask", message, detail, ...buttons])
        return { response: world.accepts ? 0 : 1 }
      },
    },
    Notification: Object.assign(function Notification(shown) { return { ...shown, on: () => {} } }, { isSupported: () => true }),
    showRetained: ({ title, body }) => trace.push(["offer", title, body]),
    notify: (title, body) => trace.push(["tell", title, body]),
    refreshTray: () => trace.push(["refresh"]),
    waitForSession: async () => "session",
    sessionToken: "session",
    quitting: false,
    running: false,
    fetch: async (url) => {
      const { status = 200, headers = {}, body, bytes } = world.answer
      trace.push(["call", url.replace("http://core", "")])
      return new Response(bytes ? Buffer.from(bytes, "base64") : JSON.stringify(body), { status, headers })
    },
  }
  const names = Object.keys(world).filter((name) => !["sessionToken", "quitting", "running", "accepts", "answer"].includes(name))
  const build = new Function("world", `
    const { ${names.join(", ")} } = world
    let { sessionToken, quitting } = world
    ${declarations}
    let languagePreference = readLanguagePreference()
    return {
      languagePreference: () => languagePreference, applyLanguagePreference, saveLanguagePreference,
      openStoredPdf, pollPendingRestarts, confirmAndRestartClient, recordDesktopVisibility,
    }`)
  i18n.setActiveLanguage("es")
  const main = build(world)
  for (const step of scenario.steps) {
    if (step.do === "language") {
      main.applyLanguagePreference()
      trace.push(["language", main.languagePreference(), i18n.activeLanguage()])
    } else if (step.do === "choose") {
      trace.push(["chosen", main.saveLanguagePreference(step.value), i18n.activeLanguage()])
      trace.push(["kept", existsSync(world.languageFile) ? readFileSync(world.languageFile, "utf8") : null])
    } else if (step.do === "pdf") {
      world.answer = step.answer
      const outcome = await main.openStoredPdf(step.id)
      const shown = outcome.ok ? readFileSync(outcome.detail).toString("base64") : null
      const mode = outcome.ok ? statSync(outcome.detail).mode & 0o777 : null
      trace.push(["pdf", outcome.ok, outcome.detail, shown, mode])
    } else if (step.do === "poll") {
      Object.assign(world, { answer: step.answer, running: step.running ?? false })
      await main.pollPendingRestarts()
      trace.push(["polled"])
    } else if (step.do === "confirm") {
      Object.assign(world, { accepts: step.accepts, running: step.running ?? false })
      await main.confirmAndRestartClient()
    } else {
      main.recordDesktopVisibility(step.visible)
      const told = readFileSync(join(world.stateDir, "desktop-visibility.json"), "utf8")
      trace.push(["told", told.replace(/"at":\d+/, '"at":0')])
    }
  }
  return trace
}

let text = ""
for await (const chunk of process.stdin.setEncoding("utf8")) text += chunk
const answers = []
for (const scenario of JSON.parse(text)) answers.push(await run(scenario))
process.stdout.write(JSON.stringify(answers))
