-- strings: basic text operations
SELECT 'hello' || ' ' || 'world' AS s;
SELECT length('rusty') AS n;
SELECT upper('abc') AS s;
SELECT lower('XYZ') AS s;
SELECT substring('postgres' from 1 for 4) AS s;
SELECT replace('banana', 'na', 'XY') AS s;
SELECT position('sql' in 'rusty-sql') AS n;
