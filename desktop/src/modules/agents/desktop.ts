import { t } from "../../i18n.js"

/** System notification when the Claude Code login of the fleet expires: once per episode. */
export function claudeSessionFeed(
  coreFetch: (path: string, init?: RequestInit) => Promise<Response>,
  show: (notice: { title: string; body: string; route: string }) => boolean,
  available: () => boolean,
) {
  let timer: NodeJS.Timeout | undefined, polling: Promise<void> | undefined, notified: string | undefined
  async function read() {
    const response = await coreFetch("/api/memory/teams/claude-session")
    if (!response.ok) return
    const session = (await response.json()) as { state: string; episode?: string; agents: { name: string }[]; processing?: boolean; assistant?: boolean }
    if (session.state === "ok" || !session.episode || session.episode === notified) return
    const agents = [...new Set(session.agents.map(agent => agent.name))].join(", ")
    const others = agents ? t(session.processing ? "claudeSession.both" : "claudeSession.body", { agents })
      : session.processing ? t("claudeSession.memory") : ""
    const body = !session.assistant ? others : others ? `${others} ${t("claudeSession.alsoAssistant")}` : t("claudeSession.assistant")
    if (show({ title: t("claudeSession.title"), body, route: "/home" })) notified = session.episode
  }
  function poll() {
    if (!available()) return Promise.resolve()
    polling ??= read().catch(() => {}).finally(() => { polling = undefined })
    return polling
  }
  return {
    poll,
    start() {
      timer ??= setInterval(() => void poll(), 15_000).unref()
      void poll()
    },
    close() {
      clearInterval(timer)
      timer = undefined
    },
  }
}
