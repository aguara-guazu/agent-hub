import { spawnSync } from "node:child_process"
import { randomBytes, randomUUID } from "node:crypto"
import { lstatSync, mkdirSync } from "node:fs"
import { join } from "node:path"
import type { Vault } from "./config.js"
import { acquireFileLockSync } from "./file-lock.js"

const SERVICE = "agenthub-backup-auth"
const ACCOUNT = "backup-auth"
const PREVIOUS_ACCOUNT = "backup-auth-previous"
const TARGET = `${SERVICE}/${ACCOUNT}`
const PREVIOUS_TARGET = `${SERVICE}/${PREVIOUS_ACCOUNT}`
const KEY_TEXT = /^[A-Za-z0-9_-]{43}$/
const ENVELOPE = /^v1\.([A-Za-z0-9_-]{1,64})\.([A-Za-z0-9_-]{43})$/
const COMMAND_TIMEOUT_MS = 10_000

export interface BackupAuthKey {
  key: Buffer
  generation: string
}

type KeychainRead = { status: "ok"; value: string } | { status: "absent" } | { status: "error"; error: unknown }

const WINDOWS_READ = `$ErrorActionPreference='Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class AgentHubBackupCredential {
  [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
  struct CREDENTIAL { public int Flags; public int Type; public string TargetName; public string Comment; public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten; public int CredentialBlobSize; public IntPtr CredentialBlob; public int Persist; public int AttributeCount; public IntPtr Attributes; public string TargetAlias; public string UserName; }
  [DllImport("advapi32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool CredReadW(string target, int type, int flags, out IntPtr credential);
  [DllImport("advapi32.dll")] static extern void CredFree(IntPtr credential);
  public static string Read(string target, out int error) {
    IntPtr pointer;
    if (!CredReadW(target, 1, 0, out pointer)) { error = Marshal.GetLastWin32Error(); return null; }
    error = 0;
    try { CREDENTIAL c = (CREDENTIAL)Marshal.PtrToStructure(pointer, typeof(CREDENTIAL)); return c.CredentialBlobSize == 0 ? "" : Marshal.PtrToStringUni(c.CredentialBlob, c.CredentialBlobSize / 2); }
    finally { CredFree(pointer); }
  }
}
'@
$errorCode = 0
$value=[AgentHubBackupCredential]::Read($env:AGENTHUB_BACKUP_TARGET, [ref]$errorCode)
if ($null -eq $value) { if ($errorCode -eq 1168) { exit 2 }; [Console]::Error.WriteLine("CredReadW failed: $errorCode"); exit 3 }
[Console]::OutputEncoding=[System.Text.Encoding]::UTF8
[Console]::Out.Write($value)`

const WINDOWS_WRITE = `$ErrorActionPreference='Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class AgentHubBackupCredential {
  [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
  struct CREDENTIAL { public int Flags; public int Type; public string TargetName; public string Comment; public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten; public int CredentialBlobSize; public IntPtr CredentialBlob; public int Persist; public int AttributeCount; public IntPtr Attributes; public string TargetAlias; public string UserName; }
  [DllImport("advapi32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool CredWriteW(ref CREDENTIAL credential, int flags);
  public static bool Write(string target, string user, string secret) {
    CREDENTIAL c = new CREDENTIAL();
    c.Type = 1; c.TargetName = target; c.UserName = user; c.Persist = 2;
    c.CredentialBlob = Marshal.StringToCoTaskMemUni(secret);
    c.CredentialBlobSize = (uint)System.Text.Encoding.Unicode.GetByteCount(secret);
    try { return CredWriteW(ref c, 0); } finally { Marshal.ZeroFreeCoTaskMemUnicode(c.CredentialBlob); }
  }
}
'@
$secret=[Environment]::GetEnvironmentVariable('AGENTHUB_BACKUP_SECRET')
$target=[Environment]::GetEnvironmentVariable('AGENTHUB_BACKUP_TARGET')
$user=[Environment]::GetEnvironmentVariable('AGENTHUB_BACKUP_ACCOUNT')
if (-not [AgentHubBackupCredential]::Write($target,$user,$secret)) { exit 1 }`

function powershell(script: string, env: NodeJS.ProcessEnv): ReturnType<typeof spawnSync> {
  const exe = `${process.env.SystemRoot || "C:\\Windows"}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe`
  return spawnSync(exe, ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", Buffer.from(script, "utf16le").toString("base64")], {
    encoding: "utf8", windowsHide: true, timeout: 20_000, env: { ...process.env, ...env },
  })
}

