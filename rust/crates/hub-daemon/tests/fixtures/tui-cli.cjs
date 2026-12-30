// A synthetic full-screen client: a composer, a spinner, a permission dialog. What it receives is
// appended to $CLI_LOG.
const { appendFileSync } = require("node:fs")

const record = (entry) => appendFileSync(process.env.CLI_LOG, `${JSON.stringify(entry)}\n`)
const paint = (body) => process.stdout.write(`\x1b[2J\x1b[H${body}`)
record({
  argv: process.argv.slice(2),
  tui: { bindings: process.env.AGENTHUB_TUI_BINDINGS, session: process.env.AGENTHUB_TUI_SESSION, agent: process.env.AGENTHUB_TUI_AGENT, key: Boolean(process.env.AGENTHUB_TUI_KEY) },
})

let line = ""
let dialog = false
const composer = () => paint(`synthetic\r\n\r\n❯ ${line}`)
const submit = () => {
  const text = line
  line = ""
  if (text.includes("quit")) process.exit(7)
  if (text.includes("dialog")) {
    dialog = true
    return paint(" Do you want to proceed?\r\n ❯ 1. Yes")
  }
  paint("✻ Working…\r\n\r\n❯ ")
  setTimeout(composer, 600)
}

process.stdin.setRawMode(true)
process.stdin.on("data", (data) => {
  const text = data.toString()
  record({ input: text })
  const typed = text.replace(/\x1b\[200~([^]*?)\x1b\[201~/g, (_, pasted) => {
    line += pasted
    composer()
    process.stdout.write("\x1b]0;PASTED\x07")
    return ""
  })
  for (const key of typed) {
    if (dialog) {
      dialog = false
      composer()
    } else if (key === "\r") submit()
    else {
      line += key
      composer()
    }
  }
})
composer()
