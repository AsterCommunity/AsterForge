CREATE TABLE aster_forge_t (id bigint PRIMARY KEY AUTO_INCREMENT, ns varchar(8), name varchar(8));
CREATE UNIQUE INDEX idx_aster_forge_t_name ON aster_forge_t (name, (lower(ns)));
