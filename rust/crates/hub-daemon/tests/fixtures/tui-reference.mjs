// The screen detection of 1.0.3 over the cases given on stdin: rows of text, terminal byte
// streams, turn sequences and input chunks.
import { text } from "node:stream/consumers"
import { createRequire } from "node:module"
import { pathToFileURL } from "node:url"

const dist = `${process.env.REPOSITORY}/packages/daemon/dist/`
const tui = await import(pathToFileURL(`${dist}chat-tui.js`).href)
const xterm = createRequire(`${dist}chat-tui.js`)("@xterm/headless")
const cases = JSON.parse(await text(process.stdin))

const screens = cases.screens.map(({ kind, lines, y }) => [tui.tuiScreen(kind, lines, y), tui.busyHint(lines, y)])

const painted = []
for (const { kind, cols, rows, chunks, typed } of cases.streams) {
  const term = new xterm.Terminal({ cols, rows, scrollback: 0, allowProposedApi: true })
  for (const chunk of chunks) {
    if (chunk.resize) term.resize(...chunk.resize)
    else await new Promise((done) => term.write(Buffer.from(chunk.text, "utf8"), done))
  }
  const b = term.buffer.active
  const lines = Array.from({ length: term.rows }, (_, i) => {
    const row = b.getLine(b.viewportY + i)
    return kind === "claude_code" && i === b.cursorY ? tui.withoutVirtualText(tui.undimmedRow(row), b.cursorX, typed) : (row?.translateToString(true) ?? "")
  })
  painted.push({ view: tui.tuiScreen(kind, lines, b.cursorY), busy: tui.busyHint(lines, b.cursorY), cursor: [b.cursorX, b.cursorY], lines: lines.map((line) => line.trimEnd()) })
  term.dispose()
}

const turns = cases.turns.map((steps) => {
  let turn = tui.idleTurn
  return steps.map((step) => {
    if (step.start !== undefined) turn = tui.startTurn(step.start)
    else turn = tui.advanceTurn(turn, step.empty, step.busy, step.quiet, step.now)
    return turn
  })
})

const events = cases.events.map(([ready, view, quiet, pending, reported]) => tui.stateEvent(ready, view, quiet, pending, reported))
const replies = cases.replies.map((reply) => tui.isTerminalReply(reply))
const virtual = cases.virtual.map(([row, x, typed]) => tui.withoutVirtualText(row, x, typed))
const invocations = cases.invocations.map(([kind, args]) => {
  try { return tui.tuiInvocation(kind, args) } catch (error) { return error.message }
})
process.stdout.write(JSON.stringify({ screens, painted, turns, events, replies, virtual, invocations }), () => process.exit(0))
