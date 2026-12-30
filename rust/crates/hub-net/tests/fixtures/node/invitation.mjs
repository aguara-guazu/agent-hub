import readline from 'node:readline'
import { decodeInvitation, encodeInvitation } from '../real-invitation.mjs'

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity })
rl.on('line', line => {
  try {
    const request = JSON.parse(line)
    const value = request.cmd === 'encode' ? encodeInvitation(request.value) : decodeInvitation(request.code)
    process.stdout.write(`${JSON.stringify({ ok: true, value })}\n`)
  } catch (error) {
    process.stdout.write(`${JSON.stringify({ ok: false, error: error instanceof Error ? error.message : String(error) })}\n`)
  }
})
