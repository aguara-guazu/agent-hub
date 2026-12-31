// Runs in the page of the app and leaves what it found in a file. It loads twice: the second time
// after the core was restarted from the page.
(async () => {
  const { invoke } = window.__TAURI_INTERNALS__
  const keep = value => invoke("bridge", { name: "probe", args: ["keep", value] })
  const until = async ready => {
    for (let turn = 0; turn < 400; turn += 1) {
      const found = ready()
      if (found) return found
      await new Promise(resolve => setTimeout(resolve, 50))
    }
    throw new Error(`waited too long: ${ready}`)
  }
  // Windows has a list of its own for them, in the folder of the person.
  const saved = async contents => {
    if (navigator.userAgent.includes("Windows")) return contents
    const link = document.createElement("a")
    link.href = URL.createObjectURL(new Blob([contents]))
    link.download = "informe.txt"
    link.click()
    let found
    for (let turn = 0; turn < 200 && found !== contents; turn += 1) {
      await new Promise(resolve => setTimeout(resolve, 50))
      found = await invoke("bridge", { name: "probe", args: ["saved"] })
    }
    return found
  }
  // A download whose place the person does not choose.
  const declined = async () => {
    if (navigator.userAgent.includes("Windows")) return "segundo"
    const link = document.createElement("a")
    link.href = URL.createObjectURL(new Blob(["rechazado"]))
    link.download = "rechazado.txt"
    link.click()
    await new Promise(resolve => setTimeout(resolve, 1000))
    return invoke("bridge", { name: "probe", args: ["saved"] })
  }
  const at = step => invoke("bridge", { name: "probe", args: ["stage", step] })
  const failure = asked => asked.then(value => ({ value }), error => ({ name: error.name, message: error.message }))
  try {
    const hub = window.agentHub
    const before = sessionStorage.getItem("before")
    await at(sessionStorage.getItem("before") ? "page again" : "page")
    const drawn = await until(() => document.getElementById("root")?.childElementCount)
    const core = await hub.getCoreStatus()
    if (!before) {
      const heard = []
      const recordings = []
      hub.onRecordingChanged(status => recordings.push(status.enabled))
      hub.onCoreStateChanged(status => heard.push(status.state))
      const session = await hub.getSession()
      const language = await hub.getLanguage()
      const answers = {
        drawn: drawn > 0,
        origin: location.origin === core.apiBaseUrl,
        core: core.state,
        daemon: core.daemonState,
        session: typeof session === "string" && session.length > 20,
        language: [language, await hub.setLanguage("en"), await hub.setLanguage("fr"), await hub.getLanguage()],
        version: await hub.getAppVersion(),
        published: await hub.getVersionInfo().then(({ current, latest, state }) => [current, latest, state]),
        updates: [await hub.getUpdateStatus(), await hub.setAutoUpdate(false), await hub.getAutoUpdate(), await hub.setAutoUpdate(true)],
        seen: await hub.getWindowVisibility(),
        autostart: await hub.setAutostart(true),
        pdf: await hub.openStoredPdf("../x"),
        client: await hub.restartClient("claude_code"),
        unknown: await failure(invoke("bridge", { name: "other", args: [] })),
        refused: await failure(invoke("plugin:app|version")).then(({ value }) => value === undefined),
        outside: await failure(hub.syncNow()),
        recording: (await at("recording"), [
          await hub.setRecordingEnabled(true).then(hub.getRecordingStatus),
          await hub.setRecordingEnabled(false).then(hub.getRecordingStatus).then(status => status.enabled),
          await hub.startRecording("none").then(status => status.phase),
          await hub.stopRecording().then(status => status.phase),
          await hub.dismissRecordingOffer("none").then(status => status.offers),
          await hub.chooseRecordingCalendar("none", null).then(status => status.calendar === undefined),
          (await failure(hub.setRecordingEnabled("yes"))).message,
          recordings.at(-1),
        ]),
        question: (await at("question"), await invoke("bridge", { name: "probe", args: ["question"] })),
        picker: (await at("picker"), await invoke("bridge", { name: "probe", args: ["picker"] })),
        reopen: (await at("reopen"), await invoke("bridge", { name: "probe", args: ["reopen"] })),
        saved: (await at("saved"), [await saved("primero"), await saved("segundo")]),
        declined: (await at("declined"), await declined()),
        opens: (await at("opens"), window.open("file:///etc/hosts")),
        api: (await at("api"), await fetch("/api/local/pending-restarts", { headers: { Authorization: `Bearer ${session}` } }).then(answer => answer.status)),
      }
      sessionStorage.setItem("before", JSON.stringify({ answers, pid: core.pid }))
      const kept = { answers, pid: core.pid, heard }
      window.addEventListener("pagehide", () => sessionStorage.setItem("before", JSON.stringify(kept)))
      await at("restart")
      await hub.restartCore()
      await at("restarted")
      return
    }
    const { answers, pid, heard } = JSON.parse(before)
    await at("keep")
    // A window that started hidden stays so when its page loads again.
    await keep({ ...answers, shown: await hub.getWindowVisibility(), heard, restarted: core.state === "running" && core.pid !== pid })
    await invoke("bridge", { name: "probe", args: ["choose", "quit"] })
  } catch (error) {
    await keep({ error: `${error?.message ?? error}\n${error?.stack ?? ""}` })
    await invoke("bridge", { name: "probe", args: ["choose", "quit"] })
  }
})()
