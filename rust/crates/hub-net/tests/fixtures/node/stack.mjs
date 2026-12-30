import { randomUUID } from 'node:crypto'
import { EventEmitter } from 'node:events'
import { mkdtempSync } from 'node:fs'
import path from 'node:path'
import readline from 'node:readline'
import { MemoryStore, SharedNetwork, SharedPublications, createInterhubServices, openMemoryDatabase, publicIdentity } from '../real-stack.mjs'

const [bootstrapPort, directory] = process.argv.slice(2)
if (!bootstrapPort || !directory) throw new Error('usage: stack <bootstrap-port> <directory>')

const print = value => process.stdout.write(`${JSON.stringify(value)}\n`)
const open = async () => {
  const db = await openMemoryDatabase(':memory:')
  const store = new MemoryStore(db, mkdtempSync(path.join(directory, 'hub-')))
  return { db, store, sharing: new SharedPublications(store) }
}
const { db, store, sharing } = await open()
const settings = { bootstrap: [`127.0.0.1:${bootstrapPort}`], bind_host: '127.0.0.1' }
await db.query("INSERT INTO settings(key,value) VALUES('sharing-network',$1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [JSON.stringify(settings)])
let enabled = true
const network = new SharedNetwork(sharing, () => enabled)
const services = createInterhubServices(store, { network, events: new EventEmitter(), enabled: () => enabled })
await services.ready

const caller = { id: randomUUID(), channel_id: randomUUID(), label: 'Node leader', nickname: null }
await db.query("INSERT INTO chat_channels(id,scope_key,path,name,kind,activated_at) VALUES($1,$2,'','local','project',now())", [caller.channel_id, `local:${caller.channel_id}`])
await db.query("INSERT INTO chat_sessions(id,agent_id,key_hash,label,cli_kind,channel_id,state,event_at) VALUES($1,$1,$1,$2,'claude_code',$3,'idle',now())", [caller.id, caller.label, caller.channel_id])
await db.query('UPDATE chat_channels SET leader_id=$2 WHERE id=$1', [caller.channel_id, caller.id])
await network.start()
print({ event: 'ready' })

const member = 'WHERE channel_id=$1 AND hub_id=$2'
const commands = {
  identity: async () => ({ identity: publicIdentity(await sharing.identity()) }),
  share: async ({ title }) => {
    const project = await store.create({ kind: 'project', title })
    await sharing.create(project.id)
    return { project_id: project.id }
  },
  create_channel: async ({ project_id: projectId }) => await services.createChannel(caller, { name: 'canal', projectId }),
  folder: async () => { await db.query('UPDATE chat_sessions SET native_cwd=$2 WHERE id=$1', [caller.id, mkdtempSync(path.join(directory, 'work-'))]) },
  join: async ({ code }) => await services.joinChannel(caller, code),
  tick: async () => { await network.running; await network.tick(); await network.running },
  member: async ({ channel_id: channel, hub_id: hub }) => ({ row: (await db.query(`SELECT project_offer_status AS status,project_offer_attempts AS attempts,project_offer_at AS at,project_offer_next_at AS next_at,join_protocol_version AS protocol,removed_at FROM interhub_members ${member}`, [channel, hub]))[0] ?? null }),
  due: async ({ channel_id: channel, hub_id: hub }) => { await db.query(`UPDATE interhub_members SET project_offer_next_at='2000-01-01T00:00:00.000Z' ${member}`, [channel, hub]) },
  forget_offer: async ({ channel_id: channel, hub_id: hub }) => { await db.query(`UPDATE interhub_members SET project_offer_status=NULL,project_offer_next_at=NULL ${member}`, [channel, hub]) },
  remove: async ({ channel_id: channel, hub_id: hub }) => { await db.query(`UPDATE interhub_members SET removed_at=now() ${member}`, [channel, hub]) },
  restore: async ({ channel_id: channel, hub_id: hub }) => { await db.query(`UPDATE interhub_members SET removed_at=NULL ${member}`, [channel, hub]) },
  make_packet: async ({ members }) => {
    const authority = await open()
    const project = await authority.store.create({ kind: 'project', title: 'Proyecto ofrecido' })
    await authority.sharing.create(project.id)
    for (const item of members) await authority.sharing.changeMember(project.id, item.identity, item.role, false)
    const packet = await authority.sharing.invitation(project.id)
    await authority.db.close()
    return { project_id: project.id, packet }
  },
  project: async ({ project_id: projectId }) => ({ present: (await db.query('SELECT 1 FROM shared_projects WHERE id=$1', [projectId])).length === 1 }),
  peers: async () => ({ count: network.peers().length }),
  log: async ({ channel_id: channel }) => ({ rows: await db.query('SELECT id,origin_hub_id FROM interhub_events WHERE channel_id=$1 ORDER BY seq', [channel]) }),
  reset_cursors: async () => { services.reconcileTransport() },
  reconcile: async () => ({ online: await network.reconcile() }),
  forget: async ({ ids }) => { for (const id of ids) await db.query('DELETE FROM interhub_events WHERE id=$1', [id]) },
  sharing: async ({ on }) => {
    enabled = on
    if (on) await network.configure(settings)
    else await network.stop()
  },
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity })
rl.on('line', line => { void run(line) })
async function run (line) {
  const request = JSON.parse(line)
  try {
    const result = await commands[request.cmd](request)
    print({ id: request.id, ok: true, ...result })
  } catch (error) {
    print({ id: request.id, ok: false, error: error instanceof Error ? error.message : String(error) })
  }
}
rl.on('close', () => { void network.stop().finally(() => process.exit(0)) })
