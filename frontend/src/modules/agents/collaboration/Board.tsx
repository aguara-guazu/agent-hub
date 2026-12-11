import { useModules } from "../../state"
import { useEffect, useRef, useState } from "react"
import { Link } from "react-router-dom"
import { Avatar, Banner, Button, Chip, Empty, ErrorState, Icon, MoreMenu, Seg, SkeletonRows, absoluteTime, cx, useToast, type MenuItem } from "../../../components/ui"
import { useFormat, useT } from "../../../i18n"
import { useMemory, type MemoryEntity, type Page } from "../../../lib/memory"
import { AgentPanel } from "./AgentPanel"
import { ChannelPanel, DeleteChannelDialog } from "./ChannelPanel"
import { PlanPanel } from "./PlanPanel"
import { agentInitials, useAllAgents, visibleAgents } from "./chatShared"
import { SidePanel, useWorkPanel } from "../../memory/project/work"
import { archiveCause, useBoardParams, type BoardChannel, type BoardThread, type ThreadState } from "./collabData"
import { ArchivedChannels } from "./ArchivedChannels"
import { TrashPanel } from "./BoardPanels"
import { ThreadView } from "./ThreadView"
import { InterhubAgents } from "../../sharing/project/InterhubAgents"
import { isInterhub, useInterhubOrphans, useInterhubRoster } from "../../sharing/project/interhubData"

const CHANNEL_LIMIT = 100
const THREAD_PAGE = 30
const HEAD_AGENTS = 4

type Notice = "deleteUncertain" | "designateUncertain" | null

