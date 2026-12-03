CREATE TABLE aster_forge_t (id integer PRIMARY KEY, a text, b text GENERATED ALWAYS AS (upper(a)) VIRTUAL);
