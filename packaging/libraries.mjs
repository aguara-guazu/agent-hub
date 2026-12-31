/**
 * The native libraries of the local models. Those of npm come with the integrity of `package-lock.json`; the
 * one of PDF is published apart, and its hash is here.
 */
import { Buffer } from "node:buffer"
import { execFileSync } from "node:child_process"
import { createHash } from "node:crypto"
import { copyFileSync, cpSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { basename, dirname, join } from "node:path"

const PDFIUM = "https://github.com/bblanchon/pdfium-binaries/releases/download/chromium%2F8244"
const PDFIUM_SHA256 = {
  "linux-arm64": "b9337879acbcac2d0369d7ff4b8d55a8bb6a32bfa1a77736743bcb5c2c64bfda",
  "linux-x64": "ad5d71bf468039425f6022ddcb1e4e30059dba4f5b72c65a22cd1f9b4d9aff44",
  "mac-arm64": "507d694c4da611fd9209459644ec85742db0f134baed0fd547f349fa55b334e7",
  "win-arm64": "37347f9f655fcf70ffcd2c90c1c09a929d6749c46fb6d371363f1aa82eca0a42",
  "win-x64": "10b05c6add7e0cdc5d675321b794215356c3ec48bff410c673d62a83538b798b",
}

async function pdfium(platform, arch, folder) {
  const name = `${{ darwin: "mac", linux: "linux", win32: "win" }[platform]}-${arch}`
  const answer = await globalThis.fetch(`${PDFIUM}/pdfium-${name}.tgz`)
  if (!answer.ok) throw new Error(`pdfium: HTTP ${answer.status}`)
  const archive = Buffer.from(await answer.arrayBuffer())
  const found = createHash("sha256").update(archive).digest("hex")
  if (found !== PDFIUM_SHA256[name]) throw new Error(`pdfium-${name}.tgz: ${found}`)
  const library = { darwin: "lib/libpdfium.dylib", linux: "lib/libpdfium.so", win32: "bin/pdfium.dll" }[platform]
  const temporary = mkdtempSync(join(tmpdir(), "pdfium-"))
  try {
    writeFileSync(join(temporary, "pdfium.tgz"), archive)
    execFileSync("tar", ["-xzf", "pdfium.tgz", library, "LICENSE", "licenses"], { cwd: temporary, stdio: "inherit" })
    copyFileSync(join(temporary, library), join(folder, basename(library)))
    cpSync(join(temporary, "licenses"), join(folder, "licenses", "pdfium"), { recursive: true })
    copyFileSync(join(temporary, "LICENSE"), join(folder, "licenses", "pdfium", "pdfium-binaries.txt"))
  } finally {
    rmSync(temporary, { recursive: true })
  }
}

/** The library of the images, with the names of what it is made of and their licenses. */
function images(packages, platform, arch, folder) {
  const [name, library] = {
    darwin: [`sharp-libvips-darwin-${arch}`, "libvips-cpp.8.18.7.dylib"],
    linux: [`sharp-libvips-linux-${arch}`, "libvips-cpp.so.8.18.7"],
    win32: [`sharp-win32-${arch}`, "libvips-42.dll"],
  }[platform]
  const own = join(packages, "@img", name)
  copyFileSync(join(own, "lib", library), join(folder, library))
  const licenses = join(folder, "licenses", "libvips")
  mkdirSync(licenses, { recursive: true })
  for (const file of ["README.md", "versions.json"]) copyFileSync(join(own, file), join(licenses, file))
}

/** The one of the voices has a folder of its own, because it comes with another version of the ONNX runtime. */
function voices(packages, platform, arch, folder) {
  const own = join(packages, `sherpa-onnx-${platform === "win32" ? "win" : platform}-${arch}`)
  const names = {
    darwin: ["libonnxruntime.dylib", "libsherpa-onnx-c-api.dylib"],
    linux: ["libonnxruntime.so", "libsherpa-onnx-c-api.so"],
    win32: ["onnxruntime.dll", "sherpa-onnx-c-api.dll"],
  }[platform]
  mkdirSync(join(folder, "voices"), { recursive: true })
  for (const name of names) copyFileSync(join(own, name), join(folder, "voices", name))
}

/** Leaves in `folder` what `agenthub-infer` loads. */
export async function libraries({ root, platform, arch, folder }) {
  const packages = join(root, "node_modules")
  mkdirSync(folder, { recursive: true })
  const runtime = { darwin: "libonnxruntime.1.30.0.dylib", linux: "libonnxruntime.so.1", win32: "onnxruntime.dll" }[platform]
  copyFileSync(join(packages, "onnxruntime-node", "bin", "napi-v6", platform, arch, runtime), join(folder, runtime))
  images(packages, platform, arch, folder)
  voices(packages, platform, arch, folder)
  await pdfium(platform, arch, folder)
  cpSync(join(root, "packaging", "licenses"), join(folder, "licenses"), { recursive: true })
}

/**
 * The runtime of Visual C++ next to the programs: they and these libraries need it, and a Windows just installed may
 * not have it.
 */
export function visualCRuntime({ arch, folder }) {
  const where = join(process.env["ProgramFiles(x86)"], "Microsoft Visual Studio", "Installer", "vswhere.exe")
  const pattern = `VC\\Redist\\MSVC\\**\\${arch}\\Microsoft.VC*.CRT\\vcruntime140.dll`
  const found = execFileSync(where, ["-latest", "-products", "*", "-find", pattern], { encoding: "utf8" })
  const path = found.split(/\r?\n/).filter(line => line && !/onecore|debug/i.test(line)).at(-1)
  if (!path) throw new Error("The runtime of Visual C++ is not in Visual Studio")
  for (const name of readdirSync(dirname(path))) if (name.toLowerCase().endsWith(".dll")) copyFileSync(join(dirname(path), name), join(folder, name))
}