/** Colaboración del proyecto en tres columnas: canales › hilos del canal › debate del hilo. */
export function CollaborationBoard({ project }: { project: MemoryEntity }) {
  const { t } = useT("project")
  const toast = useToast()
  const params = useBoardParams()
  const [notice, setNotice] = useState<Notice>(null)
  const [agentOffset, setAgentOffset] = useState(0)
  const agentsPanel = useWorkPanel("agents")
  const agentPanel = useWorkPanel("agent")
  const planPanel = useWorkPanel("plan")
  const trashPanel = useWorkPanel("trash")
  const { patch, archived: archiveOpen } = params
  const setArchiveOpen = (open: boolean) => patch({ archived: open ? "1" : null })

  const channels = useMemory<Page<BoardChannel>>("chat_channels", { project_id: project.id, limit: CHANNEL_LIMIT, offset: 0 })
  const sharing = useModules().data?.sharing !== false
  const orphans = useInterhubOrphans()
  const unassigned: BoardChannel[] = (orphans.data?.items ?? []).map(item => ({ id: item.channel_id, name: item.name, path: "", branch: null, threads: 0, kind: "inter-hub", archived_at: item.archived_at, closed_at: item.closed_at, project_unlink_reason: item.project_unlink_reason }))
  const all = channels.data?.items ?? []
  // Locales primero y compartidos entre hubs después, como se ven en la columna.
  const local = all.filter(item => !isInterhub(item))
  const shared = sharing ? all.filter(isInterhub) : []
  const items = [...local, ...shared]
  const assignedSelected = items.find(item => item.id === params.channel)
  const orphanSelected = assignedSelected ? undefined : unassigned.find(item => item.id === params.channel)
  const listed = assignedSelected ?? orphanSelected
  // Un canal que no está en la lista activa (archivado o fuera de la primera página) se busca por id: esa consulta ignora el filtro de archivo.
  const lookingUp = Boolean(params.channel) && Boolean(channels.data) && !listed
  const lookup = useMemory<Page<BoardChannel>>("chat_channels", { project_id: project.id, channel_id: params.channel, limit: 1, offset: 0 }, lookingUp)
  const resolving = lookingUp && lookup.isPending
  const channel = listed ?? (lookingUp ? lookup.data?.items[0] : undefined) ?? (resolving ? undefined : items[0])
  const archivedCount = useMemory<Page<BoardChannel>>("chat_channels", { project_id: project.id, archived: true, limit: 1, offset: 0 }, Boolean(channels.data) && items.length === 0)
  const hasArchived = (archivedCount.data?.total ?? 0) > 0

  // Un enlace a un canal archivado sin `?archived=1` despliega la sección una vez por canal, para que se vea cuál está
  // abierto; después la persona puede plegarla sin que vuelva a abrirse.
  const archivedSelected = channel?.archived_at && !orphanSelected ? channel.id : null
  const autoOpened = useRef<string | null>(null)
  useEffect(() => {
    if (!archivedSelected || autoOpened.current === archivedSelected) return
    autoOpened.current = archivedSelected
    if (!archiveOpen) patch({ archived: "1" })
  }, [archivedSelected, archiveOpen, patch])

  const selectChannel = (id: string) => params.patch({ channel: id, thread: null, tstate: null })
  const openThread = (threadId: string, channelId?: string) => params.patch({ thread: threadId, ...(channelId ? { channel: channelId } : {}) })

  let panel = null
  if (trashPanel.value) {
    panel = <TrashPanel projectId={project.id} onClose={trashPanel.close} />
  } else if (planPanel.value) {
    panel = <PlanPanel key={planPanel.value} planId={planPanel.value} onThread={(id, channelId) => { planPanel.close(); openThread(id, channelId) }} onClose={planPanel.close} />
  } else if (agentPanel.value) {
    panel = <AgentPanelLoader projectId={project.id} agentId={agentPanel.value} onClose={agentPanel.close} />
  } else if (agentsPanel.value) {
    const target = items.find(item => item.id === agentsPanel.value)
    if (target) {
      panel = <ChannelPanel
        key={target.id}
        channel={target}
        projectId={project.id}
        agentOffset={agentOffset}
        onAgentOffset={setAgentOffset}
        onThreads={id => { agentsPanel.close(); selectChannel(id) }}
        onThread={(id, channelId) => { agentsPanel.close(); openThread(id, channelId) }}
        onPlan={id => planPanel.open(id)}
        onChannel={id => { setAgentOffset(0); agentsPanel.open(id) }}
        onInspect={agent => agentPanel.open(agent.id)}
        onDesignated={uncertain => { if (uncertain) setNotice("designateUncertain"); else toast.success(t("collaboration.board.designated")) }}
        onClose={agentsPanel.close}
      />
    }
  }

  const banner = notice && (
    <Banner tone="warn" action={<Button small onClick={() => setNotice(null)}>{t("collaboration.board.dismiss")}</Button>}>
      {t(notice === "deleteUncertain" ? "collaboration.board.deleteUncertain" : "collaboration.board.designateUncertain")}
    </Banner>
  )

  return (
    <section className="section fill" aria-label={t("collaboration.board.label")}>
      {banner}
      <div className="collab">
        <nav className="collab-chans" aria-label={t("collaboration.board.channels")}>
          <div className="nav-group">{t("collaboration.board.channels")}</div>
          {channels.isPending ? <SkeletonRows count={3} avatar={false} label={t("collaboration.board.loadingChannels")} />
            : channels.error ? <ErrorState error={channels.error} title={t("collaboration.board.channelsError")} onRetry={() => void channels.refetch()} />
            : <>
              {local.map(item => <ChannelLink key={item.id} item={item} active={item.id === channel?.id} href={params.href({ channel: item.id, thread: null, tstate: null })} />)}
              {shared.length > 0 && <div className="nav-group">{t("collaboration.interhub.group")}</div>}
              {shared.map(item => <ChannelLink key={item.id} item={item} active={item.id === channel?.id} href={params.href({ channel: item.id, thread: null, tstate: null })} />)}
            </>}
          <ArchivedChannels
            projectId={project.id}
            open={archiveOpen}
            onToggle={() => setArchiveOpen(!archiveOpen)}
            activeId={channel?.id}
            href={id => params.href({ channel: id, thread: null, tstate: null })}
          />
          {sharing && <OrphanChannels orphans={orphans} items={unassigned} activeId={orphanSelected?.id} href={id => params.href({ channel: id, thread: null, tstate: null })} />}
        </nav>

        {channels.data && !channel && !resolving && !(items.length === 0 && archivedCount.isPending)
          ? (
            <section className="collab-threads" aria-label={t("collaboration.board.threads")} style={{ borderRight: 0 }}>
              {hasArchived
                ? <Empty
                    icon="collaboration"
                    title={t("collaboration.board.noActiveTitle")}
                    detail={t("collaboration.board.noActiveDetail")}
                    action={!archiveOpen && <Button small onClick={() => setArchiveOpen(true)}>{t("collaboration.archive.show")}</Button>}
                  />
                : <Empty
                    icon="collaboration"
                    title={t("collaboration.board.noChannelsTitle")}
                    detail={t("collaboration.board.noChannelsDetail")}
                    action={<Button small onClick={() => trashPanel.open()}>{t("collaboration.board.trash")}</Button>}
                  />}
            </section>
          )
          : channel
            ? <ChannelColumns
                key={channel.id}
                projectId={project.id}
                channel={channel}
                unassigned={Boolean(orphanSelected)}
                state={params.state}
                threadId={params.thread}
                onState={state => params.patch({ tstate: state === "open" ? null : state, thread: null })}
                onThread={id => openThread(id)}
                onCloseThread={() => params.patch({ thread: null })}
                onAgents={() => { setAgentOffset(0); agentsPanel.open(channel.id) }}
                onPlan={id => planPanel.open(id)}
                onTrash={() => trashPanel.open()}
                onDeleted={uncertain => {
                  params.patch({ channel: null, thread: null, tstate: null })
                  if (uncertain) setNotice("deleteUncertain")
                  else toast.success(t("collaboration.board.deleted", { name: channel.name }))
                }}
              />
            : <section className="collab-threads"><SkeletonRows count={2} avatar={false} /></section>}
      </div>
      {panel && <SidePanel>{panel}</SidePanel>}
    </section>
  )
}

