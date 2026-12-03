CREATE TABLE aster_forge_t (id bigserial PRIMARY KEY, a text, b text);
CREATE INDEX idx_aster_forge_t_ab ON aster_forge_t USING hash (a);
