CREATE TABLE p (id bigserial PRIMARY KEY);
CREATE TABLE aster_forge_t (id bigserial PRIMARY KEY, p bigint REFERENCES p (id) ON DELETE CASCADE);
