# Rust sidecar (prototype)

Experimental replacement of the Node processes holding PostgreSQL, MySQL, MariaDB and SQLite connections
(`databaseConnectionProcess` and `sessionProcess` in `packages/api/src/proc`), and of copying data in import and export.
The API server, frontend and all other database engines are unchanged.

## Usage

```sh
yarn # only once, SQLite is compiled from sources in the better-sqlite3 package
cd rust && cargo build --release
```

A C compiler is needed. SQLite has the same version and options as in the JS driver, both are taken from the package.

Then run the API with the path to the binary. Without this variable, only the Node processes are used.

```sh
DBGATE_RUST_SIDECAR=$PWD/target/release/dbgate-sidecar yarn --cwd .. start:api
```

## How it works

`packages/api/src/utility/rustSidecar.js` starts the binary and offers the same interface as a forked process, so
controllers don't know the difference. Messages are the same as for the Node processes, sent as one JSON per line on
stdin/stdout. The Node part resolves everything not related to the open connection: decryption of passwords, SSH tunnels,
splitting of scripts, creating SQL from edited data and finding source tables of result columns.

Each database has its own module (`src/pg`, `src/mysql`, `src/sqlite`) implementing the `Driver` trait from `src/db.rs`. Catalog queries
are included from the JS plugins during the build, so there is only one copy of them.

Node processes are still used:

- for connections with a database URL, AWS IAM, client certificates, `PGSSLMODE`, DbGate Cloud, and for sessions in Premium
- for databases with the `geography` type (PostGIS), the sidecar refuses them after connecting
- when the sidecar cannot be started
- as a helper with its own connection, started on the first message which is not implemented in Rust (SQL
  generator, deploy, chat...). The connection then needs more memory than without the sidecar.
- for server connections (list of databases, server summary)

## Import and export

`dbgateApi.copyStream` copies data in the sidecar (`dbgate-sidecar copyProcess`), when both sides are supported:

- readers: `tableReader`, `queryReader` (SQL), `jsonLinesReader`, `archiveReader`, `jslDataReader`, reader of the CSV plugin
- writers: `tableWriter`, `jsonLinesWriter`, `archiveWriter`, `jsonWriter`, `sqlDataWriter`, writer of the CSV plugin

Readers and writers only describe the data (`packages/api/src/utility/rustCopy.js`), their streams are created when they are
needed by something else. Scripts don't have to be changed. Tables are created, dropped and truncated by the JS part, the
sidecar only inserts rows. It exits when the script is cancelled.

The JS implementation is used for other formats (Excel, XML, JSON files as a source...), other databases, connections listed
above, encodings other than UTF-8, delimiters longer than one character, `systemConnection`, `commitAfterInsert`, and
nested properties in the column map.

Rows are inserted in statements of up to 2020 rows (101 rows in JS), if the database can roll the whole statement back.
After an error, the rows are sent again in statements of 101 rows, so the same rows stay in the table as in JS.

## Known differences

These are errors of the Node processes, which are not repeated:

- MySQL: wrong password is reported as an error of the connection, the Node process exits without a message
- MySQL: `CALL` of a procedure returning a result works outside of the SQL editor, the Node process crashes
- MySQL: `sha256_password` user with an empty password can connect
- SQLite: database with an invalid view (eg. of a dropped table) can be opened, the view only has no columns
- SQLite: results loaded before reaching the limit of rows are kept
- SQLite: failed reading of a query into a file is finished, the Node process never answers
- error in `COMMIT` is reported when saving data
- PostgreSQL and SQLite: when a query fails during an export, the export fails. In the Node process, the export looks
  successful, but the file is not complete.
- import of a JSON lines file with an invalid line reports an error, the Node process exits without it
- SQLite: table can be copied inside of one database, the Node process fails with `database is locked`

Other differences in import and export:

- rows of a JSON lines file which are not objects (eg. numbers) are refused
- with `limitRows`, the rest of the file is not checked
- triggers defined for the whole statement are fired fewer times, sequences can have gaps after an error
- the target file is truncated when copying starts, not when the writer is created

Results of MySQL in character sets which cannot be decoded (eg. `dec8`, `macroman`) close the connection with an error.
This can happen only after `SET NAMES`, results are sent in `utf8mb4` by default.

## Tests

SQLite tests don't need any server: `node --test --test-force-exit test/sqlite.test.js test/sqltree.test.js`.

Other tests need a running PostgreSQL server, `psql`, built TypeScript libraries, and a user which can create databases. They
compare results of the sidecar with the Node processes.

```sh
cargo test
PGHOST=localhost PGPORT=5432 PGUSER=postgres PGPASSWORD=... node --test --test-force-exit test/*.test.js
```

MySQL and MariaDB are tested when `MYSQL_HOST` or `MARIADB_HOST` is set, together with `MYSQL_PORT`, `MYSQL_USER` and
`MYSQL_PASSWORD` (or `MARIADB_*`). The user needs all privileges, and `local_infile` must be enabled on the server.

SSL is tested when it is enabled on the server, `TEST_SSL_CA_FILE` is the CA of a server certificate issued for `localhost`.
With `API_BUNDLE=<absolute path>/packages/api/dist/bundle.js`, the Node processes are started from the production build. This should be
always set for `node test/benchmark.js [postgres|mysql|mariadb|sqlite]`, development sources start much slower.
