import { useMemoryBanner } from "../../pages/settings/MemoryBanner"
import IA from "./IA"
import Respaldos from "./Respaldos"

/** El aviso de la memoria va una sola vez, arriba, con su única acción. */
export default function Settings() {
  const banner = useMemoryBanner()
  return <>{banner}<IA /><Respaldos /></>
}
