#!/usr/bin/env node
/**
 * Builds the app and its installers in `release/`, for the system where it runs.
 * Usage: node packaging/package.mjs [--dir] [--arch x64|arm64] [--skip-build]
 *   --dir         only the folder of the app, without installers
 *   --arch        another architecture of the same system
 *   --skip-build  packs what the last build left
 * AGENTHUB_UPDATE_TRUST: public trust store of the updates, embedded in every build when it is set.
 */
import { Buffer } from "node:buffer"
import { execFileSync } from "node:child_process"
import { chmodSync, copyFileSync, cpSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { dirname, join, resolve } from "node:path"
import { fileURLToPath } from "node:url"
import { parseArgs } from "node:util"
import { libraries, visualCRuntime } from "./libraries.mjs"
import { canonicalTrustStore } from "./trust-store.mjs"

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..")
const { values: options } = parseArgs({ options: { "arch": { type: "string", default: process.arch }, "dir": { type: "boolean" }, "skip-build": { type: "boolean" } } })
const { platform } = process
const { arch } = options
const windows = platform === "win32"
const mac = platform === "darwin"
const { version } = JSON.parse(readFileSync(join(root, "desktop", "package.json"), "utf8"))

const triples = {
  darwin: { arm64: "aarch64-apple-darwin" },
  linux: { arm64: "aarch64-unknown-linux-gnu", x64: "x86_64-unknown-linux-gnu" },
  win32: { arm64: "aarch64-pc-windows-msvc", x64: "x86_64-pc-windows-msvc" },
}
const triple = triples[platform]?.[arch]
if (!triple) throw new Error(`Unsupported target: ${platform} ${arch}`)

// Only another architecture has a folder of its own.
const target = arch === process.arch ? [] : [triple]
const run = (command, args, more = {}) => execFileSync(command, args, { cwd: root, stdio: "inherit", ...more })
// The tools of npm are scripts, which Windows only runs through its shell.
const npm = (args) => run(windows ? "npm.cmd" : "npm", args, { shell: windows })

function build() {
  npm(["run", "build", "-w", "@agenthub/shared"])
  npm(["run", "build", "-w", "@agenthub/frontend"])
  const packages = ["hub-app", "hub-core", "hub-daemon", "hub-desktop", "hub-models"].flatMap(name => ["-p", name])
  run("cargo", ["build", "--release", "--locked", "--bins", ...target.flatMap(name => ["--target", name]), "--features", "tauri/custom-protocol", ...packages], {
    cwd: join(root, "rust"),
    env: { ...process.env, ...(mac && { MACOSX_DEPLOYMENT_TARGET: "13.0" }) },
  })
}

/** The folder of an installed app: on macOS the bundle, elsewhere the program with `resources` next to it. */
async function assemble() {
  const output = join(root, "release", mac ? "mac-arm64" : `${windows ? "win" : "linux"}${arch === "x64" ? "" : `-${arch}`}-unpacked`)
  rmSync(output, { recursive: true, force: true })
  const app = mac ? join(output, "Agent Hub.app") : output
  const programs = mac ? join(app, "Contents", "MacOS") : app
  const resources = mac ? join(app, "Contents", "Resources") : join(app, "resources")
  const content = join(resources, "app")
  const built = join(root, "rust", "target", ...target, "release")
  const suffix = windows ? ".exe" : ""
  const program = (name, folder, as = name) => {
    mkdirSync(folder, { recursive: true })
    const path = join(folder, `${as}${suffix}`)
    copyFileSync(join(built, `${name}${suffix}`), path)
    chmodSync(path, 0o755)
  }
  program("agent-hub", programs, platform === "linux" ? "agent-hub" : "Agent Hub")
  program("agenthub-core", programs)
  program("agenthub-daemon", programs)
  program("agenthub-infer", programs)
  await libraries({ root, platform, arch, folder: join(resources, "lib") })
  if (windows) visualCRuntime({ arch, folder: programs })
  if (mac) for (const name of ["agenthub-swap", "agenthub-watchdog"]) program(name, join(resources, "bin"))

  cpSync(join(root, "frontend", "dist"), join(content, "frontend", "dist"), { recursive: true })
  const assets = join(content, "desktop", "assets")
  mkdirSync(assets, { recursive: true })
  for (const name of ["icon.icns", "icon.ico", "icon.png"]) copyFileSync(join(root, "desktop", "assets", name), join(assets, name))
  cpSync(join(root, "desktop", "assets", "licenses"), join(assets, "licenses"), { recursive: true })
  // The launchers that 1.0.x left in the configurations of the clients look for this file, and nobody runs it.
  const entry = join(content, "desktop", "dist", "entry.js")
  mkdirSync(dirname(entry), { recursive: true })
  writeFileSync(entry, "")
  const trust = canonicalTrustStore(process.env.AGENTHUB_UPDATE_TRUST)
  if (trust) writeFileSync(join(dirname(entry), "update-trust.json"), trust)
  return { app, resources }
}

function seal({ app, resources }) {
  copyFileSync(join(root, "desktop", "assets", "icon.icns"), join(resources, "icon.icns"))
  const plist = join(app, "Contents", "Info.plist")
  copyFileSync(join(root, "packaging", "macos", "Info.plist"), plist)
  for (const key of ["CFBundleShortVersionString", "CFBundleVersion"]) run("/usr/bin/plutil", ["-replace", key, "-string", version, plist])
  writeFileSync(join(app, "Contents", "PkgInfo"), "APPL????")
  // Without a Developer ID the signature is ad hoc, from the inside out: the updater checks that it is consistent.
  const sign = (path, ...more) => run("/usr/bin/codesign", ["--force", "--sign", "-", ...more, path])
  for (const name of ["agenthub-swap", "agenthub-watchdog"]) sign(join(resources, "bin", name), "--identifier", `io.craftech.agenthub.${name}`)
  for (const name of readdirSync(join(resources, "lib"), { recursive: true }).filter(name => name.endsWith(".dylib"))) sign(join(resources, "lib", name))
  for (const name of ["agenthub-core", "agenthub-daemon", "agenthub-infer"]) sign(join(app, "Contents", "MacOS", name), "--identifier", `io.craftech.agenthub.${name}`)
  sign(app)
  run("/usr/bin/codesign", ["--verify", "--deep", "--strict", app])
}

/** What the installer runs when the system has no WebView2. It has to be the one that Microsoft signs. */
async function webview({ resources }) {
  const answer = await globalThis.fetch("https://go.microsoft.com/fwlink/p/?LinkId=2124703")
  if (!answer.ok) throw new Error(`WebView2: HTTP ${answer.status}`)
  const path = join(resources, "MicrosoftEdgeWebview2Setup.exe")
  writeFileSync(path, Buffer.from(await answer.arrayBuffer()))
  const script = "$s = Get-AuthenticodeSignature -LiteralPath $env:SIGNED; if ($s.Status -ne 'Valid' -or $s.SignerCertificate.Subject -notlike '*O=Microsoft Corporation*') { exit 1 }"
  // PowerShell 7 leaves here the path of its modules, which this version cannot load.
  const env = Object.fromEntries(Object.entries(process.env).filter(([name]) => name.toUpperCase() !== "PSMODULEPATH"))
  run("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script], { env: { ...env, SIGNED: path } })
}

function installers({ app }) {
  const system = { darwin: "--mac", linux: "--linux", win32: "--win" }[platform]
  const builder = join(root, "node_modules", "electron-builder", "cli.js")
  // What NSIS unpacks with does not know the filter that 7-Zip chooses for programs of ARM64, and leaves them out in silence.
  const env = { ...process.env, ...(windows && arch === "arm64" && { ELECTRON_BUILDER_7Z_FILTER: "BCJ" }) }
  run(process.execPath, [builder, system, `--${arch}`, "--prepackaged", app, "--config", "packaging/electron-builder.yml", "--publish", "never"], { env })
}

/** What the web view plays with, that each distribution has of its own version: audio and video of what the person keeps. */
const PLAYERS = [
  "alsa", "app", "audioconvert", "audiofx", "audiomixer", "audioparsers", "audioresample", "autodetect", "coreelements",
  "deinterlace", "flac", "id3demux", "interleave", "isomp4", "libav", "matroska", "mpg123", "ogg", "opengl", "opus", "opusparse",
  "playback", "pulseaudio", "typefindfunctions", "videoconvert", "videofilter", "videoparsersbad", "videoscale", "volume",
  "vorbis", "vpx", "wavparse",
]

/**
 * A single file that takes the web view with it, since each distribution has its own. Tauri knows which parts
 * that needs; the folder inside is the usual one of Linux, with the programs in `bin` and the rest in `lib`.
 */
function appImage({ app, resources }) {
  const here = join(root, "rust", "crates", "hub-app")
  const beside = join(root, "release", "beside")
  mkdirSync(beside, { recursive: true })
  const programs = ["agenthub-core", "agenthub-daemon", "agenthub-infer"].map(name => {
    copyFileSync(join(app, name), join(beside, `${name}-${triple}`))
    return join(beside, name)
  })
  // Opened while running, so nothing says that the programs need them: the tray, and what the web view draws with.
  const opened = ["libayatana-appindicator3.so.1", "libGLESv2.so.2"]
  const libraries = execFileSync("pkg-config", ["--variable=libdir", "ayatana-appindicator3-0.1"], { encoding: "utf8" }).trim()
  const files = Object.fromEntries(opened.map(name => [`/usr/lib/${name}`, join(libraries, name)]))
  // GTK ends the app when it cannot tell the type of its own pictures, and only a desktop is sure to have this.
  files["/usr/share/mime/mime.cache"] = "/usr/share/mime/mime.cache"
  const players = join(beside, "players")
  mkdirSync(players, { recursive: true })
  for (const name of PLAYERS) copyFileSync(join(libraries, "gstreamer-1.0", `libgst${name}.so`), join(players, `libgst${name}.so`))
  const config = {
    bundle: {
      active: true,
      category: "DeveloperTool",
      externalBin: programs,
      resources: { [`${resources}/app/`]: "app/", [`${resources}/lib/`]: "lib/" },
      linux: { appimage: { bundleMediaFramework: true, files } },
    },
  }
  const cli = join(root, "node_modules", "@tauri-apps", "cli", "tauri.js")
  const common = ["bundle", "--ci", "--bundles", "appimage", "--config", JSON.stringify(config)]
  run(process.execPath, [cli, ...common, ...target.flatMap(name => ["--target", name])], { cwd: here, env: { ...process.env, GSTREAMER_PLUGINS_DIR: players } })
  const made = join(root, "rust", "target", ...target, "release", "bundle", "appimage")
  const [image] = readdirSync(made).filter(name => name.endsWith(".AppImage"))
  copyFileSync(join(made, image), join(root, "release", `AgentHub-${arch === "x64" ? "x86_64" : arch}.AppImage`))
  rmSync(beside, { recursive: true })
}

if (!options["skip-build"]) build()
const made = await assemble()
if (mac) seal(made)
if (windows) await webview(made)
if (!options.dir) {
  installers(made)
  if (platform === "linux") appImage(made)
}
console.log(made.app)
