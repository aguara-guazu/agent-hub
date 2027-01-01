// Files of images and the pixels that 1.0.3 takes from each one.
// Usage: node pictures.mjs <folder>
import { writeFileSync } from "node:fs"
import { createRequire } from "node:module"
import { join } from "node:path"

const sharp = createRequire(`${process.env.AGENTHUB_REFERENCE}/package.json`)("sharp")
const folder = process.argv[2]
let seed = 7
const random = () => (seed = (seed * 1103515245 + 12345) % 2147483648) / 2147483648

const drawn = (width, height, channels) => {
  const data = Buffer.alloc(width * height * channels)
  const waves = Array.from({ length: channels }, () => [random() / 9, random() / 9, random() * 6])
  for (let y = 0, at = 0; y < height; y++) for (let x = 0; x < width; x++) for (const [a, b, c] of waves) {
    data[at++] = 128 + 100 * Math.sin(x * a + y * b + c) + 27 * random()
  }
  return sharp(data, { raw: { width, height, channels } })
}

const svg = (width, height) => Buffer.from(`<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}">
  <circle cx="60" cy="60" r="50" fill="teal"/><rect x="90" y="20" width="120" height="70" fill="red" opacity="0.4"/></svg>`)

const files = {
  "plain.png": drawn(200, 150, 3).png(),
  "alpha.png": drawn(210, 90, 4).png(),
  "palette.png": drawn(120, 90, 3).png({ palette: true }),
  "sixteen.png": drawn(160, 120, 3).toColourspace("rgb16").png(),
  "sixteen-alpha.png": drawn(160, 120, 4).toColourspace("rgb16").png(),
  "grey.png": drawn(130, 70, 3).toColourspace("b-w").png(),
  "grey-sixteen.png": drawn(130, 70, 3).toColourspace("grey16").png(),
  "grey.jpg": drawn(130, 70, 3).toColourspace("b-w").jpeg(),
  "p3.jpg": drawn(180, 140, 3).withIccProfile("p3").jpeg(),
  "p3-sixteen.png": drawn(180, 140, 3).toColourspace("rgb16").withIccProfile("p3").png(),
  "no-profile.jpg": drawn(180, 140, 3).withIccProfile("p3").jpeg(),
  "cmyk.jpg": drawn(180, 140, 3).toColourspace("cmyk").jpeg(),
  "cmyk-profile.jpg": drawn(180, 140, 3).withIccProfile("cmyk").toColourspace("cmyk").jpeg(),
  "alpha.webp": drawn(190, 110, 4).webp(),
  "lossless.webp": drawn(190, 110, 3).webp({ lossless: true }),
  "picture.gif": drawn(100, 80, 3).gif(),
  "picture.tif": drawn(150, 100, 3).tiff(),
  "picture.avif": drawn(150, 100, 3).avif({ effort: 0 }),
  "large.jpg": drawn(5100, 900, 3).jpeg(),
  "larger.jpg": drawn(900, 9700, 3).jpeg({ quality: 60 }),
  "eight.jpg": drawn(19300, 220, 3).jpeg({ quality: 60 }),
  "exactly-twice.jpg": drawn(4800, 300, 3).jpeg(),
  "large.png": drawn(2900, 700, 3).png(),
  "large-alpha.png": drawn(500, 2700, 4).png(),
  "large.webp": drawn(3000, 500, 3).webp({ effort: 0 }),
  "large-alpha.webp": drawn(3000, 500, 4).webp({ effort: 0 }),
  "large-turned.jpg": drawn(5000, 640, 3).jpeg().withMetadata({ orientation: 7 }),
  "large-cmyk.jpg": drawn(2600, 300, 3).toColourspace("cmyk").jpeg(),
  "large-sixteen.png": drawn(2500, 200, 3).toColourspace("rgb16").png(),
  "small.svg": svg(260, 130),
  "large.svg": svg(4000, 130),
  "line.png": drawn(200_000, 1, 3).png(),
  "column.png": drawn(1, 100_000, 3).png(),
  "strip.png": drawn(10_000, 3, 4).png(),
  "strip.jpg": drawn(20_000, 3, 3).jpeg(),
  "strip.webp": drawn(3, 12_000, 3).webp({ effort: 0 }),
}
for (let orientation = 1; orientation <= 8; orientation++) {
  files[`turned-${orientation}.jpg`] = drawn(90, 61, 3).jpeg().withMetadata({ orientation })
}
files["turned.webp"] = drawn(90, 61, 4).webp().withMetadata({ orientation: 6 })

const told = []
const keep = async (name, data) => {
  writeFileSync(join(folder, name), data)
  const open = () => sharp(data, { limitInputPixels: 40_000_000 }).rotate()
  const raw = async image => {
    try {
      const { data, info } = await image.raw().toBuffer({ resolveWithObject: true })
      return { data, width: info.width, height: info.height, bands: info.channels }
    } catch (error) { return { error: error.message } }
  }
  const read = await raw(open().removeAlpha().toColourspace("srgb"))
  const within = await open().resize({ width: 2400, height: 2400, fit: "inside", withoutEnlargement: true }).png({ compressionLevel: 0 }).toBuffer()
    .then(prepared => raw(sharp(prepared)), error => ({ error: error.message }))
  for (const [kind, { data, ...rest }] of Object.entries({ read, within })) {
    if (data) writeFileSync(join(folder, `${name}.${kind}`), data)
    told.push({ name, kind, ...rest })
  }
}
for (const [name, image] of Object.entries(files)) await keep(name, Buffer.isBuffer(image) ? image : await image.toBuffer())

// The profile is there, and it is not one.
const broken = await drawn(180, 140, 3).withIccProfile("p3").jpeg().toBuffer()
const profile = broken.indexOf("ICC_PROFILE")
broken.fill(0x41, profile + 14, profile + 300)
await keep("broken-profile.jpg", broken)
const jpeg = await drawn(300, 200, 3).jpeg().toBuffer()
await keep("half.jpg", jpeg.subarray(0, jpeg.length / 2))
const png = await drawn(300, 200, 3).png().toBuffer()
await keep("half.png", png.subarray(0, png.length / 2))
await keep("nothing.png", Buffer.from("this is not an image"))
await keep("start.png", png.subarray(0, 20))
await keep("too-large.png", await sharp({ create: { width: 8000, height: 5001, channels: 3, background: "white" } }).png().toBuffer())
await keep("most.png", await sharp({ create: { width: 20000, height: 2000, channels: 3, background: "white" } }).png().toBuffer())
await keep("too-wide.svg", svg(40_000, 90))
writeFileSync(join(folder, "told.json"), JSON.stringify(told))
