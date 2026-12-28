CREATE TYPE mood AS ENUM ('sad', 'ok');
CREATE SCHEMA other;
CREATE TABLE departments (id serial PRIMARY KEY, name varchar(50) NOT NULL UNIQUE, budget numeric(10,2) DEFAULT 0);
CREATE TABLE "Employees ""x""" (
  id int, dep_id int REFERENCES departments(id) ON DELETE CASCADE,
  email text NOT NULL DEFAULT 'it''s', created timestamp DEFAULT now(), code char(3), bits bit(4),
  PRIMARY KEY (id, email)
);
CREATE INDEX ix_emp ON "Employees ""x""" (dep_id DESC, created);
CREATE INDEX ix_expr ON "Employees ""x""" (lower(email), code);
CREATE UNIQUE INDEX ux_code ON "Employees ""x""" (code) WHERE code IS NOT NULL;
CREATE TABLE other.child (a int, b text, c uuid, FOREIGN KEY (a, b) REFERENCES "Employees ""x""" (id, email) ON UPDATE SET NULL);
CREATE TABLE parts (id int, d date) PARTITION BY RANGE (d);
CREATE TABLE parts_2024 PARTITION OF parts FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
CREATE TABLE empty_table ();
CREATE VIEW v_dep AS SELECT d.id, d.name, count(*) AS cnt FROM departments d GROUP BY d.id, d.name;
CREATE MATERIALIZED VIEW mv_dep AS SELECT id, name, budget FROM departments;
CREATE FUNCTION add_nums(a int, b character varying DEFAULT 'x') RETURNS int AS $$ BEGIN RAISE NOTICE 'adding %', a; RETURN a; END $$ LANGUAGE plpgsql;
CREATE FUNCTION add_nums(a text) RETURNS text AS $$ SELECT a $$ LANGUAGE sql;
CREATE FUNCTION no_params() RETURNS void AS $$ SELECT 1 $$ LANGUAGE sql;
CREATE PROCEDURE do_it(IN x int, INOUT y timestamp) AS $$ BEGIN y := now(); END $$ LANGUAGE plpgsql;
CREATE FUNCTION trg() RETURNS trigger AS $$ BEGIN RETURN NEW; END $$ LANGUAGE plpgsql;
CREATE TRIGGER t_dep BEFORE INSERT OR UPDATE ON departments FOR EACH ROW EXECUTE FUNCTION trg();
CREATE TRIGGER t_dep2 AFTER DELETE ON departments FOR EACH STATEMENT EXECUTE FUNCTION trg();
INSERT INTO departments (name, budget) VALUES ('Dev', 1000.50), ('Ops', NULL), ('100% "q" ''s''', 1);
INSERT INTO "Employees ""x""" (id, dep_id, email, code) VALUES (1, 1, 'a@b.c', 'abc'), (2, NULL, 'x y', NULL);
INSERT INTO other.child VALUES (1, 'a@b.c', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11');
CREATE TABLE all_types (
  c_bool bool, c_int2 int2, c_int4 int4, c_int8 int8, c_oid oid, c_float4 float4, c_float8 float8, c_numeric numeric,
  c_money money, c_text text, c_varchar varchar(10), c_char char(5), c_bytea bytea, c_date date, c_time time, c_timetz timetz,
  c_timestamp timestamp, c_timestamptz timestamptz, c_interval interval, c_json json, c_jsonb jsonb, c_uuid uuid,
  c_inet inet, c_cidr cidr, c_macaddr macaddr, c_point point, c_circle circle, c_box box, c_bit bit(3), c_enum mood,
  c_range int4range, c_xml xml, c_tsv tsvector, a_bool bool[], a_int2 int2[], a_int4 int4[], a_int8 int8[], a_float8 float8[],
  a_numeric numeric[], a_text text[], a_varchar varchar[], a_bytea bytea[], a_date date[], a_timestamp timestamp[],
  a_timestamptz timestamptz[], a_interval interval[], a_json json[], a_jsonb jsonb[], a_uuid uuid[], a_point point[],
  a_enum mood[], a_time time[], a_inet inet[], a_money money[]
);
INSERT INTO all_types VALUES (
  true, -5, 42, 9223372036854775807, 7, 1.5, 1e100, 123456789012345678901234567890.123, 12.5, E'line\nbreak \t "q" \\ ''s'' é 😀 \u0001',
  'vc', 'ab', '\x00ff10', '2024-02-29', '10:11:12.5', '10:11:12+02', '2024-01-02 03:04:05.678901', '2024-01-02 03:04:05+05',
  '1 year -2 mons 3 days -04:05:06.789', E'{"a":\n 1.0, "b": [null, "x\\ny"], "big": 12345678901234567890}', '{"z": 1, "a": {"b": true}}',
  'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '10.0.0.1/8', '10.0.0.0/8', '08:00:2b:01:02:03', '(1.5,-2)', '<(1,2),3.5>', '((0,0),(1,1))',
  '101', 'ok', '[1,5)', '<a>1</a>', 'fat & cat'::text::tsvector, '{t,f,NULL}', '{1,2}', '{{1,2},{3,NULL}}', '{1,9223372036854775807}',
  '{1.5,NaN,-Infinity,1e100}', '{1.10,NULL}', E'{a,"NULL",NULL,"q\\"x\\\\y","","{,}"," sp "}', '{x}', '{"\\x01ff"}', '{2024-01-01,infinity}',
  '{"2024-07-01 03:04:05.057","0099-01-01 00:00:00"}', '{"2024-01-01 00:00:00+00"}', '{"1 day","-00:00:01.5"}',
  ARRAY['{"a": [1,2]}'::json, 'null'::json], ARRAY['{"a": 1}'::jsonb], '{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}', '{"(1,2)"}', '{ok,sad}', '{10:00}', '{10.0.0.1}', '{1.5}'
), (
  false, 32767, -2147483648, -9007199254740991, 4294967295, 'NaN', '-Infinity', 'NaN', -1, '', '', '', '', 'infinity', '24:00', '00:00-08',
  '0044-03-15 00:00:00 BC', '-infinity', '0', 'null', '[]', NULL, '::1', '::/0', NULL, '(NaN,Infinity)', NULL, NULL, '000', 'sad',
  'empty', '', '', '{}', '{}', '[2:3]={7,8}', '{}', '{}', '{NaN}', '{}', '{}', '{}', '{}', '{}', '{}', '{}', '{}', '{}', '{}', '{}', '{}', '{}', '{}', '{}'
);
INSERT INTO all_types (c_float8, c_float4, c_int8) VALUES ('-0', 0.1, 9007199254740991), (1e-7, 3.4028235e38, -9007199254740992), (123456789.123456789, 1e-10, -9223372036854775808);
