// The pages of a PDF of the steps are written after its magic number.
import { pathToFileURL } from "node:url"
import { spec } from "./tesseract.mjs"

export async function* pdfPages(data, options) {
  const { pages } = spec(data)
  const magic = Buffer.from([137, 80, 78, 71, 13, 10, 26, 10])
  let characters = 0
  for (const [index, [written, needsOCR, image]] of pages.entries()) {
    const text = typeof written === "number" ? "é".repeat(written) : written
    globalThis.calls.push(["pdf", index + 1, options.vision, options.ocr])
    const wanted = image && (options.vision || options.ocr)
    // The limit of the reader this stands for.
    characters += text.length
    if (characters > 2_000_000) {
      const { MemoryError } = await import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/contracts.js`).href)
      throw new MemoryError(422, "El PDF supera dos millones de caracteres; dividilo en documentos más pequeños")
    }
    yield { page: index + 1, count: pages.length, text, needsOCR, ...(wanted ? { image: Buffer.concat([magic, Buffer.from(JSON.stringify(image))]) } : {}) }
  }
}
