import { useEffect, useState } from "react"

/** Real renderer visibility; hidden windows must not keep polling local or schedule state. */
export function useDocumentVisible(): boolean {
  const [visible, setVisible] = useState(() => typeof document === "undefined" || document.visibilityState === "visible")
  useEffect(() => {
    const update = () => setVisible(document.visibilityState === "visible")
    document.addEventListener("visibilitychange", update)
    update()
    return () => document.removeEventListener("visibilitychange", update)
  }, [])
  return visible
}