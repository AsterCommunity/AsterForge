CREATE TABLE aster_forge_t (id integer PRIMARY KEY, ns text, name text);
CREATE UNIQUE INDEX IF NOT EXISTS "idx_aster_forge_t_ns_name" ON "aster_forge_t" ("ns", "name");
