// Generated from the Rust crate hub-contracts. Do not edit.
// `tsc` fails here when a generated type and its `@agenthub/shared` original differ in either direction.
import type { EntitySummary, InterhubAgentRole, InterhubMessageOrigin, InterhubOrphanChannel, InterhubProjectUnlinkReason, InterhubRoster, InterhubRosterAgent, InterhubRosterHub, LocalUnmanaged, ScheduleRestoreInfo, UsageQuotaAvailability, UsageQuotaSnapshot, UsageQuotaState, UsageQuotaWindow } from "@agenthub/shared"
import type { CaseRow, Evidence, NoticeEntry, PortfolioPolicy, Profile, Role, Watch } from "@agenthub/shared/assistants"
import type { ModuleId, ModuleStates } from "@agenthub/shared/modules"
import type * as modules from "./modules"
import type * as generated from "./types"

// Spells out every property and whether it may be absent, which plain assignability ignores.
type Shape<T> = T extends readonly (infer Item)[]
  ? Shape<Item>[]
  : T extends object
    ? { [Key in keyof T]-?: [Shape<T[Key]>, Record<never, never> extends Pick<T, Key> ? "optional" : "required"] }
    : T
type Same<Left, Right> = [Shape<Left>] extends [Shape<Right>] ? ([Shape<Right>] extends [Shape<Left>] ? true : false) : false
type Expect<Result extends true> = Result

export type SharedContracts = [
  Expect<Same<generated.EntitySummary, EntitySummary>>,
  Expect<Same<generated.InterhubAgentRole, InterhubAgentRole>>,
  Expect<Same<generated.InterhubMessageOrigin, InterhubMessageOrigin>>,
  Expect<Same<generated.InterhubOrphanChannel, InterhubOrphanChannel>>,
  Expect<Same<generated.InterhubProjectUnlinkReason, InterhubProjectUnlinkReason>>,
  Expect<Same<generated.InterhubRoster, InterhubRoster>>,
  Expect<Same<generated.InterhubRosterAgent, InterhubRosterAgent>>,
  Expect<Same<generated.InterhubRosterHub, InterhubRosterHub>>,
  Expect<Same<generated.LocalUnmanaged, LocalUnmanaged>>,
  Expect<Same<generated.ScheduleRestoreInfo, ScheduleRestoreInfo>>,
  Expect<Same<generated.UsageQuotaAvailability, UsageQuotaAvailability>>,
  Expect<Same<generated.UsageQuotaSnapshot, UsageQuotaSnapshot>>,
  Expect<Same<generated.UsageQuotaState, UsageQuotaState>>,
  Expect<Same<generated.UsageQuotaWindow, UsageQuotaWindow>>,
  Expect<Same<generated.CaseRow, CaseRow>>,
  Expect<Same<generated.Evidence, Evidence>>,
  Expect<Same<generated.NoticeEntry, NoticeEntry>>,
  Expect<Same<generated.PortfolioPolicy, PortfolioPolicy>>,
  Expect<Same<generated.Profile, Profile>>,
  Expect<Same<generated.Role, Role>>,
  Expect<Same<generated.Watch, Watch>>,
  Expect<Same<modules.ModuleId, ModuleId>>,
  Expect<Same<modules.ModuleStates, ModuleStates>>,
]
