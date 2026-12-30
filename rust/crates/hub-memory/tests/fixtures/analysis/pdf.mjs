// The pages of a PDF of the steps are written after its magic number.
import { spec } from "./tesseract.mjs"

export async function* pdfPages(data, options) {
  const { pages } = spec(data)
  const magic = Buffer.from([137, 80, 78, 71, 13, 10, 26, 10])
  for (const [index, [text, needsOCR, image]] of pages.entries()) {
    globalThis.calls.push(["pdf", index + 1, options.vision, options.ocr])
    const wanted = image && (options.vision || options.ocr)
    yield { page: index + 1, count: pages.length, text, needsOCR, ...(wanted ? { image: Buffer.concat([magic, Buffer.from(JSON.stringify(image))]) } : {}) }
  }
}
