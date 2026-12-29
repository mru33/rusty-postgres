-- int4: basic integer arithmetic and comparisons
SELECT 1::int4 + 2::int4 AS n;
SELECT 10::int4 - 3::int4 AS n;
SELECT 4::int4 * 5::int4 AS n;
SELECT 9::int4 / 2::int4 AS n;
SELECT (-7::int4) AS n;
SELECT 42::int4 = 42::int4 AS b;
SELECT 42::int4 <> 41::int4 AS b;
SELECT 3::int4 < 4::int4 AS b;
SELECT 5::int4 >= 5::int4 AS b;
