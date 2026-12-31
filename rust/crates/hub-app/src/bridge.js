// `preload.ts`: what the interface of 1.0.3 finds in `window.agentHub`, over the only command of the
// app, and the functions of Chromium that it uses and other engines lack or refuse outside a click.
(() => {
  const { invoke } = window.__TAURI_INTERNALS__
  const call = async (name, ...args) => {
    try {
      return await invoke("bridge", { name, args })
    } catch (error) {
      throw new Error(typeof error === "string" ? error : String(error?.message ?? error))
    }
  }

  const listening = { coreStateChanged: new Set(), windowVisibilityChanged: new Set(), navigate: new Set(), recordingChanged: new Set() }
  const on = (event, listener) => {
    // The same function may listen twice, and each one stops on its own.
    const entry = { listener }
    listening[event].add(entry)
    return () => { listening[event].delete(entry) }
  }
  Object.defineProperty(window, "__agentHubPush", {
    value: (event, value) => {
      for (const { listener } of [...listening[event]]) {
        try { listener(value) } catch (error) { reportError(error) }
      }
    },
  })

  // The pending route is asked once per page and goes to the first listener alive: React may mount,
  // unmount and mount again the effect that listens.
  let attached = false
  let undelivered = null
  const deliver = () => {
    const [first] = listening.navigate
    if (!first || !undelivered) return
    const route = undelivered
    undelivered = null
    first.listener(route)
  }
  const onNavigate = listener => {
    const stop = on("navigate", listener)
    if (!attached) {
      attached = true
      void call("attachNavigation").then(route => { undelivered = route; deliver() })
    }
    deliver()
    return stop
  }

  const asks = name => (...args) => call(name, ...args)
  const bridge = {
    getCoreStatus: asks("getCoreStatus"),
    restartCore: asks("restartCore"),
    getAutostart: asks("getAutostart"),
    setAutostart: asks("setAutostart"),
    onCoreStateChanged: listener => on("coreStateChanged", listener),
    getWindowVisibility: asks("getWindowVisibility"),
    onWindowVisibilityChanged: listener => on("windowVisibilityChanged", listener),
    platform: "__PLATFORM__",
    getSession: asks("getSession"),
    syncNow: asks("syncNow"),
    restartClient: asks("restartClient"),
    openStoredPdf: asks("openStoredPdf"),
    onNavigate,
    getLanguage: asks("getLanguage"),
    setLanguage: asks("setLanguage"),
    getVersionInfo: asks("getVersionInfo"),
    getAppVersion: asks("getAppVersion"),
    getUpdateStatus: asks("getUpdateStatus"),
    getAutoUpdate: asks("getAutoUpdate"),
    setAutoUpdate: asks("setAutoUpdate"),
    setRecordingEnabled: asks("setRecordingEnabled"),
    getRecordingStatus: asks("getRecordingStatus"),
    startRecording: asks("startRecording"),
    chooseRecordingCalendar: asks("chooseRecordingCalendar"),
    stopRecording: asks("stopRecording"),
    dismissRecordingOffer: asks("dismissRecordingOffer"),
    onRecordingChanged: listener => on("recordingChanged", listener),
  }
  Object.defineProperty(window, "agentHub", { value: Object.freeze(bridge), enumerable: true })

  // WebKit only opens a window, or writes to the clipboard, while it handles a click.
  window.open = url => {
    void call("openExternal", new URL(url, location.href).href).catch(() => undefined)
    return null
  }
  const writeText = text => call("copy", String(text))
  if (navigator.clipboard) Object.defineProperty(navigator.clipboard, "writeText", { value: writeText })
  else Object.defineProperty(navigator, "clipboard", { value: { writeText } })

  // The app writes the file, without its contents going through the page.
  window.showSaveFilePicker = async ({ suggestedName = "" } = {}) => {
    const file = await call("pickFile", suggestedName)
    if (file === null) throw new DOMException("The user aborted a request.", "AbortError")
    return { download: path => call("download", file, path) }
  }
})()
