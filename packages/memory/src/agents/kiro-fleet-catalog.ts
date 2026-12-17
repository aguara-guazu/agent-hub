import type { CliModel, CliStatus } from "../cli-extraction.js"
import { MemoryError } from "../contracts.js"
import { KIRO_V3_ACP_ARGS, kiroV3ConfigUpdate, kiroV3Models } from "../kiro-v3.js"

type EventHandler = (packet: Record<string, any>, send: (value: unknown) => void, done: () => void) => void
type Query = (executable: string, args: string[], input: string | undefined, onEvent?: (cwd: string) => EventHandler) => Promise<string>

const freshMs = 60_000
const refreshBackoffMs = 15_000
const messages = {
  kiro_auth_required: "Iniciá sesión en Kiro CLI para consultar los modelos de la cuenta.",
  kiro_v3_unsupported: "La versión instalada de Kiro CLI no admite el protocolo del motor v3. Actualizá la CLI.",
  kiro_catalog_unavailable: "Kiro CLI no pudo consultar los modelos del motor v3 en este momento. Volvé a intentar.",
}

export function kiroFleetDiscoveryError(code: unknown, message: string): MemoryError {
  if (code === -32000 || /not (?:logged|signed) in|(?:log|sign)[ -]?in required|authentication (?:failed|required)|(?:expired|invalid) (?:session|token)|(?:token|session) (?:has )?expired|no (?:valid )?credentials|\bunauthorized\b/i.test(message)) {
    return new MemoryError(409, messages.kiro_auth_required, false, "kiro_auth_required")
  }
  if (code === -32601 || /(?:unexpected|unknown|unrecognized|unsupported) (?:argument|option|subcommand)[^\n]*(?:--agent-engine|\bacp\b)|invalid value[^\n]*['"]v3['"][^\n]*--agent-engine/i.test(message)) {
    return new MemoryError(409, messages.kiro_v3_unsupported, false, "kiro_v3_unsupported")
  }
  return new MemoryError(503, messages.kiro_catalog_unavailable, true, "kiro_catalog_unavailable")
}

export class KiroFleetCatalog {
  private executable: string | undefined
  private current: CliStatus | undefined
  private pending: Promise<CliStatus> | undefined
  private retryAfter = 0

  constructor(
    private readonly query: Query,
    private readonly parseList: (output: string) => CliModel[],
    private readonly validModel: (id: string) => boolean,
  ) {}

  status(executable: string | undefined): Promise<CliStatus> {
    if (executable !== this.executable) {
      this.executable = executable
      this.current = undefined
      this.pending = undefined
      this.retryAfter = 0
    }
    if (!executable) return Promise.resolve(this.result(false, [], "Instalá Kiro CLI e iniciá sesión desde su terminal."))
    const now = Date.now()
    if (this.current && (now < this.retryAfter || now - Date.parse(this.current.checked_at) < freshMs)) return Promise.resolve(this.current)
    if (this.pending) return this.pending

    const previous = this.current
    const request = this.discover(executable).then(status => {
      if (this.pending === request) this.current = status
      return status
    }, (error: unknown) => {
      const failure = error instanceof MemoryError && error.code && Object.hasOwn(messages, error.code) ? error : kiroFleetDiscoveryError(undefined, "")
      if (failure.transient && previous) {
        const stale = { ...previous, detail: `Kiro CLI no pudo actualizar el catálogo. Se muestran los últimos modelos que informó (consulta: ${previous.checked_at}).` }
        if (this.pending === request) {
          this.current = stale
          this.retryAfter = Date.now() + refreshBackoffMs
        }
        return stale
      }
      if (this.pending === request) this.current = undefined
      return this.result(true, [], failure.message)
    }).finally(() => {
      if (this.pending === request) this.pending = undefined
    })
    this.pending = request
    return request
  }

  private result(installed: boolean, models: CliModel[], detail: string): CliStatus {
    return { installed, models, checked_at: new Date().toISOString(), source: "native", detail }
  }

  private async discover(executable: string): Promise<CliStatus> {
    try {
      return this.result(true, await this.acpModels(executable), "La lista proviene de la sesión ACP del motor v3 de Kiro CLI.")
    } catch (error) {
      if (error instanceof MemoryError && (error.code === "kiro_auth_required" || error.code === "kiro_v3_unsupported")) throw error
    }
    try {
      const output = await this.query(executable, ["chat", "--agent-engine", "v3", "--list-models", "--format", "json"], "")
      const models = this.validModels(this.parseList(output))
      if (models.length) return this.result(true, models, "La lista proviene de la consulta de modelos del motor v3 de Kiro CLI.")
    } catch (error) {
      if (error instanceof MemoryError && error.code === "kiro_auth_required") throw error
    }
    return this.result(true, await this.acpModels(executable), "La lista proviene de la sesión ACP del motor v3 de Kiro CLI.")
  }

  private validModels(models: CliModel[]): CliModel[] {
    return [...new Map(models.filter(model => typeof model.id === "string" && this.validModel(model.id)).map(model => [model.id, model])).values()]
  }

  private async acpModels(executable: string): Promise<CliModel[]> {
    let models: CliModel[] = []
    await this.query(executable, [...KIRO_V3_ACP_ARGS], undefined, cwd => {
      let sessionId: string | undefined
      const earlyModels = new Map<string, CliModel[]>()
      return (packet, send, done) => {
        if (models.length) return
        if (packet.id === 0 && !packet.method) {
          if (packet.error || packet.result?.protocolVersion !== 1) {
            const code = packet.error?.code
            throw kiroFleetDiscoveryError(code === undefined || code === -32602 ? -32601 : code, String(packet.error?.message ?? ""))
          }
          send({ jsonrpc: "2.0", id: 1, method: "session/new", params: { cwd, mcpServers: [] } })
          return
        }
        if (packet.id === 1 && !packet.method) {
          if (packet.error) throw kiroFleetDiscoveryError(packet.error.code, String(packet.error.message ?? ""))
          sessionId = packet.result?.sessionId
          if (typeof sessionId !== "string" || !sessionId) throw kiroFleetDiscoveryError(undefined, "")
          models = earlyModels.get(sessionId) ?? this.validModels(kiroV3Models(packet.result.configOptions))
          earlyModels.clear()
        } else {
          const update = kiroV3ConfigUpdate(packet)
          if (!update || (sessionId && update.sessionId !== sessionId)) return
          const reported = this.validModels(kiroV3Models(update.configOptions))
          if (!sessionId) {
            if (reported.length) earlyModels.set(update.sessionId, reported)
            return
          }
          models = reported
        }
        if (models.length) done()
      }
    })
    if (!models.length) throw kiroFleetDiscoveryError(undefined, "")
    return models
  }
}
