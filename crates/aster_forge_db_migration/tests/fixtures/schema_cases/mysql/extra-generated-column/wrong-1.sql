CREATE TABLE aster_forge_t (id bigint PRIMARY KEY AUTO_INCREMENT, a varchar(8), b varchar(8) AS (upper(a)) VIRTUAL);
