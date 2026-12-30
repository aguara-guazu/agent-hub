// A Hyperswarm server that accepts connections and never sends a frame.
import { createRequire } from 'node:module'

const require = createRequire(import.meta.url)
const Hyperswarm = require('hyperswarm'), DHT = require('hyperdht')
const [bootstrapPort, topic] = process.argv.slice(2)
const print = value => process.stdout.write(`${JSON.stringify({ pid: process.pid, ...value })}\n`)

const swarm = new Hyperswarm({ dht: new DHT({ host: '127.0.0.1', bootstrap: [`127.0.0.1:${bootstrapPort}`] }) })
swarm.on('connection', socket => {
  socket.on('error', () => {})
  print({ event: 'connected' })
})
await swarm.join(Buffer.from(topic, 'hex'), { server: true, client: false }).flushed()
print({ event: 'ready' })
process.stdin.resume()
process.stdin.on('end', () => process.exit(0))
