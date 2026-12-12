# DB Deck

Aplikasi GTK4 + libadwaita (Rust) untuk connect dan merawat database lokal yang dibuat
`~/Documents/local-db/setup.sh`: PostgreSQL, SQL Server, MongoDB, Redis, dan Kafka di pod Podman.

| Tab | Isi |
|---|---|
| **Jelajah** | Pohon objek: database → schema → tabel → kolom (SQL), database → koleksi (Mongo), db → key (Redis), topic → partisi (Kafka). Klik dua kali untuk membuka di tab Query. |
| **Query** | Editor + tabel hasil. SQL untuk Postgres/SQL Server, JSON `runCommand` untuk MongoDB, perintah Redis (satu per baris), perintah Kafka (`topics`, `describe`, `consume`, `produce`, `create-topic`, `delete-topic`). Ctrl+Enter menjalankan teks yang dipilih atau seluruh isi editor. Hasil bisa disalin/disimpan sebagai TSV. |
| **Perawatan** | Versi server, start/stop/restart pod, aksi bawaan driver (VACUUM, backup, FLUSHDB, buat/hapus topic, ...) dan aksi kustom dari config. Aksi berbahaya meminta konfirmasi. |
| **Log** | `podman logs --tail N <container>`, dengan mode ikuti. |

Sidebar menampilkan status tiap pod (dicek tiap `poll_seconds`), dan banner muncul jika pod berhenti.

## Build & jalankan

```sh
cargo run --release
# pasang ke ~/.local:
cargo install --path . --root ~/.local
install -Dm644 packaging/dev.local.DbDeck.desktop ~/.local/share/applications/dev.local.DbDeck.desktop
```

Butuh: Rust 1.88+, gtk4 ≥ 4.12, libadwaita ≥ 1.6 (header dev), podman.

## Kustomisasi

### 1. Konfigurasi — `~/.config/dbdeck/config.toml`

Dibuat dari [config/default.toml](config/default.toml) saat pertama kali jalan. Edit lewat menu → *Edit config.toml*,
lalu **Ctrl+R** untuk memuat ulang (tanpa compile). Kredensial diambil dari `.env` milik setup.sh lewat `${VAR}`.

```toml
env_file = "~/Documents/local-db/.env"

[[connection]]
id = "postgres-app"          # unik
name = "Postgres (app)"
kind = "postgres"            # postgres | sqlserver | mongodb | redis | kafka | none
host = "127.0.0.1"
port = 5432
user = "${POSTGRES_USER}"
password = "${POSTGRES_PASSWORD}"
database = "app"
pod = "postgres"             # pod yang dikontrol tombol start/stop (opsional)
container = "postgres-server" # untuk tab Log dan aksi exec (opsional)
icon = "drive-harddisk-symbolic"
builtin_actions = true

[[connection.snippet]]       # muncul di tombol Snippet pada tab Query
label = "User terbaru"
text = "SELECT * FROM users ORDER BY created_at DESC LIMIT 20"

[[connection.action]]        # muncul di tab Perawatan
label = "Backup app"
type = "exec"                # query | exec (podman exec ke container) | host (sh -c di komputer ini)
command = "pg_dump -U ${POSTGRES_USER} {{database}}"   # {{param}} ditanyakan saat dijalankan
output = "save"              # show | save | toast
extension = "sql"
danger = false               # true = minta konfirmasi
```

`kind = "none"` cocok untuk pod lain yang hanya perlu start/stop dan log.
`options` menampung opsi khusus driver: `auth_source` (MongoDB), `brokers = ["host:9092", ...]` (Kafka).

### 2. Tampilan — `~/.config/dbdeck/style.css`

Dimuat setelah [data/style.css](data/style.css), jadi semua kelas di sana bisa ditimpa
(`.status-dot.running`, `.data-table label.cell`, `.query-editor`, ...). Ctrl+R memuat ulang.

### 3. Driver database baru

1. Buat `src/driver/<nama>.rs` berisi struct yang mengimplementasi trait `Driver`
   ([src/driver/mod.rs](src/driver/mod.rs)): `ping`, `browse`, `execute`, plus opsional `preview`,
   `builtin_actions`, `query_hint`, `context_label`, `disconnect`.
2. Tambahkan `mod <nama>;` dan satu baris di `driver::create()`.
3. Pakai `kind = "<nama>"` di config.toml.

Driver yang ada bisa dijadikan contoh: [redis.rs](src/driver/redis.rs) adalah yang paling ringkas,
[postgres.rs](src/driver/postgres.rs) contoh browse bertingkat.

## Struktur

```
src/
  main.rs          aplikasi adw::Application
  config.rs        parsing config.toml + interpolasi ${VAR}
  model.rs         Node, QueryResult, ActionSpec
  runtime.rs       runtime tokio + jembatan ke main loop GTK
  podman.rs        status/start/stop pod, logs, exec
  driver/          satu file per database
  ui/              window, sidebar, tab Jelajah/Query/Perawatan/Log, dialog aksi
```

## Test

```sh
cargo test                              # unit test (config, parsing hasil)
cargo test -- --ignored --test-threads=1   # integration test ke pod yang sedang berjalan
```

Integration test Redis menulis lalu menghapus `dbdeck:test` di DB 15, dan test Kafka membuat lalu
menghapus topic sementara `dbdeck-test-<pid>`.

Build debug juga punya helper untuk mengecek UI tanpa klik:
`DBDECK_OPEN=redis DBDECK_QUERY='INFO' DBDECK_SCREENSHOT=/tmp/x.png cargo run`
(juga `DBDECK_TAB=browse|query|maintenance|logs`).
