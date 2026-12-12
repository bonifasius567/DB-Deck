# DB Deck

A GTK4 + libadwaita app (Rust) for connecting to and maintaining the local databases created by
`~/Documents/local-db/setup.sh`: PostgreSQL, SQL Server, MongoDB, Redis, and Kafka running in Podman pods.

The main window follows SSMS / DBeaver: an **Object Explorer** on the left and **document tabs** on the right.

### Object Explorer

A tree of every connection in config.toml, loaded as branches are expanded. The dot on a connection row
shows the pod status (checked every `poll_seconds`).

| Database | Tree structure |
|---|---|
| PostgreSQL | database → schema → Tables / Views / Materialized Views / Functions / Sequences → table → Columns / Keys & Constraints / Indexes / Triggers |
| SQL Server | database → Tables / Views / Stored Procedures / Functions → `schema.name` → Columns / Keys & Constraints / Indexes / Triggers |
| MongoDB | database → collection → index |
| Redis | db → key |
| Kafka | topic → partition |

- **Double-click / Enter**: tables, views, and collections open as *Select Top N* (`row_limit`). Other branches expand or collapse. Functions, indexes, and similar objects open as a CREATE script.
- **Right-click / Menu key / Shift+F10**: Select Top N, New Query (in that database's context), **Script As ▸ CREATE / SELECT / INSERT / UPDATE / DELETE / DROP / EXECUTE**, Properties, Copy Name, and Refresh. Connection rows also have Disconnect, Pod ▸ Start/Stop/Restart, Log, Maintenance, Edit config.toml, Edit Connection…, and Remove Connection….
- Scripts are **never run automatically**: they open in a new Query tab. UPDATE/DELETE templates use `WHERE false` / `WHERE 1 = 0` until you replace the condition.
- The **filter box** narrows the already loaded objects by name. A table's columns, indexes, and other children stay visible when the table name matches.
- **F5** in the tree refreshes the selected node.

### Managing connections

- **Add**: the **+** button above the tree (or menu → *Add Connection…*) opens a form with name, ID, kind, host/port (the port follows the kind), user/password (`${VAR}` allowed), default database, and pod/container. **Test** tries the connection before saving.
- **Edit**: right-click a connection → *Edit Connection…*. The same form opens pre-filled with the raw values from config.toml (`${VAR}` stays as written). The ID can be changed as long as it is not taken. Snippets, actions, `options`, `icon`, and any other keys of that connection are kept. Tabs that are already open keep the old settings until they are closed.
- **Remove**: right-click a connection → *Remove Connection…*. The `[[connection]]` entry, with its snippets and actions, is removed from config.toml and its tabs are closed. Databases and pods are not touched.
- Every change rewrites config.toml without losing comments or formatting, and the previous version is kept in `config.toml.bak`.

### Document tabs

| Tab | Contents |
|---|---|
| **Query** | Editor with syntax highlighting and suggestions (see below) + result grid. SQL for Postgres/SQL Server (`GO` separates batches), `runCommand` JSON for MongoDB, Redis commands (one per line), Kafka commands (`topics`, `describe`, `consume`, `produce`, `create-topic`, `delete-topic`). Ctrl+Enter or F5 runs the selected text, or the whole editor when nothing is selected. Results can be copied or saved as TSV. Open as many Query tabs as you like. |
| **Properties** | Server, database, table/view, collection, key, or topic. For tables: estimated rows, sizes, owner, last VACUUM/ANALYZE, columns, indexes, constraints, and the foreign keys that reference it. |
| **Maintenance** | Server version, pod start/stop/restart, the database that actions run against, the driver's built-in actions (VACUUM, backup, FLUSHDB, create/delete topic, ...) and custom actions from the config. Dangerous actions ask for confirmation. |
| **Log** | `podman logs --tail N <container>`, with a follow mode. |

A banner appears on the tabs of a connection whose pod is stopped.

### Query editor

The editor is a GtkSourceView with line numbers, bracket matching, and auto-indent. Its colors follow the light/dark style.

- **Highlighting**: SQL for PostgreSQL, T-SQL for SQL Server (`TOP`, `GO`, `[names]`, `@variables`), JSON for MongoDB, and the Redis and Kafka command languages.
- **Suggestions** appear while you type, or on **Ctrl+Space**. Enter or Tab inserts the selected one.
  - SQL: keywords, functions, schemas, tables, views, and the columns of the tables named in the statement. After `FROM` / `JOIN` / `INTO` / `UPDATE`, tables come first. `alias.` and `table.` list that table's columns, and `schema.` lists its tables. System views such as `sys.dm_exec_sessions` and `pg_stat_activity` are included. Names that need quoting are inserted as `"Name"` or `[Name]`.
  - MongoDB: commands, options, `$` operators, and collection names.
  - Redis: commands with their arguments on the first word of a line, then key names (up to 1000 from `SCAN`).
  - Kafka: commands, then topic names.
- Object names are loaded when the tab opens, when the database field changes, and after a statement that creates, alters, or drops something.

### Keyboard shortcuts

| Keys | Action |
|---|---|
| Ctrl+N / Ctrl+T | New query for the connection/database selected in the tree |
| Ctrl+Enter / F5 | Run query |
| Ctrl+Space | Show suggestions in the query editor |
| Ctrl+W | Close tab |
| Ctrl+Tab, Ctrl+PgUp/PgDn | Switch tabs |
| Ctrl+R | Reload config.toml and style.css |
| Ctrl+Q | Quit |

## Build & run

```sh
cargo run --release
# install into ~/.local:
cargo install --path . --root ~/.local
install -Dm644 packaging/dev.local.DbDeck.desktop ~/.local/share/applications/dev.local.DbDeck.desktop
```

Requires: Rust 1.88+, gtk4 ≥ 4.12, libadwaita ≥ 1.6, GtkSourceView ≥ 5.4 (development headers), podman.
On Fedora: `sudo dnf install gtk4-devel libadwaita-devel gtksourceview5-devel`.

## Customization

### 1. Configuration: `~/.config/dbdeck/config.toml`

Created from [config/default.toml](config/default.toml) on first run. Edit it through the menu → *Edit config.toml*
(or the connection forms above), then press **Ctrl+R** to reload (no rebuild needed). Credentials come from
setup.sh's `.env` through `${VAR}`. Set `DBDECK_CONFIG_DIR` to use a different config folder.

```toml
env_file = "~/Documents/local-db/.env"

[[connection]]
id = "postgres-app"          # unique
name = "Postgres (app)"
kind = "postgres"            # postgres | sqlserver | mongodb | redis | kafka | none
host = "127.0.0.1"
port = 5432
user = "${POSTGRES_USER}"
password = "${POSTGRES_PASSWORD}"
database = "app"
pod = "postgres"             # pod controlled by the start/stop buttons (optional)
container = "postgres-server" # for the Log tab and exec actions (optional)
icon = "drive-harddisk-symbolic"
builtin_actions = true

[[connection.snippet]]       # shown under the Snippet button of a Query tab
label = "Latest users"
text = "SELECT * FROM users ORDER BY created_at DESC LIMIT 20"

[[connection.action]]        # shown in the Maintenance tab
label = "Back up app"
type = "exec"                # query | exec (podman exec into the container) | host (sh -c on this computer)
command = "pg_dump -U ${POSTGRES_USER} {{database}}"   # {{param}} is asked for when the action runs
output = "save"              # show | save | toast
extension = "sql"
danger = false               # true = ask for confirmation
```

`kind = "none"` suits other pods that only need start/stop and logs.
`options` holds driver-specific settings: `auth_source` (MongoDB), `brokers = ["host:9092", ...]` (Kafka).

### 2. Appearance: `~/.config/dbdeck/style.css`

Loaded after [data/style.css](data/style.css), so every class there can be overridden
(`.status-dot.running`, `.data-table label.cell`, `.query-editor`, ...). Ctrl+R reloads it.

### 3. A new database driver

1. Create `src/driver/<name>.rs` with a struct that implements the `Driver` trait
   ([src/driver/mod.rs](src/driver/mod.rs)): `ping`, `browse`, `execute`, plus the optional `preview`,
   `scripts`/`script` (the *Script As* menu), `properties`, `syntax`/`completions` (query editor
   highlighting and suggestions), `builtin_actions`, `query_hint`,
   `context_label`, `context_of`, and `disconnect`. `Node::folder` creates a folder (its key starts with `@`), and
   `NodeKind` decides the icon and the right-click menu.
2. Add `mod <name>;` and one line in `driver::create()`.
3. Use `kind = "<name>"` in config.toml.

The existing drivers make good examples: [redis.rs](src/driver/redis.rs) is the smallest, while
[postgres.rs](src/driver/postgres.rs) and [sqlserver.rs](src/driver/sqlserver.rs) show nested trees with
scripts and properties.

## Layout

```
src/
  main.rs          adw::Application
  config.rs        config.toml parsing, ${VAR} interpolation, add/edit/remove connection
  model.rs         Node, NodeKind, ScriptKind, PropSection, QueryResult, ActionSpec
  completion.rs    query-editor suggestions: keyword lists, alias resolution, ranking
  runtime.rs       tokio runtime + bridge to the GTK main loop
  podman.rs        pod status/start/stop, logs, exec
  driver/          one file per database
  ui/
    window.rs      window: Object Explorer + document tabs, pod status, shortcuts
    explorer.rs    object tree: lazy loading, filter, right-click menu
    tabs.rs        document tabs + pod banner
    conn_dialog.rs Add / Edit Connection form
    editor.rs      query editor: GtkSourceView, highlighting, completion provider
    query.rs  properties.rs  maintenance.rs  logs.rs  actions.rs
```

## Tests

```sh
cargo test                                 # unit tests (config, result parsing)
cargo test -- --ignored --test-threads=1   # integration tests against the running pods
```

The Redis integration test writes and then deletes `dbdeck:test` in DB 15, and the Kafka test creates and
deletes a temporary topic `dbdeck-test-<pid>`. The Postgres and SQL Server tests create a temporary
`dbdeck_test` database (table, FK, index, view, function, trigger), check the tree, scripts, and
properties, run the generated DDL again, and then drop the database. The MongoDB test does the same
with `dbdeck_test_<pid>`.

Debug builds also have helpers for checking the UI without clicking:
`DBDECK_OPEN=postgres DBDECK_EXPAND=postgres/public DBDECK_TAB=properties DBDECK_SCREENSHOT=/tmp/x.png cargo run`.
Other variables: `DBDECK_QUERY=<text>`, `DBDECK_TAB=query|properties|maintenance|logs`,
`DBDECK_FILTER=<text>`, `DBDECK_ACTION=<action>[:<arg>]` (e.g. `edit-connection:postgres`),
`DBDECK_COMPLETE=<text>` (opens a Query tab and shows the suggestions at `‸` in the text), and
`DBDECK_SHOT_DELAY=<ms>`. `DBDECK_EXPAND` paths use node keys (folders start with `@`, e.g.
`app/public/@tables/users`).
