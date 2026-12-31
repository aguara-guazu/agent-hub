// `samples <memory> <folder>` makes files of every kind; `read <memory> <folder>` writes what 1.0.3 finds in them with the models of that memory.
import { Buffer } from "node:buffer"
import { execFileSync } from "node:child_process"
import { readdirSync, readFileSync, writeFileSync } from "node:fs"
import { createRequire } from "node:module"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const { REPOSITORY } = process.env
const load = path => import(pathToFileURL(`${REPOSITORY}/packages/memory/dist/${path}`).href)
const [mode, memory, folder] = process.argv.slice(2)
const place = name => join(folder, name)

const texts = [
  "The cost of the databases went up twelve percent in December.",
  "Conviene revisar las réplicas sin uso antes del 15/01.",
  "\u{1F680} fn main() { println!(\"hola\") }",
  `${"Un párrafo largo sobre la migración de los servicios. ".repeat(120)}`,
  "x",
]

async function samples() {
  const { MediaAssets } = await load("transcriptions/media-assets.js")
  const ffmpeg = await new MediaAssets(memory, "decoder").executable("ffmpeg")
  const encode = (...args) => execFileSync(ffmpeg, ["-nostdin", "-v", "error", "-y", ...args], { cwd: folder, stdio: "inherit" })
  const sharp = createRequire(`${REPOSITORY}/packages/memory/package.json`)("sharp")

  const line = (y, text, size = 30) => `<text x="40" y="${y}" font-family="Arial, Helvetica, DejaVu Sans, sans-serif" font-size="${size}">${text}</text>`
  const written = [line(70, "Report of the costs of December", 40), line(150, "The service of databases went up 12 %."), line(195, "The replicas without use can be removed."), line(300, "Next steps:"), line(345, "1. Turn off the test environments at night."), line(390, "2. Reserve capacity for one year.")].join("")
  const svg = (width, height, body) => Buffer.from(`<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}">${body}</svg>`)
  const page = sharp(svg(1000, 450, `<rect width="1000" height="450" fill="white"/>${written}`))
  const scene = sharp(svg(1600, 1200, `<defs><linearGradient id="g" x2="1" y2="1"><stop stop-color="#246"/><stop offset="1" stop-color="#fb6"/></linearGradient></defs><rect width="1600" height="1200" fill="url(#g)"/><circle cx="500" cy="700" r="260" fill="#d33"/><path d="M900 300l400 100-150 500z" fill="#3a5"/>`))
  await page.clone().png().toFile(place("page.png"))
  await sharp(svg(1000, 450, written)).png().toFile(place("transparent.png"))
  await scene.clone().withMetadata({ orientation: 6 }).jpeg({ quality: 82 }).toFile(place("turned.jpg"))
  await scene.clone().resize(731, 402, { fit: "fill" }).webp({ quality: 70 }).toFile(place("scene.webp"))
  await scene.clone().resize(800, 450, { fit: "cover" }).png().toFile(place("still.png"))

  const scan = await page.clone().resize(2000).jpeg({ quality: 88 }).toBuffer()
  // The words of the last line are apart only because of where each piece begins.
  const said = "BT /F 18 Tf 60 740 Td (Summary of the meeting) Tj 0 -30 Td (The team moves the service on Friday.) Tj"
    + " 0 -30 Td (They beha) Tj 78 0 Td (ve i) Tj 30 0 Td 5 Tc (na) Tj 28 0 Td 0 Tc ( fashion.) Tj"
    // A title with its letters far from each other.
    + " -136 -30 Td 5 Tc (Costs of the service) Tj 0 Tc ET"
  const objects = [
    "<</Type/Catalog/Pages 2 0 R>>", "<</Type/Pages/Kids[3 0 R 6 0 R]/Count 2>>",
    "<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Contents 4 0 R/Resources<</Font<</F 5 0 R>>>>>>", `<</Length ${said.length}>>stream\n${said}\nendstream`,
    "<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>",
    "<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Contents 7 0 R/Resources<</XObject<</I 8 0 R>>>>>>", "<</Length 34>>stream\nq 572 0 0 257.4 20 480 cm /I Do Q   \nendstream",
    [`<</Type/XObject/Subtype/Image/Width 2000/Height 900/ColorSpace/DeviceRGB/BitsPerComponent 8/Filter/DCTDecode/Length ${scan.length}>>stream\n`, scan, "\nendstream"],
  ]
  let pdf = Buffer.from("%PDF-1.4\n")
  const starts = objects.map((object, at) => {
    const start = pdf.length
    pdf = Buffer.concat([pdf, Buffer.from(`${at + 1} 0 obj\n`), ...[object].flat().map(part => Buffer.from(part)), Buffer.from("\nendobj\n")])
    return start
  })
  const table = starts.map(start => `${String(start).padStart(10, "0")} 00000 n \n`).join("")
  writeFileSync(place("document.pdf"), Buffer.concat([pdf, Buffer.from(`xref\n0 ${objects.length + 1}\n0000000000 65535 f \n${table}trailer<</Size ${objects.length + 1}/Root 1 0 R>>\nstartxref\n${pdf.length}\n%%EOF\n`)]))

  const speech = "Good morning. The migration of the databases is planned for Friday at nine. First we copy the data, and then we check that every service can read it."
  const answer = "Thank you. I will tell the team today, and I will turn off the old servers on Monday if nothing fails during the weekend."
  const say = (text, name) => {
    if (process.platform === "darwin") execFileSync("/usr/bin/say", ["-v", "Samantha", "-o", place(`${name}.aiff`), text])
    else if (process.platform === "win32") {
      const script = "Add-Type -AssemblyName System.Speech; $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; $s.SetOutputToWaveFile($env:SAID); $s.Speak($env:TEXT); $s.Dispose()"
      execFileSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script], { env: { ...process.env, SAID: place(`${name}.aiff`), TEXT: text } })
    } else execFileSync("espeak-ng", ["-v", "en-us", "-w", place(`${name}.aiff`), text])
  }
  say(speech, "first")
  say(answer, "second")
  // The second one is a deeper voice.
  const talk = "[0:a]aresample=48000,asplit[a][b];[1:a]aresample=48000,asetrate=38400,aresample=48000,atempo=1.15[c];aevalsrc=0:d=1.2:s=48000[s];[a][s][c][b]concat=n=4:v=0:a=1"
  encode("-i", "first.aiff", "-i", "second.aiff", "-filter_complex", talk, "-ac", "1", "talk.wav")
  encode("-i", "talk.wav", "-c:a", "libopus", "-b:a", "32k", "talk.webm")
  encode("-loop", "1", "-t", "6", "-i", "page.png", "-loop", "1", "-t", "7", "-i", "still.png", "-i", "talk.wav", "-filter_complex", "[0:v]scale=800:450,setsar=1,fps=10[a];[1:v]scale=800:450,setsar=1,fps=10[b];[a][b]concat=n=2:v=1:a=0", "-map", "2:a", "-shortest", "-pix_fmt", "yuv420p", "clip.mp4")
  encode("-i", "talk.wav", "-ac", "1", "-ar", "16000", "-f", "f32le", "talk.f32")
  encode("-f", "lavfi", "-i", "anoisesrc=d=5:a=0.02:s=7:r=16000", "-f", "f32le", "noise.f32")
}

