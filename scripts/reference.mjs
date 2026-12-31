/**
 * Leaves in `.reference` the last version written in TypeScript, built: many of the tests of `rust/` run the same
 * steps over it and over this one. The tests look for it there unless `AGENTHUB_REFERENCE` names another folder.
 */
import { execFileSync } from "node:child_process"
import { existsSync } from "node:fs"
import { dirname, join } from "node:path"
import { fileURLToPath } from "node:url"

const VERSION = "75ce9e31bb1f3e0e5695ebf96ded4753e2bde315"
const root = join(dirname(fileURLToPath(import.meta.url)), "..")
const folder = join(root, ".reference")
const windows = process.platform === "win32"
const npm = args => execFileSync(windows ? "npm.cmd" : "npm", args, { cwd: folder, stdio: "inherit", shell: windows, env: { ...process.env, ONNXRUNTIME_NODE_INSTALL: "skip" } })

if (!existsSync(folder)) execFileSync("git", ["worktree", "add", "--detach", folder, VERSION], { cwd: root, stdio: "inherit" })
npm(["ci"])
npm(["run", "build"])
