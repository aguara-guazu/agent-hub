import { spawnSync } from "node:child_process"
import { randomBytes } from "node:crypto"
import type { Vault } from "./config.js"

const SERVICE = "agenthub-backup-auth"
const ACCOUNT = "backup-auth"
const TARGET = `${SERVICE}/${ACCOUNT}`
const WINDOWS_READ = `$ErrorActionPreference='Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class AgentHubBackupCredential {
  [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
  struct CREDENTIAL { public int Flags; public int Type; public string TargetName; public string Comment; public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten; public int CredentialBlobSize; public IntPtr CredentialBlob; public int Persist; public int AttributeCount; public IntPtr Attributes; public string TargetAlias; public string UserName; }
  [DllImport("advapi32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool CredReadW(string target, int type, int flags, out IntPtr credential);
  [DllImport("advapi32.dll")] static extern void CredFree(IntPtr credential);
  public static string Read(string target) {
    IntPtr pointer;
    if (!CredReadW(target, 1, 0, out pointer)) return null;
    try { CREDENTIAL c = (CREDENTIAL)Marshal.PtrToStructure(pointer, typeof(CREDENTIAL)); return c.CredentialBlobSize == 0 ? "" : Marshal.PtrToStringUni(c.CredentialBlob, c.CredentialBlobSize / 2); }
    finally { CredFree(pointer); }
  }
}
'@
$value=[AgentHubBackupCredential]::Read($env:AGENTHUB_BACKUP_TARGET)
if ($null -eq $value) { exit 2 }
[Console]::OutputEncoding=[System.Text.Encoding]::UTF8
[Console]::Out.Write($value)`

function keychainRead(): string | null {
  if (process.platform === "darwin") {
    const result = spawnSync("security", ["find-generic-password", "-s", SERVICE, "-a", ACCOUNT, "-w"], { encoding: "utf8" })
    return result.status === 0 ? result.stdout.replace(/\n$/, "") : null
  }
  if (process.platform === "linux") {
    const result = spawnSync("secret-tool", ["lookup", "service", SERVICE, "account", ACCOUNT], { encoding: "utf8" })
    return result.status === 0 && result.stdout ? result.stdout.replace(/\n$/, "") : null
  }
  const powershell = `${process.env.SystemRoot || "C:\\Windows"}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe`
  const result = spawnSync(powershell, ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", Buffer.from(WINDOWS_READ, "utf16le").toString("base64")], {
    encoding: "utf8", windowsHide: true, timeout: 20_000, env: { ...process.env, AGENTHUB_BACKUP_TARGET: TARGET },
  })
  if (result.status === 0) return result.stdout.replace(/^\uFEFF/, "")
  if (result.status === 2) return null
  throw new Error(`backup_keychain_read_failed:${result.status ?? result.signal ?? "unknown"}`)
}

function keychainWrite(key: string): void {
  if (process.platform === "darwin") {
    const result = spawnSync("security", ["add-generic-password", "-U", "-s", SERVICE, "-a", ACCOUNT, "-w", key], { encoding: "utf8" })
    if (result.status !== 0) throw new Error("backup_keychain_write_failed")
    return
  }
  if (process.platform === "linux") {
    const result = spawnSync("secret-tool", ["store", "--label=Agent Hub backup key", "service", SERVICE, "account", ACCOUNT], { input: key, encoding: "utf8" })
    if (result.status !== 0) throw new Error("backup_keychain_write_failed")
    return
  }
  const result = spawnSync("cmdkey", [`/generic:${TARGET}`, "/user:backup-auth", `/pass:${key}`], { encoding: "utf8", windowsHide: true })
  if (result.status !== 0) throw new Error("backup_keychain_write_failed")
}

/** Reads the backup HMAC key from the OS credential store, migrating the legacy plaintext Vault entry. */
export function backupAuthKey(vault: Vault, create: boolean): Buffer | null {
  const fromEnv = process.env.AGENTHUB_BACKUP_AUTH_KEY?.trim()
  if (fromEnv) {
    const key = Buffer.from(fromEnv, "base64url")
    if (key.length !== 32) throw new Error("backup_auth_key_invalid")
    return key
  }
  const existing = keychainRead()
  if (existing) {
    const key = Buffer.from(existing, "base64url")
    if (key.length !== 32) throw new Error("backup_auth_key_invalid")
    return key
  }
  const legacy = vault.read<{ key?: string }>("backup-auth-key")
  if (legacy?.key) {
    const key = Buffer.from(legacy.key, "base64url")
    if (key.length !== 32) throw new Error("backup_auth_key_invalid")
    if (create) {
      try { keychainWrite(legacy.key); vault.delete("backup-auth-key") } catch { /* keep the old entry if the OS store is unavailable */ }
    }
    return key
  }
  if (!create) return null
  const key = randomBytes(32)
  keychainWrite(key.toString("base64url"))
  return key
}