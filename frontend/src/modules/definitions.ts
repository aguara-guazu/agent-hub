/** What each module declares, as Rust does (`rust/crates/hub-contracts/src/modules.rs`), and what follows from it. */
import { appModules, type ModuleId } from "../generated/contracts/modules"

export { appModules, type ModuleId, type ModuleStates } from "../generated/contracts/modules"

const pathMatches = (path: string, prefix: string) => path === prefix || path.startsWith(`${prefix}/`)

export function isModuleId(value: string): value is ModuleId {
  return appModules.some(module => module.id === value)
}

export function dependencies(id: ModuleId): readonly ModuleId[] {
  const definition = appModules.find(module => module.id === id)!
  return "requires" in definition ? definition.requires : []
}

export function destinationModule(path: string): ModuleId | undefined {
  return appModules.find(module => module.destinations.some(prefix => pathMatches(path, prefix)))?.id
}

export function operationModules(name: string): ModuleId[] {
  const owners = appModules.filter(({ operations, operationPrefixes }: { operations: readonly string[]; operationPrefixes: readonly string[] }) =>
    operations.includes(name) || operationPrefixes.some(prefix => name.startsWith(prefix)))
  return [...new Set(owners.flatMap(({ id }) => [id, ...dependencies(id)]))]
}
