/**
 * `fetch` de los upstreams HTTP: decide por destino qué encabezados viajan.
 *
 * El SDK usa el mismo `fetch` para el server MCP y para su servidor de autorización, y suma
 * los encabezados configurados a los dos. Además, al seguir una redirección a otro origen
 * `fetch` sólo quita `Authorization`, `Cookie` y `Proxy-Authorization`.
 *
 *   destino                                     configurados   credenciales
 *   mismo origen que el server                  viajan         viajan
 *   redirección de http a https, mismo host     viajan         se quitan
 *   otro host, otro puerto o de https a http    se quitan      se quitan
 *
 * En la primera petición a otro origen sólo se quitan los configurados: ahí `Authorization`
 * puede ser la autenticación del cliente OAuth. Lo quitado no vuelve en el resto de la cadena.
 * `mcp-session-id` viaja siempre: con un server que redirige, la sesión la emite el destino.
 */

import type { FetchLike } from "./resilient-fetch.js"

const MAX_REDIRECTS = 20
const REDIRECT_STATUS = new Set([301, 302, 303, 307, 308])
const CREDENTIAL_HEADERS = ["authorization", "cookie", "proxy-authorization"]
const BODY_HEADERS = ["content-type", "content-length", "content-encoding", "content-language", "content-location"]

type Hop = "same" | "upgrade" | "foreign"

function hopBetween(from: URL, to: URL): Hop {
  if (from.origin === to.origin) return "same"
  const upgrade = from.protocol === "http:" && to.protocol === "https:" && from.hostname === to.hostname && !from.port && !to.port
  return upgrade ? "upgrade" : "foreign"
}

/**
 * Quita los valores configurados y deja los propios de la petición. El SDK une los dos juegos por nombre
 * exacto: con distinta capitalización `Headers` los combina como `<configurado>, <propio>`.
 */
function dropConfigured(headers: Headers, configured: Headers): void {
  configured.forEach((value, name) => {
    const current = headers.get(name)
    if (current === value) headers.delete(name)
    else if (current?.startsWith(`${value}, `)) headers.set(name, current.slice(value.length + 2))
  })
}

/** `Headers` entrega los bytes de `Location` como latin1; `fetch` los lee como UTF-8 al redirigir. */
function decodeLocation(location: string): string {
  return /[^\x00-\x7f]/.test(location) ? Buffer.from(location, "latin1").toString("utf8") : location
}

export function createServerBoundFetch(server: URL, configuredHeaders: Record<string, string>): FetchLike {
  const configured = new Headers(configuredHeaders)
  return async (input, init = {}) => {
    let url = new URL(input)
    let method = (init.method ?? "GET").toUpperCase()
    let body = init.body
    const headers = new Headers(init.headers)
    if (hopBetween(server, url) === "foreign") dropConfigured(headers, configured)
    if (init.redirect && init.redirect !== "follow") return fetch(url, { ...init, headers })

    for (let redirects = 0; ; redirects += 1) {
      const response = await fetch(url, { ...init, method, headers, body: body ?? null, redirect: "manual" })
      const location = REDIRECT_STATUS.has(response.status) ? response.headers.get("location") : null
      if (location === null) return response
      await response.body?.cancel()
      if (redirects === MAX_REDIRECTS) throw new TypeError("upstream-fetch: demasiadas redirecciones")
      const next = new URL(decodeLocation(location), url)
      if (next.protocol !== "http:" && next.protocol !== "https:") throw new TypeError("upstream-fetch: redirección a un esquema no admitido")

      if (((response.status === 301 || response.status === 302) && method === "POST") || (response.status === 303 && method !== "GET" && method !== "HEAD")) {
        method = "GET"
        body = undefined
        for (const name of BODY_HEADERS) headers.delete(name)
      }
      const hop = hopBetween(url, next)
      if (hop !== "same") for (const name of CREDENTIAL_HEADERS) headers.delete(name)
      if (hop === "foreign") dropConfigured(headers, configured)
      url = next
    }
  }
}
