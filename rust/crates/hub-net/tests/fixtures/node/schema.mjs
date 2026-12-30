import readline from 'node:readline'
import { policySchema } from '../real-schema.mjs'

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity })
rl.on('line', line => {
  try {
    const value = JSON.parse(line)
    process.stdout.write(`${JSON.stringify({ ok: policySchema.safeParse(value).success })}\n`)
  } catch { process.stdout.write(`${JSON.stringify({ ok: false })}\n`) }
})
