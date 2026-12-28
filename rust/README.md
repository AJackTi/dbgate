# Rust sidecar (prototype)

Experimental replacement of the Node processes holding PostgreSQL connections (`databaseConnectionProcess` and
`sessionProcess` in `packages/api/src/proc`). The API server, frontend and all other database engines are unchanged.

## Usage

```sh
cd rust && cargo build --release
```

Then run the API with the path to the binary. Without this variable, only the Node processes are used.

```sh
DBGATE_RUST_SIDECAR=$PWD/target/release/dbgate-sidecar yarn --cwd .. start:api
```

## How it works

`packages/api/src/utility/rustSidecar.js` starts the binary and offers the same interface as a forked process, so
controllers don't know the difference. Messages are the same as for the Node processes, sent as one JSON per line on
stdin/stdout. The Node part resolves everything not related to the open connection: decryption of passwords, SSH tunnels,
splitting of scripts, creating SQL from edited data and finding source tables of result columns.

Node processes are still used:

- for connections with a database URL, AWS IAM, client certificates, `PGSSLMODE`, DbGate Cloud, and for sessions in Premium
- for databases with the `geography` type (PostGIS), the sidecar refuses them after connecting
- when the sidecar cannot be started
- as a helper with its own connection, started on the first message which is not implemented in Rust (SQL
  generator, deploy, chat...). The connection then needs more memory than without the sidecar.
- for server connections (list of databases, server summary), import and export

## Tests

Tests need a running PostgreSQL server, `psql`, built TypeScript libraries, and a user which can create databases. They
compare results of the sidecar with the Node processes.

```sh
cargo test
PGHOST=localhost PGPORT=5432 PGUSER=postgres PGPASSWORD=... node --test --test-force-exit test/*.test.js
```

SSL is tested when it is enabled on the server, `TEST_SSL_CA_FILE` is the CA of a server certificate issued for `localhost`.
With `API_BUNDLE=<absolute path>/packages/api/dist/bundle.js`, the Node processes are started from the production build. This should be
always set for `node test/benchmark.js`, development sources start much slower.
