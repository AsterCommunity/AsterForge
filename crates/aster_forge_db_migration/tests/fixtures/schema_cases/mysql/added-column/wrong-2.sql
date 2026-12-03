CREATE TABLE aster_forge_t (id bigint PRIMARY KEY AUTO_INCREMENT, name varchar(64) NOT NULL);
ALTER TABLE aster_forge_t ADD COLUMN note text;
ALTER TABLE aster_forge_t ADD COLUMN status varchar(16) NOT NULL DEFAULT 'new';
ALTER TABLE aster_forge_t ADD COLUMN seen_at datetime(6);
CREATE UNIQUE INDEX idx_aster_forge_t_status ON aster_forge_t (status);
