CREATE TABLE departments (id int AUTO_INCREMENT PRIMARY KEY, name varchar(50) NOT NULL UNIQUE, budget decimal(10,2) DEFAULT 0) COMMENT 'it''s';
CREATE TABLE `Employees ``x``` (
  id int, dep_id int, email varchar(100) NOT NULL DEFAULT 'it''s \\ "x"', created timestamp(3) NULL DEFAULT CURRENT_TIMESTAMP(3) ON UPDATE CURRENT_TIMESTAMP(3),
  code char(3) CHARACTER SET latin1, bits bit(4) DEFAULT b'101', num decimal(12,0) unsigned zerofill DEFAULT 5, f float(7,3), big bigint unsigned,
  kind enum('a','b c','d,e') DEFAULT 'a', kinds set('x','y') COMMENT 'more', full_name varchar(200) GENERATED ALWAYS AS (concat(email, 'x', code)) VIRTUAL,
  len int GENERATED ALWAYS AS (length(email)) STORED, bin varbinary(10), n varchar(5) DEFAULT 'NULL', dt datetime DEFAULT CURRENT_TIMESTAMP,
  PRIMARY KEY (id, email), CONSTRAINT fk_dep FOREIGN KEY (dep_id) REFERENCES departments(id) ON DELETE CASCADE
);
CREATE INDEX ix_emp ON `Employees ``x``` (dep_id DESC, created);
CREATE UNIQUE INDEX ux_code ON `Employees ``x``` (code);
CREATE FULLTEXT INDEX ft_email ON `Employees ``x``` (email);
CREATE TABLE child (a int, b varchar(100), c text, FOREIGN KEY (a, b) REFERENCES `Employees ``x``` (id, email) ON UPDATE CASCADE);
CREATE TABLE no_key (x int, p point) ENGINE=MyISAM;
CREATE VIEW v_dep AS SELECT d.id, d.name, count(*) AS cnt FROM departments d GROUP BY d.id, d.name;
CREATE PROCEDURE do_it(IN x int(11), INOUT y varchar(20), OUT z decimal(10,2)) BEGIN SET y = concat(x, ';'); SELECT 1 AS first_col, 'a' AS b; SELECT 2 AS second_col UNION SELECT 3; END;
CREATE PROCEDURE no_params() SELECT 1 AS x;
CREATE FUNCTION add_nums(a int, b varchar(10)) RETURNS int DETERMINISTIC RETURN a + 1;
CREATE FUNCTION rnd() RETURNS varchar(20) NOT DETERMINISTIC NO SQL RETURN concat('x', rand());
CREATE TRIGGER t_dep BEFORE INSERT ON departments FOR EACH ROW SET NEW.budget = coalesce(NEW.budget, 0);
CREATE EVENT ev_daily ON SCHEDULE EVERY 1 DAY STARTS '2030-01-01 00:00:00' DISABLE DO DELETE FROM no_key;
CREATE EVENT ev_once ON SCHEDULE AT '2035-01-01 00:00:00' ON COMPLETION PRESERVE DISABLE DO DELETE FROM no_key;
INSERT INTO departments (name, budget) VALUES ('Dev', 1000.50), ('Ops', NULL), ('100% "q" ''s''', 1);
UPDATE departments SET budget = NULL WHERE id = 2;
INSERT INTO `Employees ``x``` (id, dep_id, email, code, bin) VALUES (1, 1, 'a@b.c', 'abc', x'00ff'), (2, NULL, 'x y', 'é', NULL);
INSERT INTO child VALUES (1, 'a@b.c', 'text');
CREATE TABLE all_types (
  c_tiny tinyint, c_bool bool, c_small smallint, c_medium mediumint, c_int int, c_uint int unsigned, c_big bigint, c_ubig bigint unsigned,
  c_zero int(8) unsigned zerofill, c_float float, c_double double, c_double2 double(12,4), c_decimal decimal(30,5), c_bit bit(10), c_year year,
  c_date date, c_time time(3), c_datetime datetime(6), c_timestamp timestamp NULL, c_char char(5), c_varchar varchar(300), c_text text, c_long longtext,
  c_latin varchar(20) CHARACTER SET latin1, c_cp varchar(20) CHARACTER SET cp1250, c_ucs varchar(20) CHARACTER SET utf16, c_bincoll varchar(20) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin,
  c_binary binary(4), c_varbinary varbinary(20), c_blob blob, c_enum enum('a','b'), c_set set('x','y'), c_json json, c_geo geometry, c_point point
);
INSERT INTO all_types VALUES (
  -5, true, 32767, -8388608, -2147483648, 4294967295, -9223372036854775808, 18446744073709551615,
  42, 1.1, 1.7976931348623157e308, 12.3456, 1234567890123456789012345.12345, b'1000000001', 2024,
  '2024-02-29', '-838:59:59.000', '2024-01-02 03:04:05.678901', '2024-01-02 03:04:05', 'ab ', concat('é😀 "q" \\ ''s''', char(1 using utf8mb4), char(9 using utf8mb4), char(10 using utf8mb4)), repeat('x', 300), repeat('long ', 20000),
  'žé€', 'žluť', 'é😀', 'É', 'ab', x'00ff10', x'', 'b', 'x,y', '{"z": 1, "a": {"b": [true, null, 1.50, "x\\ny"]}, "big": 9007199254740993, "neg": [-12345678901234567]}',
  ST_GeomFromText('GEOMETRYCOLLECTION(POINT(1 2),LINESTRING(0 0,1.5 -2),MULTIPOINT(1 1,2 2))'), ST_GeomFromText('POINT(1.5 -2)')
), (
  0, false, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, '1000-01-01', '00:00', '1000-01-01', '2038-01-01', '', '', '', '', '', '', '', '', '', '', NULL, NULL, '', '[]',
  ST_GeomFromText('POLYGON((0 0,4 0,4 4,0 0),(1 1,2 1,2 2,1 1))'), NULL
), (
  NULL, NULL, NULL, NULL, NULL, NULL, 9007199254740993, 1, 12345678, 3.40282e38, -1e-7, -0.1, -0.5, NULL, 1999, NULL, '12:34:56.789', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
  NULL, NULL, NULL, NULL, NULL, NULL, NULL, '"text"', ST_GeomFromText('MULTIPOLYGON(((0 0,1 0,1 1,0 0)))'), NULL
), (
  NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, 123456.789, 0.1234567890123456, 99999999.9999, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
  NULL, NULL, NULL, NULL, NULL, NULL, NULL, 'null', ST_GeomFromText('MULTILINESTRING((0 0,1 1),(2 2,3 3))'), NULL
);
