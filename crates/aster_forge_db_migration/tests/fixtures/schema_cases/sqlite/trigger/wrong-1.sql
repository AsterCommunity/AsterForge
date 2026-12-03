CREATE TABLE aster_forge_t (id integer PRIMARY KEY, a int);
CREATE TRIGGER trg AFTER INSERT ON aster_forge_t BEGIN SELECT 1;
END;
