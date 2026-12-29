# Rust sidecar (prototype)

Experimental replacement of the Node processes holding PostgreSQL, MySQL, MariaDB, SQLite, SQL Server, Oracle, MongoDB and ClickHouse
connections (`databaseConnectionProcess` and `sessionProcess` in `packages/api/src/proc`), of copying data in import and
export, and of reading data files for the data grid.
The API server, frontend and all other database engines are unchanged.

## Usage

```sh
yarn # only once, SQLite is compiled from sources in the better-sqlite3 package
cd rust && cargo build --release
```

A C compiler is needed. SQLite has the same version and options as in the JS driver, both are taken from the package.

Then run the API with the sidecar:

```sh
DBGATE_RUST_SIDECAR=1 yarn --cwd .. start:api
```

## Distribution

Docker images and the desktop app contain the binary. It is used by default only in the desktop app. `DBGATE_RUST_SIDECAR` can be:

- empty, `0` or `false`: only the Node processes are used (default outside of the desktop app)
- `1` or `true`: distributed binary (`rust/target/release` in development)
- path to another binary

When the binary cannot be used, a warning is logged and the Node processes are used. NPM packages don't contain it, set the
path.

`yarn build:sidecar:docker` and `yarn build:sidecar:app` build the binaries (for the app, only for the current system). Linux
targets need `pip install -r rust/build-requirements.txt`. The version of Rust is in `rust-toolchain.toml`.

Installers of the desktop app are built by `.github/workflows/desktop-unsigned.yaml`. They are not signed and never look for
updates, because `publish` is not set in `app/package.json`.

## How it works

`packages/api/src/utility/rustSidecar.js` starts the binary and offers the same interface as a forked process, so
controllers don't know the difference. Messages are the same as for the Node processes, sent as one JSON per line on
stdin/stdout. The Node part resolves everything not related to the open connection: decryption of passwords, SSH tunnels,
splitting of scripts, creating SQL from edited data and finding source tables of result columns.

Each database has its own module (`src/pg`, `src/mysql`, `src/sqlite`, `src/mssql`, `src/oracle`, `src/mongo`,
`src/clickhouse`) implementing the
`Driver` trait from `src/db.rs`. Catalog queries are included from the JS plugins during the build, so there is only one copy of
them.

Node processes are still used:

- for connections with a database URL (except of MongoDB and ClickHouse), AWS IAM, client certificates, `PGSSLMODE`, DbGate Cloud, and for
  sessions in Premium
- for socket connections on Windows
- for read-only connections to SQL Server and Oracle, which don't have read-only sessions. Commands are refused there.
- for SQL Server: named instances, the `msnodesqlv8` driver, Windows and Microsoft Entra authentication
- for Oracle: thick mode, SSL, SID, columns with objects, cursors or `BFILE`
- for MongoDB: `mongodb+srv`, more hosts, mongos, secondaries, unknown URL options, export of the data grid to XML
- for ClickHouse: read-only connections, SSH tunnels, a proxy from environment variables, unknown URL parameters
- for Redis and the other databases
- for databases with the `geography` type (PostGIS), the sidecar refuses them after connecting
- when the sidecar cannot be started
- as a helper with its own connection, started on the first message which is not implemented in Rust (SQL
  generator, deploy, chat...). The connection then needs more memory than without the sidecar.
- for server connections (list of databases, server summary)

## Import and export

`dbgateApi.copyStream` copies data in the sidecar (`dbgate-sidecar copyProcess`), when both sides are supported:

- readers: `tableReader`, `queryReader`, `jsonLinesReader`, `modifyJsonLinesReader`, `jsonReader`, `archiveReader`,
  `jslDataReader`, readers of the CSV, XML, DBF and Excel plugins
- writers: `tableWriter` (except of Oracle), `jsonLinesWriter`, `archiveWriter`, `jsonWriter`, `sqlDataWriter`, writers of the
  CSV, XML and Excel plugins

Readers and writers only describe the data (`packages/api/src/utility/rustCopy.js`), their streams are created when they are
needed by something else. Scripts don't have to be changed. Tables are created, dropped and truncated by the JS part, the
sidecar only inserts rows. It exits when the script is cancelled.

