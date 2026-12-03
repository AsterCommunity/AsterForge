CREATE TABLE aster_forge_t (id bigserial PRIMARY KEY, ns text, name text);
CREATE UNIQUE INDEX idx_aster_forge_t_name ON aster_forge_t (name, lower(ns));
