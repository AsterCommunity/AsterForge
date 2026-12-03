CREATE TABLE aster_forge_t (id integer PRIMARY KEY, name text NOT NULL, note text, status varchar(16) NOT NULL DEFAULT 'new');
CREATE INDEX idx_aster_forge_t_status ON aster_forge_t (status);
