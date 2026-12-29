-- joins: basic INNER and LEFT JOIN
CREATE TABLE j1(id int4, name text);
CREATE TABLE j2(id int4, jid int4, val text);
INSERT INTO j1 VALUES (1, 'a'), (2, 'b'), (3, 'c');
INSERT INTO j2 VALUES (10, 1, 'x'), (20, 2, 'y'), (30, 2, 'z');
SELECT j1.name, j2.val FROM j1 JOIN j2 ON j1.id = j2.jid ORDER BY j1.name, j2.val;
SELECT j1.name, j2.val FROM j1 LEFT JOIN j2 ON j1.id = j2.jid ORDER BY j1.name, j2.val;
DROP TABLE j2;
DROP TABLE j1;
