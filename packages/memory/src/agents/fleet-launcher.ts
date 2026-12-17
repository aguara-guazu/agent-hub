import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process"
import { fileURLToPath } from "node:url"
import type { FleetLauncherOptions } from "./fleet-process.js"

const owned = new WeakSet<ChildProcessWithoutNullStreams>()

// The job handle belongs only to the launcher. Descendants join before executing any CLI code.
const job = String.raw`
$ErrorActionPreference = "Stop"
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class FleetJob {
  [DllImport("kernel32.dll")] static extern IntPtr CreateJobObject(IntPtr attributes, string name);
  [DllImport("kernel32.dll")] static extern bool SetInformationJobObject(IntPtr job, int type, IntPtr data, int length);
  [DllImport("kernel32.dll")] static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
  [DllImport("kernel32.dll")] static extern IntPtr GetCurrentProcess();
  public static void Own() {
    IntPtr handle = CreateJobObject(IntPtr.Zero, null);
    int size = IntPtr.Size == 8 ? 144 : 112;
    IntPtr data = Marshal.AllocHGlobal(size);
    try {
      Marshal.Copy(new byte[size], 0, data, size);
      Marshal.WriteInt32(data, 16, 0x2000);
      if (handle == IntPtr.Zero || !SetInformationJobObject(handle, 9, data, size) ||
          !AssignProcessToJobObject(handle, GetCurrentProcess())) throw new InvalidOperationException();
    } finally { Marshal.FreeHGlobal(data); }
  }
}
'@
[FleetJob]::Own()
$launch = ConvertFrom-Json $env:AGENTHUB_FLEET_LAUNCH
Remove-Item Env:AGENTHUB_FLEET_LAUNCH
$command = $launch.command
$arguments = $launch.args
& $command @arguments
exit $LASTEXITCODE
`

export function launchFleet(command: string, args: string[], options: FleetLauncherOptions): ChildProcessWithoutNullStreams {
  const env = { ...options.env }
  const child = (process.platform === "win32"
    ? spawn((process.env.SystemRoot ?? "C:\\Windows") + "\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
      ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(job, "utf16le").toString("base64")],
      { cwd: options.cwd, windowsHide: true, env: { ...env, AGENTHUB_FLEET_LAUNCH: JSON.stringify({ command, args }) } })
    : spawn(process.execPath, [fileURLToPath(new URL(import.meta.url.endsWith(".ts") ? "./fleet-host.ts" : "./fleet-host.js", import.meta.url)), command, ...args],
      { cwd: options.cwd, detached: true, stdio: ["pipe", "pipe", "pipe", "ipc"],
        env: { ...env, ELECTRON_RUN_AS_NODE: "1", AGENTHUB_FLEET_HOST: "1" } })) as ChildProcessWithoutNullStreams
  owned.add(child)
  return child
}

export async function signalFleet(child: ChildProcessWithoutNullStreams, signal: NodeJS.Signals) {
  if (!owned.has(child) || child.exitCode !== null || child.signalCode !== null) return false
  if (process.platform === "win32") return child.kill(signal)
  if (!child.connected) return false
  return new Promise<boolean>(resolve => child.send(signal, error => resolve(!error)))
}
