import { from, NIL } from "../session.mjs"

export default {
  id: "skills",
  async flows(s, ctx) {
    const skill = await s.http("create skill", "POST", "/api/catalog/skills", { body: { slug: "parity-skill", display_name: "Parity skill", description: "Synthetic parity fixture", body: "Read the synthetic fixture." }, expect: 201 })
    ctx.skill = from(skill, data => data.id)
    const second = await s.http("create second skill", "POST", "/api/catalog/skills", { body: { slug: "parity-second", display_name: "Parity second", description: "Another one", body: "Second." }, expect: 201 })
    const path = suffix => side => `/api/catalog/skills/${ctx.skill(side)}${suffix}`
    await s.http("update skill", "PATCH", path(""), { body: { description: "Updated description" }, expect: 200 })
    await s.http("read after update", "GET", "/api/catalog/skills", { expect: 200 })
    const zip = await s.both(hub => hub.request("GET", `/api/catalog/skills/${ctx.skill(hub.label)}/zip`))
    await s.http("download zip", "GET", path("/zip"), { expect: 200 })
    await s.http("import zip", "POST", "/api/catalog/skills/import?slug=parity-imported&display_name=Imported", { body: side => zip[side].raw, headers: { "content-type": "application/zip" } })
    await s.http("read after import", "GET", "/api/catalog/skills", { expect: 200 })
    await s.http("delete skill", "DELETE", side => `/api/catalog/skills/${second[side].id}`, { expect: 204 })
    await s.http("read after delete", "GET", "/api/catalog/skills", { expect: 200 })
    await s.http("restore skill", "POST", side => `/api/catalog/skills/${second[side].id}/restore`, { body: {}, expect: 200 })
    await s.http("read after restore", "GET", "/api/catalog/skills", { expect: 200 })
    await s.tool("skill reference", "skill_reference", { section: "memory-tools" }, { error: false })
    await s.tool("skill reference validation", "skill_reference", { section: "nothing" }, { error: true })
    await s.http("duplicate slug", "POST", "/api/catalog/skills", { body: { slug: "parity-skill", display_name: "Duplicate" }, expect: 409 })
    await s.http("validation", "POST", "/api/catalog/skills", { body: { slug: "bad" }, expect: 422 })
    await s.http("missing skill", "PATCH", `/api/catalog/skills/${NIL}`, { body: {}, expect: 404 })
    await s.http("denied without token", "GET", "/api/catalog/skills", { auth: "none", expect: 401 })
  },
  async reads(s, ctx) {
    await s.http("skills", "GET", "/api/catalog/skills", { expect: 200 })
    await s.http("zip", "GET", side => `/api/catalog/skills/${ctx.skill(side)}/zip`, { expect: 200 })
  },
  probe: { method: "GET", path: "/api/catalog/skills" },
  tool: ["skill_reference", { section: "memory-tools" }],
}
