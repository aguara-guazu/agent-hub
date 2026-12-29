import assert from "node:assert/strict"
import { mkdtemp, rm } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { allModulesOff, parseArguments, moduleTransitions } from "./runner.mjs"

const directory = await mkdtemp(join(tmpdir(), "agenthub-parity-test-"))
try {
  const parsed = parseArguments(["--left-command", "node left.mjs", "--right-command", "node right.mjs", "--data-dir", directory])
  assert.equal(parsed.dataDirectory, directory)
  assert.equal(parsed.left.command, "node left.mjs")
  assert.equal(parsed.right.command, "node right.mjs")
  assert.deepEqual(moduleTransitions("memory"), [
    { id: "memory", enabled: true },
    { id: "memory", enabled: false },
    { id: "memory", enabled: true },
  ])
  assert.deepEqual(allModulesOff(["memory", "skills"]), [
    { id: "memory", enabled: false },
    { id: "skills", enabled: false },
  ])
  assert.throws(() => parseArguments([]), /--left-command/)
} finally {
  await rm(directory, { recursive: true, force: true })
}

console.log("parity runner unit test passed")
