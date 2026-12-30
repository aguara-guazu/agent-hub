import readline from 'node:readline'
import { invitationSchema, policySchema } from '../real-schema.mjs'

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity })
rl.on('line', line => {
  try {
    const request = JSON.parse(line)
    const schema = request?.schema === 'invitation' ? invitationSchema : policySchema
    const value = request?.schema ? request.value : request
    process.stdout.write(`${JSON.stringify({ ok: schema.safeParse(value).success })}\n`)
  } catch { process.stdout.write(`${JSON.stringify({ ok: false })}\n`) }
})
