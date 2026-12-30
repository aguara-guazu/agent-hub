#!/usr/bin/env node
// Stands for ffprobe and ffmpeg: the input file carries after its magic number what each one finds.
import { appendFileSync, readFileSync, writeFileSync } from "node:fs"
import { dirname, join } from "node:path"

const args = process.argv.slice(2)
const probing = args.includes("-show_format")
const input = probing ? args.at(-1) : args[args.indexOf("-i") + 1]
const data = readFileSync(input)
const spec = JSON.parse(data.subarray(data.indexOf("{")).toString("utf8"))
const folder = dirname(input)
appendFileSync(join(import.meta.dirname, "decoder.log"), JSON.stringify(args.map((value) => value.replace(folder, "<folder>"))) + "\n")

if (probing) process.stdout.write(JSON.stringify(spec.probe))
else if (args.includes("0:a:0")) {
  if (spec.broken === "audio") process.exit(1)
  const samples = new Float32Array(spec.audio.reduce((total, [count]) => total + count, 0))
  let from = 0
  for (const [count, value] of spec.audio) samples.fill(value, from, (from += count))
  writeFileSync(args.at(-1), Buffer.from(samples.buffer))
} else {
  if (spec.broken === "video") process.exit(1)
  const magic = Buffer.from([137, 80, 78, 71, 13, 10, 26, 10])
  spec.frames.forEach(([time, frame], index) => {
    writeFileSync(args.at(-1).replace("%06d", String(index + 1).padStart(6, "0")), Buffer.concat([magic, Buffer.from(JSON.stringify(frame))]))
    if (time !== null) process.stderr.write(`[Parsed_showinfo_2 @ 0x0] n: ${index} pts:  0 pts_time:${time} duration: 0\n`)
  })
}
