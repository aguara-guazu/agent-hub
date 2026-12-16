import { BrowserWindow } from "electron"
import type { UpgradeStatus } from "@agenthub/shared"

const page = `<!doctype html><html lang="es"><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'">
<style>
:root{color-scheme:light dark;font:14px system-ui} body{margin:32px}
h1{font-size:22px;margin:0 0 24px}progress{width:100%;accent-color:#5277e5}
p{display:flex;justify-content:space-between}small{opacity:.8}
</style>
<h1>Actualizando tus datos…</h1>
<p><span id="phase"></span><strong id="percent"></strong></p>
<progress max="100"></progress><p><small id="duration"></small></p>
<p>Dejá Agent Hub abierto mientras termina la actualización.</p></html>`

const duration = (seconds: number) => seconds < 60 ? seconds + " s" : Math.floor(seconds / 60) + " min " + seconds % 60 + " s"

export class UpgradeWindow {
  private window: BrowserWindow | undefined
  async show(status: UpgradeStatus) {
    if (!this.window || this.window.isDestroyed()) {
      this.window = new BrowserWindow({ title: "Agent Hub", width: 510, height: 295, resizable: false,
        autoHideMenuBar: true, webPreferences: { sandbox: true, nodeIntegration: false, contextIsolation: true } })
      await this.window.loadURL("data:text/html;charset=utf-8," + encodeURIComponent(page))
    }
    const time = "Tiempo transcurrido " + duration(status.elapsed) + (status.remaining === null ?
      " · Calculando cuánto falta…" : " · Faltan unos " + duration(status.remaining))
    this.window.setProgressBar(status.progress / 100)
    await this.window.webContents.executeJavaScript(`
      document.querySelector("#phase").textContent = ${JSON.stringify(status.phase)}
      document.querySelector("#percent").textContent = "${status.progress}%"
      document.querySelector("progress").value = ${status.progress}
      document.querySelector("#duration").textContent = ${JSON.stringify(time)}
    `)
  }
  close() { this.window?.destroy() }
}
