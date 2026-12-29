-- aggregates: basic aggregate functions
CREATE TABLE agg_t(a int4, g text);
INSERT INTO agg_t VALUES (1, 'x'), (2, 'x'), (3, 'y'), (NULL, 'y');
SELECT count(*) AS n FROM agg_t;
SELECT count(a) AS n FROM agg_t;
SELECT sum(a) AS n FROM agg_t;
SELECT min(a) AS n, max(a) AS m FROM agg_t;
SELECT g, count(*) AS n, sum(a) AS s FROM agg_t GROUP BY g ORDER BY g;
SELECT g, sum(a) AS s FROM agg_t GROUP BY g HAVING sum(a) > 2 ORDER BY g;
DROP TABLE agg_t;
