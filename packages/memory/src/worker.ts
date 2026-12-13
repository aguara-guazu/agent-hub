// F2: job execution lives in the core process so there is one MemoryService and one SQLite writer.
// Kept as a fail-fast entrypoint for stale launchers; the core no longer spawns this file.
throw new Error("El worker de memoria se ejecuta dentro del core; no hay un proceso worker separado.")