function keychainRead(account: string): KeychainRead {
  if (process.platform === "darwin") {
    const result = spawnSync("security", ["find-generic-password", "-s", SERVICE, "-a", account, "-w"], { encoding: "utf8", timeout: COMMAND_TIMEOUT_MS })
    if (result.error) return { status: "error", error: result.error }
    if (result.status === 0) return { status: "ok", value: result.stdout.replace(/\n$/, "") }
    if (result.status === 44 || /could not be found|item could not be found/i.test(result.stderr ?? "")) return { status: "absent" }
    return { status: "error", error: new Error(`backup_keychain_read_failed:${result.status ?? result.signal ?? "unknown"}`) }
  }
  if (process.platform === "linux") {
    const result = spawnSync("secret-tool", ["lookup", "service", SERVICE, "account", account], { encoding: "utf8", timeout: COMMAND_TIMEOUT_MS })
    if (result.error) return { status: "error", error: result.error }
    if (result.status === 0) return { status: "ok", value: result.stdout.replace(/\n$/, "") }
    if (result.status === 1 && !(result.stderr ?? "").trim()) return { status: "absent" }
    return { status: "error", error: new Error(`backup_keychain_read_failed:${result.status ?? result.signal ?? "unknown"}`) }
  }
  const target = account === ACCOUNT ? TARGET : PREVIOUS_TARGET
  const result = powershell(WINDOWS_READ, { AGENTHUB_BACKUP_TARGET: target })
  if (result.error) return { status: "error", error: result.error }
  if (result.status === 0) return { status: "ok", value: String(result.stdout).replace(/^\uFEFF/, "") }
  if (result.status === 2) return { status: "absent" }
  return { status: "error", error: new Error(`backup_keychain_read_failed:${result.status ?? result.signal ?? "unknown"}`) }
}

function keychainWrite(account: string, value: string, exclusive: boolean): void {
  if (exclusive) {
    const existing = keychainRead(account)
    if (existing.status === "ok") throw new Error("backup_keychain_write_failed")
    if (existing.status === "error") throw new Error("backup_auth_key_unavailable")
  }
  if (process.platform === "darwin") {
    const command = `${exclusive ? "add-generic-password" : "add-generic-password -U"} -s ${SERVICE} -a ${account} -w ${value}\n`
    const result = spawnSync("security", ["-i"], { input: command, encoding: "utf8", timeout: COMMAND_TIMEOUT_MS })
    if (result.error || result.status !== 0) throw new Error("backup_keychain_write_failed")
    return
  }
  if (process.platform === "linux") {
    const result = spawnSync("secret-tool", ["store", "--label=Agent Hub backup key", "service", SERVICE, "account", account], { input: value, encoding: "utf8", timeout: COMMAND_TIMEOUT_MS })
    if (result.error || result.status !== 0) throw new Error("backup_keychain_write_failed")
    return
  }
  const target = account === ACCOUNT ? TARGET : PREVIOUS_TARGET
  const result = powershell(WINDOWS_WRITE, { AGENTHUB_BACKUP_TARGET: target, AGENTHUB_BACKUP_ACCOUNT: account, AGENTHUB_BACKUP_SECRET: value })
  if (result.error || result.status !== 0) throw new Error("backup_keychain_write_failed")
}

function encodeEnvelope(key: BackupAuthKey): string {
  return `v1.${key.generation}.${key.key.toString("base64url")}`
}

function decodeEnvelope(value: string): BackupAuthKey | null {
  if (KEY_TEXT.test(value)) return { key: Buffer.from(value, "base64url"), generation: "legacy" }
  const match = ENVELOPE.exec(value)
  if (!match) return null
  const key = Buffer.from(match[2]!, "base64url")
  return key.length === 32 ? { key, generation: match[1]! } : null
}

function encodePrevious(keys: BackupAuthKey[]): string {
  const payload = keys.map(item => ({ generation: item.generation, key: item.key.toString("base64url") }))
  return `v1p.${Buffer.from(JSON.stringify(payload), "utf8").toString("base64url")}`
}

function decodePrevious(value: string): BackupAuthKey[] | null {
  if (!value.startsWith("v1p.")) return null
  try {
    const parsed = JSON.parse(Buffer.from(value.slice(4), "base64url").toString("utf8")) as unknown
    if (!Array.isArray(parsed)) return null
    const keys: BackupAuthKey[] = []
    for (const item of parsed) {
      if (!item || typeof item !== "object") return null
      const { generation, key } = item as { generation?: unknown; key?: unknown }
      if (typeof generation !== "string" || !/^[A-Za-z0-9_-]{1,64}$/.test(generation) || typeof key !== "string" || !KEY_TEXT.test(key)) return null
      const bytes = Buffer.from(key, "base64url")
      if (bytes.length !== 32) return null
      keys.push({ generation, key: bytes })
    }
    return keys
  } catch {
    return null
  }
}

