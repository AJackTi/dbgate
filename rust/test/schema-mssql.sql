CREATE TABLE departments (id int IDENTITY PRIMARY KEY, name nvarchar(50) NOT NULL UNIQUE, budget decimal(10,2) CONSTRAINT df_budget DEFAULT ((0)));
CREATE TABLE [Employees [x]]] (
  id int NOT NULL, dep_id int, email varchar(100) NOT NULL DEFAULT ('it''s \ "x"'), created datetime2(3) DEFAULT getdate(),
  code char(3) UNIQUE, amount numeric(12,0) DEFAULT (5), money_ money, n nvarchar(max), b varbinary(max), fixed binary(4), ts rowversion,
  full_name AS (email + 'x'), len AS (len(email)) PERSISTED, guid uniqueidentifier ROWGUIDCOL DEFAULT newid(), sparse_ int SPARSE NULL,
  CONSTRAINT [pk [emp]]] PRIMARY KEY (id, email),
  CONSTRAINT fk_dep FOREIGN KEY (dep_id) REFERENCES departments(id) ON DELETE CASCADE,
  CONSTRAINT ck_len CHECK (len(email) > 1)
);
CREATE INDEX ix_emp ON [Employees [x]]] (dep_id DESC, created) INCLUDE (n) WHERE dep_id > 5;
CREATE UNIQUE INDEX ux_guid ON [Employees [x]]] (guid);
CREATE TABLE child (a int, b varchar(100), c text, CONSTRAINT fk_emp FOREIGN KEY (a, b) REFERENCES [Employees [x]]] (id, email) ON UPDATE CASCADE);
CREATE TABLE no_key (x int, g geography, v sql_variant, x2 xml, h hierarchyid);
CREATE CLUSTERED INDEX cx_no_key ON no_key (x);
GO
CREATE SCHEMA other;
GO
CREATE TABLE other.departments (id int PRIMARY KEY, parent int REFERENCES other.departments(id), dep_id int REFERENCES dbo.departments(id));
GO
CREATE VIEW v_dep AS SELECT d.id, d.name, count(*) AS cnt FROM departments d GROUP BY d.id, d.name;
GO
CREATE VIEW other.v_long AS SELECT 1 AS a /* long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, long definition of the view, which is stored in more rows of syscomments, the end of the definition is in the second row, the end of the definition is in the second row, the end of the definition is in the second row, the end of the definition is in the second row, the end of the definition is in the second row, the end of the definition is in the second row, */;
GO
CREATE PROCEDURE do_it @x int, @y nvarchar(20) OUTPUT, @z decimal(10,2) = 5 AS BEGIN SET NOCOUNT ON; SET @y = concat(@x, ';'); PRINT 'printed'; SELECT 1 AS first_col, 'a' AS b; SELECT 2 AS second_col UNION SELECT 3; RETURN 7; END;
GO
CREATE PROCEDURE no_params AS SELECT 1 AS x;
GO
CREATE PROCEDURE fails AS BEGIN SELECT 1 AS x;

  RAISERROR('from procedure', 16, 1); END;
