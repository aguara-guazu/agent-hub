#!/usr/bin/env node
// Stands for `claude`: records what it was asked and answers with answer.json.
const { readFileSync, writeFileSync } = require("node:fs")
const { join } = require("node:path")

const args = process.argv.slice(3)
let prompt = ""
process.stdin.on("data", (piece) => { prompt += piece })
process.stdin.on("end", () => {
  const at = args.indexOf("--json-schema")
  writeFileSync(join(__dirname, "record.json"), JSON.stringify({ prompt, schema: at < 0 ? null : args[at + 1] }))
  const answer = JSON.parse(readFileSync(join(__dirname, "answer.json"), "utf8"))
  console.log(JSON.stringify({ type: "result", subtype: "success", session_id: "s1", structured_output: answer, usage: { input_tokens: 3, output_tokens: 4 } }))
})
