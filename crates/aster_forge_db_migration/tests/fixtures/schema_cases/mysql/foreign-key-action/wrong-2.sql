CREATE TABLE p (id bigint PRIMARY KEY);
CREATE TABLE aster_forge_t (id bigint PRIMARY KEY, p bigint NOT NULL, CONSTRAINT fk_p FOREIGN KEY (p) REFERENCES p (id));
