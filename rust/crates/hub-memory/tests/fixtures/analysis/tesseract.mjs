// The OCR of the steps: an image says after its magic number what is read in it.
export const OEM = { LSTM_ONLY: 1 }
export const spec = (data) => JSON.parse(Buffer.from(data).subarray(Buffer.from(data).indexOf("{")).toString("utf8"))
export async function createWorker() {
  return {
    async recognize(data) {
      globalThis.calls.push(["ocr", data.length])
      const { meanwhile } = spec(data)
      if (meanwhile) await globalThis.db.query(meanwhile)
      const { paragraphs = null, text = "", confidence = 0 } = spec(data)
      return { data: { blocks: paragraphs && paragraphs.length ? [{ paragraphs: paragraphs.map(([words, sure, x0, y0, x1, y1]) => ({ text: words, confidence: sure, bbox: { x0, y0, x1, y1 } })) }] : [], text, confidence } }
    },
    async terminate() {},
  }
}
