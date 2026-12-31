// Runs in the page of the app and leaves what it found in a file. In the first life, with every
// module on, it switches all of them off; in the second it goes to Settings and uses its switches.
(async () => {
  const { invoke } = window.__TAURI_INTERNALS__
  const keep = value => invoke("bridge", { name: "probe", args: ["keep", value] })
  const quit = () => invoke("bridge", { name: "probe", args: ["choose", "quit"] })
  // The window is hidden, where timers run late: a change of the page wakes the wait too.
  const changed = () => new Promise(resolve => {
    const done = () => {
      observer.disconnect()
      clearTimeout(timer)
      resolve()
    }
    const observer = new MutationObserver(done)
    observer.observe(document.body, { subtree: true, childList: true, attributes: true })
    const timer = setTimeout(done, 50)
  })
  const found = {}
  const until = async (ready, what = ready) => {
    const deadline = Date.now() + 30000
    for (;;) {
      const value = await ready()
      if (value) return value
      if (Date.now() > deadline) throw new Error(`waited too long: ${what}`)
      await changed()
    }
  }
  // What is left if the app is ended before the script is.
  const reached = step => keep({ ...found, error: `ended after: ${step}` })
  try {
    const hub = window.agentHub
    await until(() => document.getElementById("root")?.childElementCount)
    const session = await hub.getSession()
    const api = async (path, options = {}) => {
      const answer = await fetch(`/api${path}`, {
        ...options,
        headers: { Authorization: `Bearer ${session}`, "Content-Type": "application/json" },
      })
      return { status: answer.status, body: await answer.json() }
    }
    const modules = async () => {
      const { body } = await api("/modules")
      delete body.can_manage
      return body
    }
    const recording = enabled => until(
      async () => (await hub.getRecordingStatus()).enabled === enabled,
      `recording ${enabled}`,
    ).then(() => enabled)
    const core = await hub.getCoreStatus()
    found.core = core.state
    found.session = typeof session === "string" && session.length > 20
    const states = await modules()
    const ids = Object.keys(states)
    if (ids.every(id => states[id])) {
      await hub.setRecordingEnabled(true)
      found.recording = [await recording(true)]
      found.switched = []
      for (const id of ids) {
        const answer = await api(`/modules/${id}`, { method: "PUT", body: JSON.stringify({ enabled: false }) })
        found.switched.push(answer.status)
      }
      found.recording.push(await recording(false))
      found.modules = await modules()
    } else {
      found.modules = states
      const sidebar = () => [...document.querySelectorAll("nav.side a")].map(link => link.getAttribute("href"))
      const press = async selector => (await until(() => document.querySelector(selector), selector)).click()
      const toggle = () => document.querySelector('.page [role="switch"]')
      const open = async id => {
        await reached(`open ${id}`)
        const link = `.page nav a[href$="section=${id}"]`
        await press(link)
        await until(() => document.querySelector(`${link}[aria-current="page"]`) && toggle(), `section ${id}`)
      }
      const read = () => ({
        checked: toggle().getAttribute("aria-checked"),
        switches: document.querySelectorAll('.page [role="switch"]').length,
      })
      const flip = async (id, on) => {
        await reached(`switch ${id} ${on}`)
        await open(id)
        await until(() => !toggle().disabled, `${id} ready`)
        toggle().click()
        // It stays busy until the page asks everything again, which is not awaited here.
        await until(() => toggle()?.getAttribute("aria-checked") === String(on), `${id} ${on}`)
      }
      // The page sends itself from "/" to the home after it draws, over a click made before.
      await until(() => location.hash === "#/home", "home")
      await press('nav.side a[href="#/settings"]')
      await until(() => document.querySelector(`.page nav a[href$="section=${ids[0]}"]`), "settings")
      found.sections = {}
      for (const id of ids) {
        await open(id)
        found.sections[id] = read()
      }
      // Until the page knows the modules it draws the links of all of them.
      found.sidebar = [sidebar()]
      found.recording = [await recording(false)]
      for (const id of ids) await flip(id, true)
      await until(() => sidebar().length > found.sidebar[0].length, "sidebar")
      found.sidebar.push(sidebar())
      found.on = await modules()
      found.recording.push(await recording(true))
      for (const id of [...ids].reverse()) await flip(id, false)
      await until(() => sidebar().length === found.sidebar[0].length, "sidebar")
      found.sidebar.push(sidebar())
      found.off = await modules()
      found.recording.push(await recording(false))
      found.status = (await api("/memory/status")).status
    }
    await keep(found)
  } catch (error) {
    const page = {
      at: location.hash,
      links: [...document.querySelectorAll("a")].map(link => link.getAttribute("href")),
      text: document.body.innerText.slice(0, 600),
    }
    await keep({ ...found, page, error: `${error?.message ?? error}\n${error?.stack ?? ""}` })
  }
  await quit()
})()
