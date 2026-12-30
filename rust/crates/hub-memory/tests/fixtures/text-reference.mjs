// Cuts the transcripts and compares the names of argv[2] with the code of 1.0.3.
import { readFileSync } from "node:fs"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { parseTranscript, splitText } = await load("transcriptions/transcript.js")
const people = await load("projects/people.js")
const { jiraSiteUrl } = await load("connectors/jira-settings.js")

const { transcripts, names, sites } = JSON.parse(readFileSync(process.argv[2], "utf8"))
const answer = {
  transcripts: transcripts.map((text) => [parseTranscript(text), splitText(text, 40)]),
  names: names.map(([a, b, email, other]) => [people.normalizeName(a), people.nameTokens(a), people.isPlaceholderName(a), people.namesCompatible(a, b), people.namesRelated({ title: a, email }, { title: b, email: other })]),
  sites: sites.map((site) => jiraSiteUrl.safeParse(site).data ?? null),
}
process.stdout.write(JSON.stringify(answer), () => process.exit(0))
