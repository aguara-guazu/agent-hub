// Linux: the keys of the menu that Electron gives to an app without one of its own.
addEventListener("keydown", event => {
  if (event.altKey || event.metaKey || event.defaultPrevented) return
  const chosen = event.ctrlKey ? {
    "0": "zoom-reset", "+": "zoom-in", "=": "zoom-in", "-": "zoom-out", r: "reload", w: "close", q: "quit",
  }[event.key.toLowerCase()] : event.key === "F11" && "fullscreen"
  if (!chosen) return
  event.preventDefault()
  void window.__TAURI_INTERNALS__.invoke("bridge", { name: "press", args: [chosen] })
})