function readKey(account: string): BackupAuthKey | null {
  const result = keychainRead(account)
  if (result.status === "error") throw new Error("backup_auth_key_unavailable")
  if (result.status === "absent") return null
  const decoded = decodeEnvelope(result.value)
  if (!decoded) throw new Error("backup_auth_key_corrupt")
  return decoded
}

function readPrevious(): BackupAuthKey[] {
  const result = keychainRead(PREVIOUS_ACCOUNT)
  if (result.status === "error") throw new Error("backup_auth_key_unavailable")
  if (result.status === "absent") return []
  const decoded = decodePrevious(result.value)
  if (!decoded) throw new Error("backup_auth_key_corrupt")
  return decoded
}

function readLegacy(vault: Vault): Buffer | null {
  const legacy = vault.read<{ key?: string }>("backup-auth-key")
  if (!legacy?.key) return null
  if (!KEY_TEXT.test(legacy.key)) throw new Error("backup_auth_key_corrupt")
  const key = Buffer.from(legacy.key, "base64url")
  if (key.length !== 32) throw new Error("backup_auth_key_corrupt")
  return key
}

function envKey(): BackupAuthKey | null {
  const fromEnv = process.env.AGENTHUB_BACKUP_AUTH_KEY?.trim()
  if (!fromEnv) return null
  if (!KEY_TEXT.test(fromEnv)) throw new Error("backup_auth_key_invalid")
  const key = Buffer.from(fromEnv, "base64url")
  if (key.length !== 32) throw new Error("backup_auth_key_invalid")
  return { key, generation: "env" }
}

function sameKey(a: BackupAuthKey, b: BackupAuthKey): boolean {
  return a.key.length === b.key.length && a.key.equals(b.key)
}

function sameKeyList(a: BackupAuthKey[], b: BackupAuthKey[]): boolean {
  if (a.length !== b.length) return false
  const remaining = [...b]
  for (const item of a) {
    const index = remaining.findIndex(other => other.generation === item.generation && sameKey(other, item))
    if (index < 0) return false
    remaining.splice(index, 1)
  }
  return remaining.length === 0
}

function withKeychainLock<T>(vault: Vault, action: () => T): T {
  const release = acquireFileLockSync(join(vault.directory, ".backup-auth.lock"), { timeoutMs: 30_000 })
  try { return action() } finally { release() }
}

function uniqueKeys(keys: BackupAuthKey[]): BackupAuthKey[] {
  const result: BackupAuthKey[] = []
  for (const key of keys) if (!result.some(existing => existing.generation === key.generation && sameKey(existing, key))) result.push(key)
  return result
}

function verifyWrite(account: string, expected: BackupAuthKey): void {
  const stored = readKey(account)
  if (!stored || stored.generation !== expected.generation || !sameKey(stored, expected)) throw new Error("backup_keychain_write_failed")
}

function migrateLegacy(vault: Vault, legacy: Buffer): BackupAuthKey {
  const migrated: BackupAuthKey = { key: legacy, generation: randomUUID() }
  keychainWrite(ACCOUNT, encodeEnvelope(migrated), true)
  verifyWrite(ACCOUNT, migrated)
  vault.delete("backup-auth-key")
  if (vault.has("backup-auth-key")) throw new Error("backup_auth_key_migration_failed")
  return migrated
}

/** Current signing key. Never signs with a plaintext legacy Vault key. */
function backupAuthKeyLocked(vault: Vault, create: boolean): BackupAuthKey | null {
  const current = readKey(ACCOUNT)
  const legacy = readLegacy(vault)
  if (current) {
    if (legacy && create) {
      // Finish an interrupted migration before signing; never leave the old plaintext key behind.
      const previous = readPrevious()
      if (!previous.some(item => item.generation === "legacy" && sameKey(item, { key: legacy, generation: "legacy" }))) {
        const next = uniqueKeys([...previous, { key: legacy, generation: "legacy" }])
        keychainWrite(PREVIOUS_ACCOUNT, encodePrevious(next), false)
        if (!sameKeyList(readPrevious(), next)) throw new Error("backup_auth_key_migration_failed")
      }
      vault.delete("backup-auth-key")
      if (vault.has("backup-auth-key")) throw new Error("backup_auth_key_migration_failed")
    }
    return current
  }
  if (legacy) {
    if (!create) return { key: legacy, generation: "legacy" }
    return migrateLegacy(vault, legacy)
  }
  if (!create) return null
  const created: BackupAuthKey = { key: randomBytes(32), generation: randomUUID() }
  keychainWrite(ACCOUNT, encodeEnvelope(created), true)
  verifyWrite(ACCOUNT, created)
  return created
}

