import { useEffect, useRef, useState } from "react"
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query"
import { Avatar, Button, Chip, Row, useToast } from "../../components/ui"
import { useT } from "../../i18n"
import { api } from "../../lib/api"
import { useModules } from "../state"

export interface ClaudeSessionView {
  state: "ok" | "required" | "waiting_browser" | "cancelled" | "expired" | "failed"
  episode?: string
  since?: string
  agents: { member_id: string; team_id: string; name: string }[]
  processing?: boolean
  assistant?: boolean
}

const KEY = ["memory", "claude-session"] as const
const PATH = "/memory/teams/claude-session"

/** Login of the Claude Code profile used by the fleet. Refreshed by the revision channel, never by a timer. */
export function useClaudeSession(): ClaudeSessionView | undefined {
  const enabled = useModules().data?.agents !== false
  const query = useQuery({ queryKey: KEY, queryFn: () => api.get<ClaudeSessionView>(`${PATH}?check=1`), enabled, retry: false })
  return enabled ? query.data : undefined
}

/** Announces the end of an expiry episode. Mounted once, by the pending inbox. */
export function useClaudeSessionRenewed(session: ClaudeSessionView | undefined) {
  const { t } = useT("home")
  const toast = useToast()
  const previous = useRef<ClaudeSessionView["state"] | undefined>(undefined)
  useEffect(() => {
    if (!session) return
    if (previous.current && previous.current !== "ok" && session.state === "ok") toast.success(t("claudeSession.renewed"))
    previous.current = session.state
  }, [session, t, toast])
}

function useSessionAction(action: "login" | "cancel" | "code") {
  const cache = useQueryClient()
  const toast = useToast()
  const { t } = useT("home")
  return useMutation({
    mutationFn: (body: { code?: string }) => api.post<ClaudeSessionView>(`${PATH}/${action}`, body),
    onSettled: () => void cache.invalidateQueries({ queryKey: KEY }),
    onError: error => toast.error(t("claudeSession.actionFailed"), error instanceof Error ? error.message : undefined),
  })
}

export function ClaudeSessionButton({ session, primary }: { session: ClaudeSessionView; primary?: boolean }) {
  const { t } = useT("home")
  const login = useSessionAction("login")
  const cancel = useSessionAction("cancel")
  return session.state === "waiting_browser"
    ? <Button small disabled={cancel.isPending} onClick={() => cancel.mutate({})}>{t("claudeSession.cancel")}</Button>
    : <Button small variant={primary ? "primary" : undefined} disabled={login.isPending} onClick={() => login.mutate({})}>{t("claudeSession.signIn")}</Button>
}

/** State line of the episode, with the code field the CLI may ask for while the browser is open. */
export function ClaudeSessionStatus({ session }: { session: ClaudeSessionView }) {
  const { t } = useT("home")
  const [code, setCode] = useState("")
  const send = useSessionAction("code")
  if (session.state === "ok") return null
  const names = [...new Set(session.agents.map(agent => agent.name))].join(", ")
  if (session.state !== "waiting_browser") {
    const others = names ? t(session.processing ? "claudeSession.stoppedBoth" : "claudeSession.stopped", { agents: names })
      : session.processing ? t("claudeSession.stoppedMemory") : ""
    const stopped = !session.assistant ? others
      : others ? `${others} ${t("claudeSession.alsoAssistant")}` : t("claudeSession.stoppedAssistant")
    return <span>{session.state === "required" ? stopped : `${t(`claudeSession.${session.state}`)} ${stopped}`}</span>
  }
  return (
    <form style={{ display: "flex", flexDirection: "column", gap: "var(--sp-2)" }}
      onSubmit={event => { event.preventDefault(); if (code.trim()) send.mutate({ code: code.trim() }, { onSuccess: () => setCode("") }) }}>
      <span>{t("claudeSession.waiting")}</span>
      <label className="label" htmlFor="claude-login-code">{t("claudeSession.codeLabel")}</label>
      <div style={{ display: "flex", gap: "var(--sp-2)" }}>
        <input id="claude-login-code" className="input" autoComplete="off" spellCheck={false} value={code} onChange={event => setCode(event.target.value)} />
        <Button small type="submit" disabled={!code.trim() || send.isPending}>{t("claudeSession.send")}</Button>
      </div>
    </form>
  )
}

export function ClaudeSessionPendingRow({ session }: { session: ClaudeSessionView }) {
  const { t } = useT("home")
  const { t: ts } = useT("status")
  return (
    <>
      <Row
        lead={<Avatar name="Claude Code" small />}
        title={t("claudeSession.title")}
        meta={<Chip tone="warn">{ts("chip.sessionExpired")}</Chip>}
        action={<ClaudeSessionButton session={session} />}
      />
      <div className="xs t2" style={{ padding: "0 var(--sp-4) var(--sp-3)" }}><ClaudeSessionStatus session={session} /></div>
    </>
  )
}
