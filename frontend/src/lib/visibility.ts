import { useEffect, useState } from "react"

/** Real window visibility from the desktop app; hidden windows must not keep polling local or schedule state. */
export function useDocumentVisible(): boolean {
  const bridge = typeof window === "undefined" ? undefined : window.agentHub
  const bridged = typeof bridge?.getWindowVisibility === "function"
  const [visible, setVisible] = useState(() => bridged ? false : typeof document === "undefined" || document.visibilityState === "visible")
  useEffect(() => {
    if (bridged && bridge) {
      let active = true
      void bridge.getWindowVisibility!().then(value => { if (active) setVisible(value) }).catch(() => undefined)
      const off = bridge.onWindowVisibilityChanged?.(value => { if (active) setVisible(value) })
      return () => { active = false; off?.() }
    }
    const update = () => setVisible(document.visibilityState === "visible")
    document.addEventListener("visibilitychange", update)
    update()
    return () => document.removeEventListener("visibilitychange", update)
  }, [bridge, bridged])
  return visible
}