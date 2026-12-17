export const archiveMigration = `
CREATE TABLE project_archive_state (
  project_id TEXT PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE,
  archived_at TIMESTAMP, resumed_at TIMESTAMP, version INTEGER NOT NULL
);
INSERT INTO project_archive_state SELECT id,updated_at,NULL,1 FROM entities
  WHERE kind='project' AND data->>'memory_state'='archived' AND data->>'merged_into' IS NULL;
UPDATE entities SET data=json_remove(data,'$.memory_state') WHERE id IN (SELECT project_id FROM project_archive_state);
CREATE INDEX project_archive_candidates ON entities((data->>'candidate_project_id')) WHERE kind='fact' AND data->>'category'='project_match';
CREATE VIEW archived_projects AS SELECT a.project_id FROM project_archive_state a JOIN entities e ON e.id=a.project_id
  WHERE a.archived_at IS NOT NULL AND e.data->>'merged_into' IS NULL;
CREATE VIEW archived_only_entities AS
  SELECT project_id AS id FROM archived_projects
  UNION SELECT l.from_id FROM archived_projects a JOIN links l ON l.to_id=a.project_id AND l.type='project'
    WHERE NOT EXISTS (SELECT 1 FROM links other WHERE other.from_id=l.from_id AND other.type='project'
      AND other.to_id NOT IN (SELECT project_id FROM archived_projects))
  UNION SELECT e.id FROM archived_projects a CROSS JOIN entities e ON e.data->>'candidate_project_id'=a.project_id
    WHERE e.kind='fact' AND e.data->>'category'='project_match';
CREATE VIEW archived_only_fragments AS
  SELECT DISTINCT fp.fragment_id AS id FROM archived_projects a JOIN fragment_projects fp ON fp.project_id=a.project_id
    WHERE NOT EXISTS (SELECT 1 FROM fragment_projects other WHERE other.fragment_id=fp.fragment_id
      AND other.project_id NOT IN (SELECT project_id FROM archived_projects));
`