function OrphanChannels({ orphans, items, activeId, href }: { orphans: ReturnType<typeof useInterhubOrphans>; items: BoardChannel[]; activeId: string | undefined; href: (id: string) => string }) {
  const { t } = useT("project")
  if (orphans.data?.items.length === 0) return null

  return <section aria-label={t("collaboration.interhub.orphans")}>
    <div className="nav-group">{t("collaboration.interhub.orphans")}</div>
    {orphans.isPending ? <SkeletonRows count={1} avatar={false} label={t("collaboration.board.loadingChannels")} />
      : orphans.error ? <ErrorState error={orphans.error} title={t("collaboration.board.channelsError")} onRetry={() => void orphans.refetch()} />
      : items.map(item => {
        const reason = item.project_unlink_reason === "membership_expired" ? t("collaboration.interhub.unlinkExpired")
          : item.project_unlink_reason === "membership_revoked" ? t("collaboration.interhub.unlinkRevoked")
          : item.project_unlink_reason === "project_unavailable" ? t("collaboration.interhub.unlinkUnavailable") : null
        const detail = [item.closed_at ? t("collaboration.interhub.orphanClosed") : item.archived_at ? t("collaboration.interhub.orphanArchived") : null, reason].filter(Boolean).join(" · ")
        return <Link replace key={item.id} className={cx("nav-item", "nav-item-2", activeId === item.id && "is-active")} aria-current={activeId === item.id ? "page" : undefined} to={href(item.id)}>
          <Icon name="interhub" small />
          <span className="nav-item-text">
            <span className="trunc" title={item.name}>{item.name}</span>
            {detail && <span className="xs t3 trunc" title={detail}>{detail}</span>}
          </span>
        </Link>
      })}
  </section>
}