const LOCAL_KEY = "backup-auth-linux"

// Called under .backup-auth.lock. Never export a keychain key into the profile.
// The local generation is sticky, even if a later session unlocks Secret Service.
function linuxKey(vault: Vault, create: boolean): BackupAuthKey | null {
  const directory = join(vault.directory, "secrets")
  const file = join(directory, LOCAL_KEY + ".json")
  try {
    if (create) mkdirSync(directory, { recursive: true, mode: 0o700 })
    const entry = lstatSync(file, { throwIfNoEntry: false })
    if (!entry && !create) return null
    const parent = lstatSync(directory)
    if (!parent.isDirectory() || parent.uid !== process.geteuid?.() || (parent.mode & 0o077)) throw new Error()
    if (!entry) {
      const generated = { generation: "local_" + randomUUID(), key: randomBytes(32) }
      vault.save(LOCAL_KEY, encodeEnvelope(generated))
    } else if (!entry.isFile() || entry.nlink !== 1 || entry.uid !== parent.uid || (entry.mode & 0o077)) throw new Error()
    const value = vault.read<string>(LOCAL_KEY)
    const local = typeof value === "string" && decodeEnvelope(value)
    if (!local || !local.generation.startsWith("local_")) throw new Error()
    return local
  } catch { throw new Error("backup_local_key_unavailable") }
}

export function backupAuthKey(vault: Vault, create: boolean): BackupAuthKey | null {
  const env = envKey()
  if (env) return env
  return withKeychainLock(vault, () => {
    if (process.platform !== "linux") return backupAuthKeyLocked(vault, create)
    const local = linuxKey(vault, false)
    if (local) return local
    try { return backupAuthKeyLocked(vault, create) } catch (error) {
      if (!(error instanceof Error) || !["backup_auth_key_unavailable", "backup_keychain_write_failed"].includes(error.message)) throw error
      return linuxKey(vault, create)
    }
  })
}

/** Every key that can verify an existing snapshot, newest first. */
function backupAuthKeysLocked(vault: Vault): BackupAuthKey[] {
  const keys: BackupAuthKey[] = []
  const current = readKey(ACCOUNT)
  if (current) keys.push(current)
  keys.push(...readPrevious())
  const legacy = readLegacy(vault)
  if (legacy) keys.push({ key: legacy, generation: "legacy" })
  return uniqueKeys(keys)
}

export function backupAuthKeys(vault: Vault, generation?: string): BackupAuthKey[] {
  if (generation === "env" || !generation) {
    const env = envKey()
    if (env) return [env]
    if (generation === "env") return []
  }
  return withKeychainLock(vault, () => {
    if (generation?.startsWith("local_")) {
      const local = linuxKey(vault, false)
      return local ? [local] : []
    }
    const local = !generation && process.platform === "linux" ? linuxKey(vault, false) : null
    if (!local) return backupAuthKeysLocked(vault)
    try { return [local, ...backupAuthKeysLocked(vault)] } catch (error) {
      if (error instanceof Error && error.message === "backup_auth_key_unavailable") return [local]
      throw error
    }
  })
}

/** Rotates the signing key while keeping prior generations available for verification. */
function rotateBackupAuthKeyLocked(): BackupAuthKey {
  const current = readKey(ACCOUNT)
  if (!current) throw new Error("backup_auth_key_unavailable")
  const previous = readPrevious()
  const nextPrevious = uniqueKeys([...previous, current])
  keychainWrite(PREVIOUS_ACCOUNT, encodePrevious(nextPrevious), false)
  const storedPrevious = readPrevious()
  if (!sameKeyList(storedPrevious, nextPrevious)) throw new Error("backup_keychain_write_failed")
  const created: BackupAuthKey = { key: randomBytes(32), generation: randomUUID() }
  keychainWrite(ACCOUNT, encodeEnvelope(created), false)
  verifyWrite(ACCOUNT, created)
  return created
}

export function rotateBackupAuthKey(vault: Vault): BackupAuthKey {
  return withKeychainLock(vault, () => rotateBackupAuthKeyLocked())
}
