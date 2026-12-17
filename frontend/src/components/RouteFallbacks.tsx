import { useQuery } from "@tanstack/react-query"
import { Navigate, useLocation, useParams } from "react-router-dom"
import { api } from "../lib/api"
import { memoryCall, MEMORY_REFRESH_MS } from "../lib/memory"
import { useModules } from "../modules/state"
import { Loading } from "./ui/display"
import { useT } from "../i18n"

/** Redirección que conserva la consulta (`?focus=`, `?plan=`, `?q=`) y agrega la propia. */
export function Redirect({ to, keepSearch = true }: { to: string | ((params: Record<string, string | undefined>) => string); keepSearch?: boolean }) {
  const params = useParams()
  const location = useLocation()
  const target = typeof to === "function" ? to(params) : to
  const [path, own = ""] = target.split("?")
  const search = new URLSearchParams(keepSearch ? location.search : "")
  new URLSearchParams(own).forEach((value, key) => search.set(key, value))
  const query = search.toString()
  return <Navigate to={`${path}${query ? `?${query}` : ""}`} replace />
}

/** Parámetros de la vista global que la pestaña Colaboración del proyecto entiende. */
const KEPT = ["thread", "plan"] as const

interface CollaborationTarget { channel_id: string; project_id: string; kind: string }

/**
 * Ya no hay vista global de colaboración: `/collaboration` y `/memory/collaboration` (enlaces de notificaciones y de planes
 * de equipo) llevan a la pestaña del proyecto dueño del canal o del hilo. Un hilo suelto se resuelve con el canal y el proyecto
 * vigentes; si no se puede, no se abre nada. La asociación no queda cacheada entre montajes y se refresca mientras está abierta.
 */
export function CollaborationRedirect() {
  const { t } = useT("common")
  const { search } = useLocation()
  const modules = useModules()
  const sharing = modules.data?.sharing !== false
  const params = new URLSearchParams(search)
  const channel = params.get("channel") ?? ""
  const thread = params.get("thread") ?? ""
  const plan = params.get("plan") ?? ""
  const target = useQuery({
    queryKey: ["collaboration-redirect", channel, thread, plan],
    retry: false,
    enabled: !modules.isPending || modules.isError,
    staleTime: 0,
    gcTime: 0,
    refetchInterval: MEMORY_REFRESH_MS,
    refetchOnWindowFocus: "always",
    queryFn: async (): Promise<CollaborationTarget | null> => {
      if (channel || thread) {
        return memoryCall<CollaborationTarget | null>("chat_resolve_target", {
          ...(channel ? { channel_id: channel } : {}),
          ...(thread ? { thread_id: thread } : {}),
        })
      }
      if (!plan) return null
      const found = await api.get<{ master_channel_id?: string; delegation?: { project_id?: string } }>(`/memory/teams/${encodeURIComponent(plan)}`)
      if (found.delegation?.project_id) return { channel_id: found.master_channel_id ?? "", project_id: found.delegation.project_id, kind: "local" }
      if (!found.master_channel_id) return null
      return memoryCall<CollaborationTarget | null>("chat_resolve_target", { channel_id: found.master_channel_id })
    },
  })
  if (!channel && !thread && !plan) return <Navigate to="/projects" replace />
  if (target.isPending) return <Loading label={t("states.loading")} />
  if (!target.data || (target.data.kind === "inter-hub" && !sharing)) return <Navigate to="/projects" replace />
  const next = new URLSearchParams({ tab: "colaboracion" })
  if (target.data.channel_id) next.set("channel", target.data.channel_id)
  for (const key of KEPT) {
    const value = params.get(key)
    if (value) next.set(key, value)
  }
  return <Navigate to={`/projects/${encodeURIComponent(target.data.project_id)}?${next.toString()}`} replace />
}
