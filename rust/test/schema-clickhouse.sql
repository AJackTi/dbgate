CREATE TABLE departments (id Int32, name String, note Nullable(String) DEFAULT 'x' COMMENT 'a \'note\'')
ENGINE = MergeTree PRIMARY KEY id ORDER BY (id, name) COMMENT 'table of "departments"';
INSERT INTO departments VALUES (1, 'IT', 'first'), (2, 'HR''s \\ é😀', NULL), (3, 'line\nbreak', 'x');
CREATE TABLE all_types (
  id UInt8, c_int8 Int8, c_uint32 UInt32, c_int64 Int64, c_uint64 Nullable(UInt64), c_int256 Int256,
  c_float32 Float32, c_float64 Nullable(Float64), c_decimal Decimal(20, 4), c_bool Bool,
  c_string String, c_fixed FixedString(4), c_low LowCardinality(Nullable(String)), c_uuid UUID,
  c_date Date, c_date32 Date32, c_datetime DateTime('Europe/Prague'), c_datetime64 DateTime64(6, 'UTC'),
  c_enum Enum8('a' = 1, 'b''c' = 2), c_array Array(Nullable(Int32)), c_nested Array(Array(String)),
  c_tuple Tuple(Int32, String), c_named Tuple(b Int32, `1` String, a Array(Float64)), c_map Map(String, Int64),
  c_ip4 IPv4, c_ip6 IPv6, items Nested(id Int32, name String)
) ENGINE = MergeTree ORDER BY id;
INSERT INTO all_types VALUES
(1, -128, 4294967295, 9007199254740991, 5, -12, 1.1, 0.1, 1234567890.1234, true,
 'it''s "quoted" \\ / \t\r\n\b\f\0 \x01 \x7f é😀 \u2028', 'ab', 'low', '61f0c404-5cb3-11e7-907b-a6006ad3dba0',
 '2024-02-29', '1900-01-01', '2024-07-01 12:00:00', '2024-01-02 03:04:05.123456',
 'b\'c', [1, NULL, 3], [['a', 'b"'], []],
 (1, 'x'), (2, 'y', [1.5, 1e300, -0.0]), {'z': 1, 'a': 2, '10': 3},
 '127.0.0.1', '::1', [1, 2], ['n1', 'n2']),
(2, 127, 0, -9007199254740991, NULL, 0, 1e-7, 1e21, -0.5, false,
 unhex('41FFE28242'), unhex('00FF'), NULL, '00000000-0000-0000-0000-000000000000',
 '1970-01-01', '2299-12-31', 0, '1970-01-01 00:00:00',
 'a', [], [],
 (0, ''), (0, '', []), {},
 '0.0.0.0', '::', [], []);
CREATE TABLE no_key (x Float64, y Array(UInt8)) ENGINE = Log;
INSERT INTO no_key VALUES (1, [1]), (nan, []), (inf, [2]), (-inf, []), (-0.0, []), (1e-320, []), (123456789012345680000, []);
CREATE TABLE `Employees "x" \\ y` (id Int32, `na"me` String, dep_id Nullable(Int32)) ENGINE = ReplacingMergeTree ORDER BY (dep_id, id)
SETTINGS allow_nullable_key = 1;
INSERT INTO `Employees "x" \\ y` VALUES (1, 'John', 1), (2, 'Eva', NULL);
CREATE VIEW v_dep AS SELECT id, upper(name) AS upper_name, note FROM departments WHERE id > 1;
CREATE MATERIALIZED VIEW v_mat (id Int32) ENGINE = MergeTree ORDER BY id AS SELECT id FROM departments;
