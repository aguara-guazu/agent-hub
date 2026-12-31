import { rmSync } from "node:fs"

// `rust/target` is of cargo, and `cargo clean` empties it.
for (const folder of ["frontend/dist", "frontend/tsconfig.tsbuildinfo", "release"]) rmSync(folder, { recursive: true, force: true })
