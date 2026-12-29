// Generated from the Rust crate hub-contracts. Do not edit.

export type CaseRow = { id: string, project_id: string, source_key: string, kind: SignalKind, title: string, score: number, reason: string, state: CaseState, source: Record<string, unknown>, evidence: Array<Evidence>, fingerprint: string, draft: string | null, revision: number, send_id: string | null, receipt: string | null, updated_at: string, };

export type CaseState = "open" | "handled" | "sent" | "sending" | "uncertain" | "closed";

export type EntityRef = { id: string, kind: string, title: string, };

export type EntitySummary = { project?: ProjectSummary, fact?: FactSummary, };

export type Evidence = { id: string, title: string, text: string, url: string, at: string, remote: boolean, };

export type FactSummary = { source: EntityRef | null, };

export type InterhubAgentRole = "leader" | "member";

export type InterhubMessageOrigin = { id: string, name: string, is_local: boolean, };

export type InterhubOrphanChannel = { channel_id: string, name: string, hubs: Array<InterhubOrphanHub>, 
/**
 * Absent on older servers.
 */
project_unlink_reason?: InterhubProjectUnlinkReason | null, };

export type InterhubOrphanHub = { id: string, name: string | null, is_local: boolean, };

export type InterhubProjectUnlinkReason = "membership_expired" | "membership_revoked" | "project_unavailable";

export type InterhubRoster = { hub_count: number, agent_count: number, hubs: Array<InterhubRosterHub>, };

export type InterhubRosterAgent = { id: string, label: string, cli_kind: string, role: InterhubAgentRole, state: string, };

export type InterhubRosterHub = { id: string, name: string, 
/**
 * The hub that serves the response; listed first.
 */
is_local: boolean, agent_count: number, leader_id: string | null, agents: Array<InterhubRosterAgent>, };

export type JiraAssigneeScope = "mine" | "project";

export type LocalUnmanaged = { checked_at: string, servers: Array<LocalUnmanagedServer>, skills: Array<LocalUnmanagedSkill>, errors: Array<UnmanagedInventoryError>, truncated: boolean, };

export type LocalUnmanagedServer = { name: string, path: string, catalog_server_id: string | null, };

export type LocalUnmanagedSkill = { slug: string, path: string, linked: boolean, catalog_skill_id: string | null, };

export type NoticeEntry = { id: string, project_id: string, project: string, revision: number, kind: NoticeKind, source: string, title: string, reason: string, suggestion: string, url: string, route: string, severity: number, priority: number, calendar: string | null, };

export type NoticeKind = "slack" | "jira" | "meeting" | "pr" | "contract" | "work";

export type NoticeSettings = { pause_in_meetings: boolean, adaptive_cooldown: boolean, interrupt_severity: number | null, cooldown_minutes: number, reminder_minutes: number, daily_limit: number, };

export type NotionContractSettings = { database: string, areas: Array<string>, area_property: string, };

export type PortfolioPolicy = { delay_minutes: number, threshold: number, jira_assignee_scope: JiraAssigneeScope, timezone: string, start: string, end: string, weekdays: Array<number>, night_work: boolean, keep_awake: boolean, style: string, notifications: NoticeSettings, notion_contracts: NotionContractSettings, };

export type Profile = { active: boolean, delay_minutes: number, timezone: string, start: string, end: string, weekdays: Array<number>, threshold: number, night_work: boolean, keep_awake: boolean, slack: Array<Watch>, github_repos: Array<string>, jira_owner: string, notion_project: string, jira_assignee_scope: JiraAssigneeScope, style: string, repository: string, files: Array<string>, verify: Array<string>, };

export type ProjectSummary = { company: TitledRef | null, 
/**
 * Linked content by kind, archived excluded.
 */
content_by_kind: Record<string, unknown>, content_total: number, 
/**
 * People linked to the project or participating in its content.
 */
people: Array<TitledRef>, people_count: number, };

export type RestorePreviousState = "active" | "paused";

export type Role = "secretary" | "pm" | "developer";

export type ScheduleRestoreInfo = { previous_state: RestorePreviousState, constraint_lifted: boolean, 
/**
 * Runs the cancellation skipped or aborted; they are not resumed.
 */
aborted_runs: Array<string>, aborted_runs_resumed: false, };

export type SignalKind = "slack" | "jira" | "meeting" | "pr" | "contract";

export type TitledRef = { id: string, title: string, };

export type UnmanagedInventoryError = { path: string, reason: string, };

export type UsageQuotaAvailability = { status: UsageQuotaState, reason?: string, pools: Array<UsageQuotaSnapshot>, };

export type UsageQuotaIdentityConfidence = "verified" | "unknown_account";

export type UsageQuotaModelScope = "all" | "listed" | "unknown";

export type UsageQuotaObservation = { cli: string, provider: string, 
/**
 * Opaque native identity, never an email, token or session id.
 */
account_ref?: string, pool_id: string, 
/**
 * Omitted by legacy and internal observations.
 */
model_scope?: UsageQuotaModelScope, model_ids?: Array<string>, observed_at: string, expires_at: string, source: UsageQuotaSource, windows: Array<UsageQuotaWindow>, 
/**
 * False when the native response omits a known constraint.
 */
complete?: boolean, status?: UsageQuotaState, reason?: string, };

export type UsageQuotaPoolScope = "account" | "binding";

export type UsageQuotaSnapshot = { id: string, provider: string, account_ref?: string, pool_id: string, scope: UsageQuotaPoolScope, identity_confidence: UsageQuotaIdentityConfidence, binding_ids: Array<string>, clis: Array<string>, model_scope: UsageQuotaModelScope, model_ids: Array<string>, status: UsageQuotaState, observed_status: UsageQuotaState, stale: boolean, reason?: string, observation: UsageQuotaObservation, last_known: UsageQuotaObservation | null, retained_windows?: Array<UsageQuotaWindowEvidence>, retained_status?: UsageQuotaStatusEvidence, };

export type UsageQuotaSource = { 
/**
 * Always `native`: only native observations exist.
 */
kind: "native", adapter: string, reference?: string, };

export type UsageQuotaState = "available" | "low" | "exhausted" | "cooldown" | "unknown";

export type UsageQuotaStatusEvidence = { status: Exclude<UsageQuotaState, "unknown">, observed_at: string, expires_at: string, source: UsageQuotaSource, };

export type UsageQuotaUnit = "percent" | "credits" | "tokens" | "requests" | "unknown";

export type UsageQuotaWindow = { id: string, unit: UsageQuotaUnit, used?: number, limit?: number, remaining?: number, resets_at?: string, duration_minutes?: number, status?: UsageQuotaState, };

export type UsageQuotaWindowEvidence = { window: UsageQuotaWindow, observed_at: string, expires_at: string, source: UsageQuotaSource, };

export type Watch = { connector_id: string, channel: string, owner: string, team: string, colleagues: Array<string>, };
