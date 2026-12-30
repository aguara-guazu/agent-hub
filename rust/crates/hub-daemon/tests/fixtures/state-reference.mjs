// `write <dir>`: a state directory filled by the daemon of 1.0.2. Both `write` and `load` print
// what 1.0.2 reads from the directory.
import { pathToFileURL } from "node:url"

const { DaemonState } = await import(pathToFileURL(`${process.env.REPOSITORY}/packages/daemon/dist/state.js`).href)
const [mode, root] = process.argv.slice(2)
const state = new DaemonState(root)

if (mode === "write") {
  state.saveCredentials({ controlPlaneUrl: "http://h", machineId: "m", userEmail: "synthetic@example.invalid", token: "secret" })
  state.saveSnapshot({ agent_instance_id: "agent/1", snapshot_hash: "h1", n: 1.5, text: "á\u2028\"" })
  state.saveAgents([{ id: "a", cli_kind: "kiro", "10": true, "2": [] }])
  state.recordManaged({ agentId: "a", cliKind: "kiro", home: "/h", written: ["x"], removed: [], drift: ["z"] })
  state.portFor("a", 100)
  state.gatewayToken("a")
  state.hubSecret()
}

process.stdout.write(JSON.stringify({
  credentials: state.loadCredentials(),
  snapshot: state.loadSnapshot("agent/1"),
  hash: state.knownHash("agent/1"),
  ids: state.snapshotAgentIds(),
  agents: state.loadAgents(),
  managed: state.loadManaged(),
  ports: state.ports(),
  token: state.gatewayToken("a"),
  secret: state.hubSecret(),
  prepared: state.hubPrepared(),
}))
