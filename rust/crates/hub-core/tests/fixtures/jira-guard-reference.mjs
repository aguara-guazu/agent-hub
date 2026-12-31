// Answers the cases of argv[2] with the Jira guard of 1.0.3, over tools that say what each case tells.
import { readFileSync } from "node:fs"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/core/dist/${path}`).href)
const { createJiraGuard } = await load("effects/jira-guard.js")
const { EffectToolDenied } = await load("effects/tools.js")

const answers = []
for (const { server, key, tools: said } of JSON.parse(readFileSync(process.argv[2], "utf8"))) {
  const calls = []
  const tools = {
    server_id: "jira",
    enabled: (name) => said[name] !== "denied",
    call: async (name, args) => {
      calls.push([name, args])
      const answer = said[name]
      if (answer === "denied") throw new EffectToolDenied(name, "tool_off")
      if (answer === "failed") throw new Error("failed")
      return { content: answer.text === undefined ? [] : [{ type: "text", text: answer.text }], is_error: !!answer.error, structured_content: answer.content }
    },
  }
  const guard = createJiraGuard({ serverId: () => (server ? "jira" : undefined), tools: () => tools })
  const owner = await guard.ownerAccountId()
  const assignee = await guard.assigneeOf(key)
  answers.push({ owner, assignee: [assignee.account_id, assignee.verified], calls })
}
process.stdout.write(JSON.stringify(answers))
