/**
 * Envoltura de `node:sqlite` (DatabaseSync).
 *
 * SQLite es la fuente local. La abrimos con claves foráneas activas (SQLite no las
 * aplica salvo que se lo pidan, y las pide por conexión) y en modo WAL para que un
 * lector no bloquee a un escritor durante el long poll de sincronización. Todos los
 * timestamps se guardan como texto ISO-8601 UTC y los documentos como JSON canónico.
 */
import { DatabaseSync, type StatementSync } from 'node:sqlite'
import { admissionError, dataAdmissionForLockPath, dataLockPath, openDatabaseWithGate, registerDataHandleProvider, restartRequiredError, type GatedDatabase } from '@agenthub/memory/file-lock'

export type SqlValue = string | number | bigint | null | Uint8Array

export interface Row {
  [column: string]: SqlValue
}

/** Conexión a la base con helpers tipados sobre `node:sqlite`. */
export class Database {
  private _handle!: DatabaseSync
  private gated: GatedDatabase | null = null
  private suspended = false
  private restartRequired = false
  private providerError: Error | null = null
  private readonly memory: boolean
  private readonly lockPath: string | null
  private readonly unregisterProvider: (() => void) | null

  constructor(private readonly path: string) {
    this.memory = path === ':memory:'
    this.lockPath = this.memory ? null : dataLockPath(path)
    if (this.memory) {
      this._handle = new DatabaseSync(path)
      this.configure()
      this.unregisterProvider = null
    } else {
      this.openGated()
      this.unregisterProvider = registerDataHandleProvider({
        lockPath: this.lockPath!,
        sync: true,
        suspend: async () => this.suspendHandle(),
        resume: async () => { this.resumeHandle() },
        close: async () => { this.close() },
        suspendSync: () => this.suspendHandle(),
        resumeSync: () => { this.resumeHandle() },
        restartRequired: () => { this.restartRequired = true; this.providerError = null; this.suspended = true },
      })
    }
  }

  private get handle(): DatabaseSync {
    if (this.restartRequired) throw this.providerError ?? restartRequiredError()
    if (this.lockPath) {
      const admission = dataAdmissionForLockPath(this.lockPath)
      if (admission === 'closed-pending') throw restartRequiredError()
      if (admission !== 'open') throw admissionError(admission)
    }
    if (this.suspended) throw new Error('database_suspended')
    return this._handle
  }

  private configure(): void {
    this._handle.exec('PRAGMA journal_mode = WAL')
    this._handle.exec('PRAGMA foreign_keys = ON')
    this._handle.exec('PRAGMA busy_timeout = 5000')
  }

  private openGated(): void {
    const existing = this.gated
    try {
      const gated = existing ?? openDatabaseWithGate(this.path)
      if (!existing) this.gated = gated
      this._handle = gated.reopen()
      this.configure()
      this.suspended = false
      this.restartRequired = false
      this.providerError = null
    } catch (error) {
      if (!existing && this.gated) {
        this.gated.dispose()
        this.gated = null
      }
      throw error
    }
  }

  private suspendHandle(): boolean {
    if (this.memory || this.suspended) return false
    this.suspended = true
    this.gated?.release()
    return true
  }

  private resumeHandle(): void {
    if (this.memory || !this.suspended) return
    this.restartRequired = false
    try {
      this.openGated()
    } catch (error) {
      this.restartRequired = true
      this.providerError = error instanceof Error ? error : new Error(String(error))
      this.suspended = true
      throw error
    }
  }

  exec(sql: string): void {
    this.handle.exec(sql)
  }

  prepare(sql: string): StatementSync {
    return this.handle.prepare(sql)
  }

  /** Todas las filas de una consulta. */
  all<T extends Row = Row>(sql: string, ...params: SqlValue[]): T[] {
    return this.handle.prepare(sql).all(...params) as unknown as T[]
  }

  /** Primera fila, o `undefined`. */
  get<T extends Row = Row>(sql: string, ...params: SqlValue[]): T | undefined {
    return this.handle.prepare(sql).get(...params) as unknown as T | undefined
  }

  /** Ejecuta una sentencia de escritura. */
  run(sql: string, ...params: SqlValue[]): void {
    this.handle.prepare(sql).run(...params)
  }

  /** Corre `fn` dentro de una transacción; revierte si lanza. */
  transaction<T>(fn: () => T): T {
    this.handle.exec('BEGIN')
    try {
      const result = fn()
      this.handle.exec('COMMIT')
      return result
    } catch (error) {
      try {
        this.handle.exec('ROLLBACK')
      } catch {
        // el rollback puede fallar si la transacción ya cerró; no ocultar el error real
      }
      throw error
    }
  }

  tableExists(name: string): boolean {
    const row = this.get<{ name: string }>(
      "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
      name,
    )
    return row !== undefined
  }

  close(): void {
    if (this.memory) {
      if ((this._handle as unknown as { isOpen?: boolean }).isOpen === true) this._handle.close()
      return
    }
    if (this.gated) {
      try {
        this.gated.dispose()
      } catch (error) {
        this.suspended = true
        throw error
      }
      this.gated = null
    }
    this.unregisterProvider?.()
    this.suspended = true
  }
}