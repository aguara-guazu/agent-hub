// Runs the label and the sampling of 1.0.3 over the cases read from stdin.
import { readFileSync } from "node:fs"
import { join } from "node:path"
import { mock } from "node:test"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(join(process.env.REPOSITORY, path)).href)
const { speakerLabel } = await load("packages/memory/dist/transcriptions/speaker-window.js")

/** A surface that only copies: a source and a target of different sides are told apart, not resampled. */
const surface = (width, height) => ({ width, height, data: new Uint8ClampedArray(4 * width * height) })
let drawn
function context(canvas) {
  let held
  const hold = () => {
    if (!held || held.width !== canvas.width || held.height !== canvas.height) held = surface(canvas.width, canvas.height)
    return held
  }
  return {
    drawImage(source, ...args) {
      const target = hold()
      const [sx, sy, sw, sh, dx, dy, dw, dh] = args.length === 8 ? args
        : [0, 0, source.videoWidth, source.videoHeight, 0, 0, args[2], args[3]]
      drawn.push([sx, sy, sw, sh, dw, dh].map(value => Math.round(value * 1000) / 1000))
      target.data.fill(0)
      for (let y = 0; y < dh; y++) for (let x = 0; x < dw; x++) {
        const fromX = Math.floor(sx + (x + 0.5) * sw / dw), fromY = Math.floor(sy + (y + 0.5) * sh / dh)
        if (fromX < 0 || fromY < 0 || fromX >= source.videoWidth || fromY >= source.videoHeight) continue
        const from = 4 * (fromY * source.videoWidth + fromX)
        target.data.set(source.data.subarray(from, from + 4), 4 * ((dy + y) * target.width + dx + x))
      }
    },
    getImageData: () => ({ data: hold().data.slice() }),
  }
}
globalThis.HTMLVideoElement = class {}
globalThis.ImageBitmap = class {}
globalThis.document = {
  createElement() {
    const canvas = { width: 0, height: 0 }
    let made
    canvas.getContext = () => (made ??= context(canvas))
    canvas.toBlob = (done) => done({ size: 10, arrayBuffer: async () => new ArrayBuffer(10) })
    return canvas
  },
}

/** The same pictures as the other side draws: a call with the outline of one participant. */
function picture({ width, height, tile, shade }) {
  const data = new Uint8ClampedArray(4 * width * height)
  const put = (x, y, color) => data.set(color, 4 * (y * width + x))
  for (let y = 0; y < height; y++) for (let x = 0; x < width; x++) put(x, y, [shade, shade, shade, 255])
  if (tile) {
    const [left, top, wide, tall] = tile
    for (let y = top; y < top + tall; y++) for (let x = left; x < left + wide; x++) {
      const edge = x < left + 3 || x >= left + wide - 3 || y < top + 3 || y >= top + tall - 3
      if (edge) put(x, y, [40, 180, 250, 255])
      else put(x, y, [(x * 7 + y * 3 + shade) % 60, (x + y) % 60, shade % 60, 255])
    }
  }
  return Object.assign(new HTMLVideoElement(), { videoWidth: width, videoHeight: height, data })
}

const { SpeakerView } = await load("desktop/dist/modules/transcriptions/speaker-view.js")
const { labels, pictures, steps } = JSON.parse(readFileSync(0, "utf8"))
const settle = () => new Promise(resolve => setImmediate(resolve))
mock.timers.enable({ apis: ["Date"], now: 0 })
const read = []
const view = new SpeakerView({ speakerFrame: async (at, tile) => { read.push([at, tile]) }, visualFailed: () => read.push("failed"), regionDone() {} })
const told = []
for (const [kind, ...args] of steps) {
  if (kind === "sample") {
    const [level, now, shown] = args
    mock.timers.setTime(now)
    view.video = picture(pictures[shown])
    drawn = []
    const before = view.last
    view.sample(level)
    await settle()
    const taken = view.last !== before
    const sent = read.splice(0)
    told.push({ taken, drawn: taken ? drawn.at(-1) : null, sent })
  } else if (kind === "mark") view.region = { x: args[0], y: args[1], w: args[2], h: args[3] }
  else view.stop()
}
process.stdout.write(JSON.stringify({ labels: labels.map(([text, tile]) => speakerLabel(text, tile)), told }))
