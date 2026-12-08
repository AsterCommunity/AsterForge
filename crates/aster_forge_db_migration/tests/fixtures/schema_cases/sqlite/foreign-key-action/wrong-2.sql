CREATE TABLE p (id integer PRIMARY KEY);
CREATE TABLE aster_forge_t (id integer PRIMARY KEY, p integer NOT NULL, CONSTRAINT fk_p FOREIGN KEY (p) REFERENCES p (id));
