# Unfinished work

Backup of unfinished parts of the sidecar. The patches are not reviewed, some of them may not compile, and nothing here is
used by the build. This directory will be deleted when the parts are merged.

| Patch | Part | Base commit |
|---|---|---|
| `mssql-copy.patch` | SQL Server: import/export, tests, benchmark | `89a3006` |
| `mongo.patch` | MongoDB | `89a3006` |
| `oracle.patch` | Oracle | `89a3006` |
| `formats.patch` | Excel, XML, DBF and zipped files | `f97aa24` |

Restore: `git checkout -b <branch> <base commit>` and `git apply rust/wip/<patch>` (copy the patch elsewhere first, it is
not in the base commit). ClickHouse and Redis were not started yet.
