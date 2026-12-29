// One OAuth step of 1.0.1: its file provider driven by the SDK flow.
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const root = process.env.REPOSITORY
const load = (path) => import(pathToFileURL(join(root, path)))
const { OAuthStore, FileOAuthProvider } = await load("packages/gateway/dist/oauth.js")
const { auth } = await load("node_modules/@modelcontextprotocol/sdk/dist/esm/client/auth.js")

const { dir, serverUrl, redirectUrl, interactive, code, headers } = JSON.parse(process.argv[2])
const provider = new FileOAuthProvider({ store: new OAuthStore(dir), serverId: "server-1", serverUrl, redirectUrl, interactive })
const fetchFn = (url, init) => fetch(url, { ...init, headers: { ...headers, ...Object.fromEntries(new Headers(init?.headers)) } })
let result
try {
  const outcome = await auth(provider, { serverUrl, authorizationCode: code, fetchFn })
  result = { outcome, url: provider.authorizationUrl?.toString() ?? null }
} catch (error) {
  result = { outcome: error.name, url: null }
}
process.stdout.write(JSON.stringify(result))
