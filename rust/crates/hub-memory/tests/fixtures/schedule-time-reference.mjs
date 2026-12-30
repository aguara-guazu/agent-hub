// Answers each case of the JSON list in argv[2] with the wall-clock functions of 1.0.3.
import { readFileSync } from "node:fs"
import { pathToFileURL } from "node:url"

const { nextOccurrence, lastOccurrenceUpTo, graceDeadline, localIso } = await import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/schedules/schedule-time.js`).href)

const run = {
  next: ({ recurrence, after, zone, anchor }) => nextOccurrence(recurrence, after, zone, anchor ?? undefined),
  last: ({ recurrence, from, now, zone }) => lastOccurrenceUpTo(recurrence, from, now, zone),
  grace: ({ scheduled, policy, minutes, until, zone, next }) => {
    const deadline = graceDeadline(scheduled, { policy, minutes, until }, zone, next)
    return Number.isFinite(deadline) ? deadline : null
  },
  iso: ({ at, zone }) => localIso(at, zone),
}
process.stdout.write(JSON.stringify(JSON.parse(readFileSync(process.argv[2], "utf8")).map((entry) => run[entry.ask](entry))))
