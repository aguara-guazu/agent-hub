// Regenerates assets/ from the built TypeScript sources: run `npm run build` first.
import { createHash } from "node:crypto";
import { copyFileSync, writeFileSync } from "node:fs";

const dist = new URL("../../../../packages/memory/dist/", import.meta.url);
const assets = new URL("../assets/", import.meta.url);
const { migrations } = await import(new URL("migrations.js", dist));
writeFileSync(new URL("migrations.json", assets), JSON.stringify(migrations));
copyFileSync(new URL("fresh-schema.json", dist), new URL("fresh-schema.json", assets));
process.stdout.write(`${migrations.length} ${createHash("sha256").update(JSON.stringify(migrations)).digest("hex")}\n`);
