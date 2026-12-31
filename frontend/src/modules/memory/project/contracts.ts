import { z } from "zod"

const day = z.iso.date().nullable()
const contract = z.object({
  id: z.uuid(), url: z.string(), title: z.string(), areas: z.array(z.string()),
  start: day, end: day, extension: day, closed: day,
})

/** The contracts of Notion that the assistants leave in the data of a project. */
export const projectContracts = z.object({ items: z.array(contract), verified_at: z.iso.datetime(), status: z.enum(["verified", "unavailable"]) })
