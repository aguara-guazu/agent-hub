// Runs before the page, with what it shows in `shown`.
/* global shown */
addEventListener("DOMContentLoaded", () => {
  const add = (parent, name, text) => {
    const made = document.createElement(name)
    if (text !== undefined) made.textContent = text
    return parent.appendChild(made)
  }
  const link = (parent, text, id, answer) => {
    const made = add(parent, "a", text)
    made.id = id
    made.href = "answer://" + answer
    made.setAttribute("role", "button")
  }
  document.documentElement.lang = shown.language
  document.getElementById("title").textContent = shown.title
  addEventListener("keydown", event => { if (event.key === "Escape") location.href = "answer://cancel" })
  if (shown.windows) {
    const list = add(document.body, "ul")
    shown.windows.forEach((title, at) => {
      const row = add(list, "li")
      add(row, "span", title)
      link(row, shown.automatic, "automatic-" + at, "automatic/" + at)
      link(row, shown.marked, "marked-" + at, "marked/" + at)
    })
    link(add(document.body, "footer"), shown.without, "without", "without")
    return
  }
  const holder = add(add(document.body, "main"), "div")
  holder.id = "picture"
  const picture = add(holder, "img")
  picture.draggable = false
  picture.src = shown.picture
  const area = add(holder, "div")
  area.id = "area"
  const point = event => {
    const box = picture.getBoundingClientRect()
    const inside = at => Math.min(1, Math.max(0, at))
    return [inside((event.clientX - box.left) / box.width), inside((event.clientY - box.top) / box.height)]
  }
  let from
  const draw = to => {
    area.style.display = "block"
    area.style.left = Math.min(from[0], to[0]) * 100 + "%"
    area.style.top = Math.min(from[1], to[1]) * 100 + "%"
    area.style.width = Math.abs(to[0] - from[0]) * 100 + "%"
    area.style.height = Math.abs(to[1] - from[1]) * 100 + "%"
  }
  holder.addEventListener("pointerdown", event => { event.preventDefault(); from = point(event) })
  addEventListener("pointermove", event => { if (from) draw(point(event)) })
  addEventListener("pointerup", event => {
    if (!from) return
    const to = point(event)
    const dragged = [...from, ...to]
    from = undefined
    area.style.display = "none"
    location.href = "answer://region/" + dragged.join(",")
  })
})