GO
CREATE FUNCTION add_nums(@a int, @b varchar(10)) RETURNS int AS BEGIN RETURN @a + 1; END;
GO
CREATE FUNCTION inline_table(@a int) RETURNS TABLE AS RETURN SELECT @a AS x;
GO
CREATE FUNCTION multi_table(@a numeric(8,3)) RETURNS @res TABLE (x int, y nvarchar(5)) AS BEGIN INSERT INTO @res VALUES (1, 'a'); RETURN; END;
GO
CREATE TRIGGER t_dep ON departments AFTER INSERT, UPDATE AS SET NOCOUNT ON;
GO
EXEC sp_addextendedproperty 'MS_Description', N'it''s é', 'SCHEMA', 'dbo', 'TABLE', 'departments';
EXEC sp_addextendedproperty 'MS_Description', N'comment of a column', 'SCHEMA', 'dbo', 'TABLE', 'departments', 'COLUMN', 'name';
INSERT INTO departments (name, budget) VALUES ('Dev', 1000.50), ('Ops', NULL), ('100% "q" ''s''', 1);
INSERT INTO [Employees [x]]] (id, dep_id, email, code, money_, n, b, fixed, guid) VALUES (1, 1, 'a@b.c', 'abc', 1.5, N'é😀', 0x00ff, 0x01, '00112233-4455-6677-8899-aabbccddeeff'), (2, NULL, 'x y', 'é', NULL, NULL, NULL, NULL, NULL);
INSERT INTO child VALUES (1, 'a@b.c', 'text');
INSERT INTO no_key VALUES (1, geography::STGeomFromText('POINT(14.5 50)', 4326), 1.5, '<a>x</a>', '/1/2/'), (2, NULL, NULL, NULL, NULL);
CREATE TABLE all_types (
  c_bit bit, c_tiny tinyint, c_small smallint, c_int int NOT NULL, c_big bigint, c_real real, c_float float, c_money money, c_smallmoney smallmoney,
  c_decimal decimal(38,10), c_numeric numeric(9,2), c_date date, c_time time(7), c_time0 time(0), c_datetime datetime, c_smalldatetime smalldatetime,
  c_datetime2 datetime2(7), c_datetime23 datetime2(3), c_offset datetimeoffset(7), c_char char(5), c_varchar varchar(300), c_varmax varchar(max),
  c_nchar nchar(5), c_nvarchar nvarchar(300), c_nvarmax nvarchar(max), c_text text, c_ntext ntext, c_czech varchar(20) COLLATE Czech_CI_AS,
  c_japan varchar(20) COLLATE Japanese_CI_AS, c_utf8 varchar(20) COLLATE Latin1_General_100_CI_AS_SC_UTF8, c_cp437 varchar(20) COLLATE SQL_Latin1_General_CP437_CI_AS,
  c_binary binary(4), c_varbinary varbinary(20), c_varbinmax varbinary(max), c_image image, c_guid uniqueidentifier, c_xml xml, c_variant sql_variant,
  c_geo geography, c_geom geometry, c_hier hierarchyid, c_row rowversion, c_name sysname NULL
);
INSERT INTO all_types VALUES (
  1, 255, -32768, -2147483648, -9223372036854775808, 1.1, 1.7976931348623157e308, 922337203685477.5807, -214748.3648,
  1234567890123456789012345678.0123456789, -1234567.89, '0001-01-01', '23:59:59.9999999', '12:34:56', '2024-01-02 03:04:05.997', '2079-06-06 23:59',
  '9999-12-31 23:59:59.9999999', '2024-01-02 03:04:05.678', '2024-01-02 03:04:05.1234567 +05:30', 'ab ', concat('é "q" \ ''s''', char(1), char(9), char(10)), replicate(cast('long ' as varchar(max)), 20000),
  N'é😀', N'é😀 "q" \', replicate(cast(N'š😀' as nvarchar(max)), 9000), 'text é', N'ntext š😀', N'žluť€', N'日本ｱ', N'é😀', N'é░Σ',
  0xab, 0x00ff10, convert(varbinary(max), replicate(cast('x' as varchar(max)), 9000)), 0x0102, '6F9619FF-8B86-D011-B42D-00C04FC964FF', N'<a b="1">é😀</a>', cast(N'variant š' as nvarchar(20)),
  geography::STGeomFromText('LINESTRING(1 2, 3 4)', 4326), geometry::STGeomFromText('POLYGON((0 0,4 0,4 4,0 0))', 0), '/1/', DEFAULT, N'name'
);
INSERT INTO all_types VALUES (
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, '9999-12-31', '00:00', '00:00', '1753-01-01', '1900-01-01',
  '0001-01-01', '1970-01-01', '0001-01-01 00:00 +00:00', '', '', '', '', '', '', '', '', '', '', '', '',
  0x, 0x, 0x, 0x, '00000000-0000-0000-0000-000000000000', '', cast('2024-01-02' as datetime), NULL, NULL, '/', DEFAULT, ''
);
INSERT INTO all_types VALUES (
  NULL, NULL, NULL, 1, 9007199254740993, 3.4e38, -1e-7, -0.0001, -0.5, -0.5, 0.1, '2024-02-29', '01:02:03.004', '23:59:59', '1900-01-01 23:59:59.999', '2024-01-02 03:04:30',
  '1583-01-01 00:00:00.0000001', '1500-02-28', '2024-01-01 00:00:00 -14:00', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
  NULL, NULL, NULL, NULL, NULL, NULL, cast(12.50 as decimal(10,2)), NULL, NULL, NULL, DEFAULT, NULL
);
INSERT INTO all_types VALUES (
  NULL, NULL, NULL, 2, NULL, 1e-10, 123456789.123, 0.0001, NULL, 0.0000000001, NULL, NULL, NULL, NULL, NULL, NULL,
  NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
  NULL, NULL, NULL, NULL, NULL, NULL, cast('6F9619FF-8B86-D011-B42D-00C04FC964FF' as uniqueidentifier), NULL, NULL, NULL, DEFAULT, NULL
);
INSERT INTO all_types VALUES (
  NULL, NULL, NULL, 3, NULL, NULL, 0.1234567890123456, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
  NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
  NULL, NULL, NULL, NULL, NULL, NULL, cast(0x0102 as varbinary(5)), NULL, NULL, NULL, DEFAULT, NULL
);
