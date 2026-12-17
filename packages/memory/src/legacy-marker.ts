/** Settings key of the row that describes where an imported image came from. */
export const LEGACY_IMPORT_KEY = "legacy_import"

/**
 * 0.15.12 recorded its import as settings.legacy_postgres. The row keeps its content, gains a
 * version and a source, and moves to the key that 1.0.0 writes. An existing legacy_import row
 * wins (OR IGNORE leaves the old one in place), so running it again changes nothing.
 */
export const legacyImportMarkerMigration = `UPDATE OR IGNORE settings
SET key='${LEGACY_IMPORT_KEY}',
    value=CASE WHEN json_valid(value) AND json_type(value)='object' THEN json_set(value,'$.version',0,'$.source','postgres') ELSE value END
WHERE key='legacy_postgres';`
