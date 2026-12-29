-- txns: basic transaction commit/rollback visibility
CREATE TABLE txn_t(x int4);
INSERT INTO txn_t VALUES (1);
BEGIN;
INSERT INTO txn_t VALUES (2);
ROLLBACK;
SELECT count(*) AS n FROM txn_t;
BEGIN;
INSERT INTO txn_t VALUES (3);
COMMIT;
SELECT count(*) AS n FROM txn_t;
DROP TABLE txn_t;
