CREATE TABLE aster_forge_t (id bigserial PRIMARY KEY, a text, b text GENERATED ALWAYS AS (upper(a)) STORED);
