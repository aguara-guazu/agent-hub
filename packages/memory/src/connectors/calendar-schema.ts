export const availabilityMigration = `CREATE TABLE calendar_availability_cache(
  connector_id TEXT NOT NULL REFERENCES connectors(id) ON DELETE CASCADE, calendar TEXT NOT NULL,
  refreshed_at TIMESTAMP NOT NULL, slots JSON NOT NULL, PRIMARY KEY(connector_id,calendar));`