function ChannelLink({ item, active, href }: { item: BoardChannel; active: boolean; href: string }) {
  return (
    <Link replace className={cx("nav-item", active && "is-active")} aria-current={active ? "page" : undefined} to={href}>
      {isInterhub(item) ? <Icon name="interhub" small /> : <span className="chan-hash" aria-hidden="true">#</span>}
      <span className="trunc">{item.name}</span>
    </Link>
  )
}

function AgentPanelLoader({ projectId, agentId, onClose }: { projectId: string; agentId: string; onClose: () => void }) {
  const agents = useAllAgents({ project_id: projectId, include_team_history: true })
  const agent = agents.items?.find(item => item.id === agentId)
  return <AgentPanel key={agentId} agentId={agentId} agent={agent} onClose={onClose} onThreads={onClose} />
}

interface ChannelColumnsProps {
  projectId: string
  channel: BoardChannel
  unassigned: boolean
  state: ThreadState
  threadId: string
  onState: (state: ThreadState) => void
  onThread: (id: string) => void
  onCloseThread: () => void
  onAgents: () => void
  onPlan: (id: string) => void
  onTrash: () => void
  onDeleted: (uncertain: boolean) => void
}

function ChannelColumns({ projectId, channel, unassigned, state, threadId, onState, onThread, onCloseThread, onAgents, onPlan, onTrash, onDeleted }: ChannelColumnsProps) {
  const { t, plural } = useT("project")
  const common = useT("common").t
  const format = useFormat()
  const [limit, setLimit] = useState(THREAD_PAGE)
  const [deleting, setDeleting] = useState(false)
  const scope = { channel_id: channel.id, ...(unassigned ? { unassigned: true } : { project_id: projectId }) }
  const threads = useMemory<Page<BoardThread>>("chat_threads", { ...scope, query: "", state, limit, offset: 0 })
  const other = useMemory<Page<BoardThread>>("chat_threads", { ...scope, query: "", state: state === "open" ? "resolved" : "open", limit: 1, offset: 0 })
  const shared = isInterhub(channel)
  // Un canal archivado es solo lectura: sin agentes ni acciones de recuperación (designar coordinador lo reactivaría).
  const archived = Boolean(channel.archived_at)
  const cause = archiveCause(channel.archive_cause)
  // En un canal compartido los agentes vienen agrupados por hub (roster); chat_agents solo conoce los locales.
  const agents = useAllAgents({ ...scope, include_team_history: true }, !shared && !archived)
  const roster = useInterhubRoster(channel.id, shared)
  const visible = visibleAgents(agents.items)
  const list = threads.data?.items ?? []
  const selected = list.find(item => item.id === threadId)?.id ?? threadId
  const count = (value: ThreadState) => (value === state ? threads.data?.total : other.data?.total)

  // Las acciones de recuperación son de canales locales: un canal compartido no las expone.
  const menu: MenuItem[] = [{ label: t("collaboration.board.channelAgents"), onSelect: onAgents }]
  if (channel.team_plan_id) menu.push({ label: t("collaboration.board.viewTeam"), onSelect: () => onPlan(channel.team_plan_id!) })
  menu.push({ label: t("collaboration.board.trash"), onSelect: onTrash })
  menu.push({ label: t("collaboration.board.deleteChannel"), danger: true, onSelect: () => setDeleting(true) })
  const hubCount = roster.data?.hub_count ?? channel.hub_count

  // Al cerrar la columna (botón X o volver a tocar el hilo) el foco vuelve a la fila del hilo.
  const rows = useRef(new Map<string, HTMLDivElement>())
  function closeThread() {
    const id = selected
    onCloseThread()
    requestAnimationFrame(() => rows.current.get(id)?.focus())
  }

  function sub(thread: BoardThread) {
    return [
      shared && thread.hub_count !== undefined ? plural("collaboration.interhub.hubs", thread.hub_count) : null,
      thread.agent_count !== undefined ? plural("collaboration.board.agents", thread.agent_count) : null,
      plural("collaboration.board.messages", Number(thread.messages)),
      format.relative(thread.updated_at),
    ].filter(Boolean).join(" · ")
  }

  return <>
    <section className="collab-threads" aria-label={t("collaboration.board.threadsOf", { name: channel.name })}>
      <div className="collab-head">
        <div style={{ display: "flex", alignItems: "center", gap: "var(--sp-3)", minWidth: 0 }}>
          <div className="row-main">
            <h2 className="h2 trunc" title={channel.name}>
              {shared ? <Icon name="interhub" /> : <span className="chan-hash" aria-hidden="true">#</span>} {channel.name}
            </h2>
            {shared
              ? <span className="row-sub">{unassigned ? t("collaboration.interhub.orphanGlobal") : hubCount !== undefined ? plural("collaboration.interhub.sharedBetween", hubCount) : t("collaboration.interhub.shared")}</span>
              : channel.description && <span className="row-sub" title={channel.description}>{channel.description}</span>}
          </div>
          {archived && (
            <Chip tone="off" title={[t("collaboration.archive.on", { date: absoluteTime(channel.archived_at) }), cause && t(`collaboration.archive.causeDetail.${cause}`)].filter(Boolean).join(" · ")}>
              {t("collaboration.archive.chip")}
            </Chip>
          )}
          {!shared && !archived && visible.length > 0 && (
            <button
              type="button"
              onClick={onAgents}
              aria-label={plural("collaboration.board.agentsButton", visible.length)}
              title={visible.map(agent => agent.label).join(", ")}
              style={{ display: "flex", background: "transparent", border: 0, padding: 0, cursor: "pointer" }}
            >
              {visible.slice(0, HEAD_AGENTS).map((agent, index) => (
                <span key={agent.id} style={{ display: "flex", marginLeft: index ? "calc(var(--sp-1) * -1)" : 0, borderRadius: "var(--r-sm)", boxShadow: "0 0 0 2px var(--surface)" }}>
                  <Avatar name={agent.label} text={agentInitials(agent.label, agent.cli_kind)} small />
                </span>
              ))}
              {visible.length > HEAD_AGENTS && <span className="xs t3" style={{ alignSelf: "center", marginLeft: "var(--sp-1)" }}>+{visible.length - HEAD_AGENTS}</span>}
            </button>
          )}
          {!shared && !archived && <MoreMenu small ghost label={t("collaboration.board.channelActions", { name: channel.name })} items={menu} />}
        </div>
        <div style={{ alignSelf: "flex-start" }}>
          <Seg<ThreadState>
            label={t("collaboration.board.stateLabel")}
            value={state}
            onChange={onState}
            options={[
              { value: "open", label: t("collaboration.board.open"), count: count("open") },
              { value: "resolved", label: t("collaboration.board.resolved"), count: count("resolved") },
            ]}
          />
        </div>
      </div>
      {shared && <InterhubAgents roster={roster} />}
      {threads.isPending ? <SkeletonRows count={2} avatar={false} label={t("collaboration.board.loadingThreads")} />
        : threads.error ? <ErrorState error={threads.error} title={t("collaboration.board.threadsError")} onRetry={() => void threads.refetch()} />
        : list.length === 0
          ? state === "resolved"
            ? <Empty icon="collaboration" title={t("collaboration.board.noResolved")} action={<Button small onClick={() => onState("open")}>{t("collaboration.board.seeOpen")}</Button>} />
            : <Empty icon="collaboration" title={t("collaboration.board.noThreadsTitle")} detail={t("collaboration.board.noThreadsDetail")} />
          : <div className="list">
              {list.map(thread => (
                <div
                  key={thread.id}
                  className={cx("row", thread.id === selected && "is-selected")}
                  role="button"
                  tabIndex={0}
                  aria-pressed={thread.id === selected}
                  ref={element => { if (element) rows.current.set(thread.id, element); else rows.current.delete(thread.id) }}
                  onClick={() => (thread.id === selected ? closeThread() : onThread(thread.id))}
                  onKeyDown={event => { if (event.key === "Enter" || event.key === " ") { event.preventDefault(); if (thread.id === selected) closeThread(); else onThread(thread.id) } }}
                  style={{ alignItems: "flex-start", paddingTop: "var(--sp-3)", paddingBottom: "var(--sp-3)", cursor: "pointer" }}
                >
                  <div className="row-main" style={{ gap: "var(--sp-2)" }}>
                    <span className="row-title" title={thread.title}>{thread.title}</span>
                    <span className="row-sub">{sub(thread)}</span>
                  </div>
                </div>
              ))}
              {(threads.data?.total ?? 0) > list.length && (
                <div className="row" style={{ justifyContent: "center" }}>
                  <Button small variant="ghost" onClick={() => setLimit(value => value + THREAD_PAGE)}>{common("actions.showMore")}</Button>
                </div>
              )}
            </div>}
    </section>

    {selected && (
      <section className="collab-thread" aria-label={t("collaboration.board.threadLabel")}>
        <ThreadView key={selected} threadId={selected} channel={channel} projectId={projectId} unassigned={unassigned} onClose={closeThread} />
      </section>
    )}

    {!shared && !archived && <DeleteChannelDialog
      channel={channel}
      open={deleting}
      onClose={() => setDeleting(false)}
      onDeleted={(_, uncertain) => { setDeleting(false); onDeleted(uncertain) }}
    />}
  </>
}
