// Preload for a Node reference hub: records every route Fastify registers, including generated ones.
import diagnostics from "node:diagnostics_channel"
import { appendFileSync } from "node:fs"

diagnostics.subscribe("fastify.initialization", ({ fastify }) => {
  fastify.addHook("onRoute", route => {
    for (const method of [route.method].flat()) appendFileSync(process.env.PARITY_ROUTE_LOG, `${method} ${route.url}\n`)
  })
})
