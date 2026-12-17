import { createRequire } from "node:module"

const require = createRequire(import.meta.url)
process.env.ORT_DISABLE_TELEMETRY = "1"
export default require("onnxruntime-node")
