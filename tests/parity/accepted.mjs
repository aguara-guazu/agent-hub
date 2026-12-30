/**
 * Differences from 1.0.1 accepted in encargos/F1.md. An entry allows one exact difference in one step;
 * anything else in that step, or the same difference elsewhere, fails the suite.
 */
export const ACCEPTED = [
  {
    step: "accepted: document nested beyond 1000 levels",
    why: "Rust answers `json_too_deep` for that document",
    holds: (left, right) => left.status === right.status && right.body?.result?.isError === true
      && JSON.stringify(right.body.result.content).includes("json_too_deep"),
  },
]

/** Accepted differences no step of this suite can show; if one appears, the suite fails. */
export const NOT_EXERCISED = {
  "`<|image|>`, `<|video|>`, `<|audio|>` in embeddings": "the sandbox runs without an embedding model or the memory worker",
  "OCR and PDF rendering of new files": "the sandbox runs without the memory worker",
  "`ts()` with inherited `new Date` forms": "no caller sends them",
  "`.ahb` verification with UTF-16 key order": "covered by the hub-store tests",
  "JSON syntax error text": "it does not leave the Hub",
  "`tools/list_changed` up to 1 s later": "notifications are not timed",
  "tool result without its `outputSchema`": "the fixture MCP server declares no output schema",
  "`SystemV/` zones and `America/Tijuana` before 1976": "covered by the hub-contracts differential tests",
  "`.ahb` names with compound components and non-object header": "no route takes an archive from the request",
}
