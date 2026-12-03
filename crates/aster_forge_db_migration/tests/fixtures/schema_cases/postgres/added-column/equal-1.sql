CREATE TABLE aster_forge_t (id bigserial PRIMARY KEY, name text NOT NULL);
ALTER TABLE aster_forge_t ADD COLUMN note text;
ALTER TABLE aster_forge_t ADD COLUMN status varchar(16) NOT NULL DEFAULT 'new';
ALTER TABLE aster_forge_t ADD COLUMN seen_at timestamp with time zone;
CREATE INDEX IF NOT EXISTS idx_aster_forge_t_status ON aster_forge_t (status);
