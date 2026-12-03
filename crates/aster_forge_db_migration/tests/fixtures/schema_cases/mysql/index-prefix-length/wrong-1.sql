CREATE TABLE aster_forge_t (id bigint PRIMARY KEY AUTO_INCREMENT, `key` varchar(128) NOT NULL);
CREATE UNIQUE INDEX idx_aster_forge_t_key ON aster_forge_t (`key`(8));
