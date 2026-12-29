import type { Store } from './store.js'

export const COLLABORATION_ENABLED_SETTING = 'collaboration_enabled'
export const AGENT_HUB_PRIORITY_SETTING = 'agent_hub_priority'
/** Absence preserves existing installations. This gate never changes personal exposure rules. */
export function collaborationEnabled(store: Pick<Store, 'setting'>): boolean {
  return store.setting(COLLABORATION_ENABLED_SETTING) !== '0'
}

export function agentHubPriorityEnabled(store: Pick<Store, 'setting'>): boolean {
  return store.setting(AGENT_HUB_PRIORITY_SETTING) !== '0'
}
