// `setup <folder> <cases>` builds the repositories of every case; `run` also runs them with the
// executor and the push adapter of 1.0.3.
import { execFileSync } from "node:child_process"
import { chmodSync, mkdirSync, readFileSync, symlinkSync, writeFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const [, , mode, root, file] = process.argv
const cases = JSON.parse(readFileSync(file, "utf8"))
const fixed = { GIT_AUTHOR_NAME: "Ana", GIT_AUTHOR_EMAIL: "ana@example.invalid", GIT_COMMITTER_NAME: "Ana", GIT_COMMITTER_EMAIL: "ana@example.invalid", GIT_AUTHOR_DATE: "2026-12-01T00:00:00Z", GIT_COMMITTER_DATE: "2026-12-01T00:00:00Z" }
const git = (cwd, ...args) => execFileSync("git", ["-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main", ...args], { cwd, env: { ...process.env, ...fixed }, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim()

const build = (one, directory) => {
  const repo = join(directory, "repo"), remote = join(directory, "remote.git")
  mkdirSync(repo, { recursive: true })
  git(directory, "init", "-q", "--bare", remote)
  git(directory, "init", "-q", repo)
  const commit = (content) => { writeFileSync(join(repo, "a.txt"), content); git(repo, "add", "a.txt"); git(repo, "commit", "-q", "-m", content); return git(repo, "rev-parse", "HEAD") }
  const base = commit("base")
  git(repo, "remote", "add", "origin", remote)
  git(repo, "push", "-q", "origin", `${base}:refs/heads/main`)
  git(repo, "checkout", "-q", "--orphan", "aparte")
  const other = commit("other")
  git(repo, "push", "-q", "origin", `${other}:refs/heads/aparte`)
  git(repo, "checkout", "-q", "-B", "feat/x", base)
  const head = commit("head")
  const names = { "@repo": repo, "@remote": remote, "@link": join(directory, "link"), "@head": head, "@base": base, "@other": other }
  const fill = (value) => value.replace(/@(repo|remote|link|head|base|other)/g, (name) => names[name])
  for (const [kind, ...args] of one.setup) {
    if (kind === "repo") git(repo, ...args.map(fill))
    else if (kind === "remote") git(remote, ...args.map(fill))
    else if (kind === "mkdir") mkdirSync(join(repo, args[0]))
    else if (kind === "link") symlinkSync(repo, names["@link"])
    else if (kind === "refuse") { const hook = join(remote, "hooks", "pre-receive"); writeFileSync(hook, "#!/bin/sh\nexit 1\n"); chmodSync(hook, 0o755) }
  }
  writeFileSync(join(directory, "names.json"), JSON.stringify(names))
  return { names, fill }
}

const built = cases.map((one, index) => build(one, join(root, String(index))))
if (mode === "setup") process.stdout.write("[]")

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/${path}`).href)
const { DecisionStore } = await load("memory/dist/decisions/store.js")
const { DecisionService } = await load("memory/dist/decisions/service.js")
const { CoreActionExecutor } = await load("core/dist/effects/executor.js")
const { createGitPushAdapter } = await load("core/dist/effects/git-push-adapter.js")
const { defaultGitRunner } = await load("core/dist/effects/git-push.js")

const answers = []
for (const [index, one] of (mode === "run" ? cases : []).entries()) {
  const directory = join(root, String(index))
  const { names, fill } = built[index]
  const open = () => new DecisionStore(join(directory, "decisions.sqlite"), { key: Buffer.alloc(32, 7), exclusions: { add: async () => {} } })
  let store = open()
  const calls = []
  const seenCommands = {}
  let cut = () => {}
  let revoked = false
  const move = () => git(names["@remote"], "update-ref", "refs/heads/feat/x", names["@other"])
  const runner = async (args, options) => {
    const command = args.includes("push") ? "push" : args[0]
    seenCommands[command] = (seenCommands[command] ?? 0) + 1
    const environment = Object.entries(options.env).filter(([name, value]) => value !== undefined && /^(GIT|AGENTHUB_PUSH)_/.test(name)).sort()
    calls.push([args, options.cwd, environment.map(([name, value]) => [name, name === "AGENTHUB_PUSH_SENTINEL" || name === "AGENTHUB_PUSH_NONCE" ? "<own>" : value])])
    const fault = one.faults.find((fault) => fault.command === command && (fault.nth ?? 1) === seenCommands[command])
    const real = () => defaultGitRunner(args, options)
    const hang = () => { cut(); return new Promise(() => {}) }
    if (!fault) return real()
    if (fault.action === "fail") return { code: 128, completed: true, stdout: "", stderr: "" }
    if (fault.action === "unfinished") return { code: null, completed: false, stdout: "", stderr: "" }
    if (fault.action === "torn") return { code: null, completed: false, stdout: "!\tx:y\t[rejected] (x)\n", stderr: "" }
    if (fault.action === "lost") { await real(); return { code: null, completed: false, stdout: "", stderr: "" } }
    if (fault.action === "silent") return { code: 0, completed: true, stdout: "", stderr: "" }
    if (fault.action === "move") { move(); return real() }
    if (fault.action === "cut after") await real()
    return hang()
  }
  const policies = async () => {
    if (one.policyFails) throw new Error("unreadable")
    if (revoked || !one.policy) return null
    return { project_id: "p", repo_id: "r1", repo_path: fill(one.repoPath ?? "@repo"), policy: { ...one.policy, canonical_remote_url: fill(one.policy.canonical_remote_url) } }
  }
  const executor = () => new CoreActionExecutor({
    decisions: new DecisionService(store, async () => "live"),
    adapters: [createGitPushAdapter({ policy: policies, git: runner, allowLocalRemote: true })],
    automationsEnabled: () => true,
    tools: { candidates: () => [], forServer: (server) => ({ server_id: server }) },
  })
  const effect = Object.fromEntries(Object.entries(one.effect).map(([key, value]) => [key, typeof value === "string" ? fill(value) : value]))
  const prepared = store.prepareDecision({ run_id: "r", artifact_id: "a", owner_id: "owner", project_ids: ["p"], expires_at: "2099-01-01T00:00:00.000Z",
    items: [{ ordinal: 1, kind: "git_push", project_id: "p", summary: "algo", exact_effect: effect }] })
  store.consumeOwner({ request_id: prepared.request_id, approve: true, ordinals: [1], digest: store.publicRequest(prepared.request_id).canonical_digest })
  const id = store.pendingIntents()[0].intent_id
  const seen = () => { const now = store.intent(id); return [now.state, now.error_code, now.remote_ref, now.result_digest] }
  const plain = (receipt) => [receipt.state, receipt.error_code ?? null, receipt.remote_ref ?? null]
  const execute = async () => {
    const reached = new Promise((resolve) => { cut = () => resolve("cut") })
    const outcome = await Promise.race([executor().executeApprovedAction({ intent_id: id, expected_generation: store.intent(id).generation }), reached])
    return outcome === "cut" ? "cut" : plain(outcome)
  }
  const told = [["execute", await execute(), seen()]]
  for (const step of one.then) {
    if (step === "execute") told.push([step, await execute(), seen()])
    else if (step === "reconcile") told.push([step, plain(await executor().reconcile(id)), seen()])
    else if (step === "revoke") { revoked = true; told.push([step, null, seen()]) }
    else { store.close(); store = open(); store.recover(); told.push([step, null, seen()]) }
  }
  told.push(["calls", calls])
  told.push(["remote", git(names["@remote"], "for-each-ref", "--format=%(refname) %(objectname)")])
  store.close()
  answers.push(told)
}
if (mode === "run") process.stdout.write(JSON.stringify(answers))