async function read() {
  const [{ MediaRuntime }, { NativeEmbeddings }, { detectSpeech }, { diarize, voiceprint }] = await Promise.all(["transcriptions/media-runtime.js", "native-embeddings.js", "speech-detection.js", "diarization.js"].map(load))
  const runtime = new MediaRuntime(memory), text = new NativeEmbeddings(memory), { signal } = new AbortController()
  const settings = { pdf: true, ocr: true, transcription: true, vision: true, audio: true, language: "en", automatic: true }
  const found = { given: texts, texts: [await text.embed(texts, false), await text.embed(texts, true)], files: {}, tracks: {} }
  await text.close()
  const kinds = { png: "image/png", jpg: "image/jpeg", webp: "image/webp", pdf: "application/pdf", wav: "audio/wav", webm: "audio/webm", mp4: "video/mp4" }
  for (const filename of readdirSync(folder).sort()) {
    const kind = filename.split(".").at(-1)
    const mime = kinds[kind]
    if (mime) found.files[filename] = { mime, ...await runtime.process({ data: readFileSync(place(filename)), mime_type: mime, filename }, settings, signal, async () => {}) }
    if (kind !== "f32") continue
    const speech = await detectSpeech(runtime.diarization, place(filename), signal)
    found.tracks[filename] = {
      speech,
      heard: await diarize(runtime.diarization, place(filename), signal, speech),
      alone: await diarize(runtime.diarization, place(filename), signal),
      one: await voiceprint(runtime.diarization, place(filename), [[0.5, 6]], signal),
    }
  }
  await runtime.close()
  writeFileSync(place("read.json"), JSON.stringify(found))
}

await { samples, read }[mode]()
process.exit(0)
