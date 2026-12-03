CREATE TABLE aster_forge_t (id integer PRIMARY KEY, name text NOT NULL);
ALTER TABLE aster_forge_t ADD COLUMN note text;
ALTER TABLE aster_forge_t ADD COLUMN status varchar(16) NOT NULL DEFAULT 'old';
CREATE INDEX idx_aster_forge_t_status ON aster_forge_t (status);