The JS implementation is used for other formats and databases, unusual files, connections listed above, encodings other than UTF-8, delimiters longer than one character, `systemConnection`, `commitAfterInsert`, and
nested properties in the column map.

Rows are inserted in statements of up to 2020 rows (101 rows in JS), if the database can roll the whole statement back.
After an error, the rows are sent again in statements of 101 rows, so the same rows stay in the table as in JS.
SQL Server uses bulk loads of up to 10100 rows. Dates for it are converted by the parent process when the sidecar doesn't know
its time zone.

File formats are in `src/copy/formats`. Unusual files are refused before anything is written and JS is used. The sidecar writes
only rows of an XLSX sheet to a temporary file; the `xlsx` library creates the rest of the workbook, which is joined when the
script finishes. Dates are written in the time zone of the JS engine, its offsets are requested from the parent process.

## Data grid files

Paging, filtering, sorting, field values and saving of changes in JSONL files run in one shared process
(`dbgate-sidecar jslProcess`, `packages/api/src/utility/rustJsl.js`). Requests which it refuses (broken lines, unusual conditions,
formatter functions) are processed in JS. Sorted results contain only positions of rows and are stored in the `jsl` directory
until the file is closed.

## MongoDB

Commands are created by the JS plugin (`sidecarRequests.js`), the sidecar sends them and converts results. In the query editor,
only `db.collection.find({...})` with literal arguments, `sort`, `skip` and `limit` runs in Rust; any other script moves the
session to the Node process.

## Known differences

- SQLite: results loaded before reaching the limit of rows are kept
- SQL Server: more errors of one command are joined in the message of the error, it is empty in the Node process
- MongoDB: documents with regular expressions valid only in PCRE are shown

Other differences in import and export:

- rows of a JSON lines file which are not objects (eg. numbers) are refused
- with `limitRows`, the rest of the file is not checked
- triggers defined for the whole statement are fired fewer times, sequences can have gaps after an error
- the target file is truncated when copying starts, not when the writer is created

Results of MySQL in character sets which cannot be decoded (eg. `dec8`, `macroman`) close the connection with an error.
This can happen only after `SET NAMES`, results are sent in `utf8mb4` by default.

## Tests

These tests don't need any server, only built plugins (`yarn build:plugins:backend`):

```sh
node --test --test-force-exit test/sqlite.test.js test/sqltree.test.js test/jsl.test.js test/formats.test.js
```

Other tests need a running PostgreSQL server, `psql`, built TypeScript libraries, and a user which can create databases. They
compare results of the sidecar with the Node processes.

```sh
cargo test
PGHOST=localhost PGPORT=5432 PGUSER=postgres PGPASSWORD=... node --test --test-force-exit test/*.test.js
```

MySQL and MariaDB are tested when `MYSQL_HOST` or `MARIADB_HOST` is set, together with `MYSQL_PORT`, `MYSQL_USER` and
`MYSQL_PASSWORD` (or `MARIADB_*`). The user needs all privileges, and `local_infile` must be enabled on the server.

Other servers:

- SQL Server: `MSSQL_HOST`, `MSSQL_PORT`, `MSSQL_USER`, `MSSQL_PASSWORD`, the user must be able to create databases
- Oracle: `ORACLE_HOST`, `ORACLE_PORT`, `ORACLE_SERVICE`, `ORACLE_USER`, `ORACLE_PASSWORD`, the user must be able to create users
- MongoDB: `MONGO_HOST`, `MONGO_PORT`, optional `MONGO_USER`, `MONGO_PASSWORD` and `MONGO_CA_FILE`
- ClickHouse: `CLICKHOUSE_HOST`, `CLICKHOUSE_PORT` (HTTP), `CLICKHOUSE_PASSWORD`

Encrypted connections to Oracle and ClickHouse are tested with a local proxy, its certificates are created by `openssl`, which must
be installed. No configuration of the server is needed.

For the other servers, SSL is tested when it is enabled on the server, `TEST_SSL_CA_FILE` is the CA of a server certificate issued for `localhost`.
With `API_BUNDLE=<absolute path>/packages/api/dist/bundle.js`, the Node processes are started from the production build. This should be
always set for `node test/benchmark.js [postgres|mysql|mariadb|sqlite|mssql|oracle] [copy]`, development sources start
much slower. Data files are measured by `node test/benchmarkJsl.js`.
