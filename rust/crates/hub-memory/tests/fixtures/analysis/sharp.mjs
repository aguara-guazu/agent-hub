// Keeps the image as it is and tells the size it says it has.
import { spec } from "./tesseract.mjs"

export default function sharp(data) {
  const chain = {
    rotate: () => chain, resize: () => chain, png: () => chain,
    toBuffer: async () => data,
    metadata: async () => spec(data),
  }
  return chain
}
