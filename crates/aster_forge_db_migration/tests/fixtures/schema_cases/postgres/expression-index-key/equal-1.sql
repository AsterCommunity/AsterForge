CREATE TABLE aster_forge_t (id bigserial PRIMARY KEY, ns text, name text);
CREATE UNIQUE INDEX IF NOT EXISTS idx_aster_forge_t_name ON aster_forge_t USING btree (name);
