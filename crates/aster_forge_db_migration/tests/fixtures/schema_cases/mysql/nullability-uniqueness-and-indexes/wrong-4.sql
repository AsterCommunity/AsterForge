CREATE TABLE aster_forge_t (id bigint PRIMARY KEY AUTO_INCREMENT, a varchar(8) NOT NULL);
CREATE UNIQUE INDEX idx_aster_forge_t_a ON aster_forge_t (a);
CREATE INDEX idx_aster_forge_t_x ON aster_forge_t (a);
