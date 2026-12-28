CREATE TABLE departments (
  id integer PRIMARY KEY AUTOINCREMENT NOT NULL,
  name varchar(50) NOT NULL DEFAULT 'it''s',
  budget decimal(10,2),
  created datetime DEFAULT CURRENT_TIMESTAMP,
  UNIQUE (name)
);
INSERT INTO departments (id, name, budget, created) VALUES
  (1, 'Dev', 1000.5, '2024-01-02 03:04:05'), (2, 'Ops', NULL, NULL), (3, 'd e é😀', 0, 1704164645);

CREATE TABLE "Employees ""x""" (
  "first id" int NOT NULL,
  second text COLLATE NOCASE,
  dep_id int REFERENCES departments ON DELETE CASCADE,
  boss_a int, boss_b text,
  full_name GENERATED ALWAYS AS (second || '!') STORED,
  PRIMARY KEY ("first id", second),
  FOREIGN KEY (boss_a, boss_b) REFERENCES "Employees ""x""" ("first id", second) ON UPDATE SET NULL
);
CREATE UNIQUE INDEX ix_unique ON "Employees ""x""" (dep_id, second DESC);
CREATE INDEX ix_partial ON "Employees ""x""" (dep_id) WHERE dep_id > 1;
CREATE INDEX ix_expression ON "Employees ""x""" (lower(second), dep_id);
INSERT INTO "Employees ""x""" ("first id", second, dep_id) VALUES (1, 'a', 1), (2, 'b', 1);

CREATE TABLE all_types (c_int integer, c_real real, c_text text, c_blob blob, c_any, c_num numeric, c_bool boolean);
INSERT INTO all_types VALUES
  (1, 1.0, 'text', x'00ff10', 'any', '1.10', true),
  (9007199254740991, 0.1, 'é😀 "\', x'', 5, 1e3, false),
  (9007199254740992, 1e300, 'line' || char(10) || char(0) || 'end', 'blob', 2.5, '12345678901234567890', NULL),
  (-9223372036854775808, -1.5e-7, '', NULL, x'41', 'abc', 'yes'),
  ('not int', 9e999, cast(x'ff41' AS text), zeroblob(3), -9e999, NULL, 2),
  (NULL, NULL, NULL, NULL, NULL, NULL, NULL);

CREATE TABLE no_key (a);
CREATE TABLE strict_table (id text PRIMARY KEY, x any) STRICT, WITHOUT ROWID;
CREATE VIRTUAL TABLE docs USING fts5(title, body);
INSERT INTO docs VALUES ('first', 'full text search');
CREATE VIEW v_dep AS SELECT d.id, d.name AS dep_name, count(*) AS cnt FROM departments d GROUP BY d.id;
CREATE TRIGGER t_dep AFTER UPDATE ON departments BEGIN
  INSERT INTO no_key VALUES (new.id);
  SELECT 1;
END;
CREATE TRIGGER t_view INSTEAD OF DELETE ON v_dep BEGIN DELETE FROM departments WHERE id = old.id; END;
