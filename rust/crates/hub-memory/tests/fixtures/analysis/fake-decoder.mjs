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
  if (spec.gaps) process.stderr.write(`[SWR @ 0x1f] ${spec.gaps} 12 audio samples\n`)
  const samples = new Float32Array(spec.audio.reduce((total, [count]) => total + count, 0))
  let from = 0
  // A segment with a seed is noise of that level, the same for the same seed and position.
  for (const [count, value, seed] of spec.audio) {
    if (seed === undefined) samples.fill(value, from, from + count)
    else for (let index = from; index < from + count; index++) samples[index] = (Math.imul(index + 1, 2654435761 + seed * 7919) >>> 30) & 1 ? value : -value
    from += count
  }
  writeFileSync(args.at(-1), Buffer.from(samples.buffer))
} else {
  if (spec.broken === "video") process.exit(1)
  const magic = Buffer.from([137, 80, 78, 71, 13, 10, 26, 10])
  spec.frames.forEach(([time, frame], index) => {
    writeFileSync(args.at(-1).replace("%06d", String(index + 1).padStart(6, "0")), Buffer.concat([magic, Buffer.from(JSON.stringify(frame))]))
    if (time !== null) process.stderr.write(`[Parsed_showinfo_2 @ 0x0] n: ${index} pts:  0 pts_time:${time} duration: 0\n`)
  })
}
