# DB Deck

Aplikasi GTK4 + libadwaita (Rust) untuk connect dan merawat database lokal yang dibuat
`~/Documents/local-db/setup.sh`: PostgreSQL, SQL Server, MongoDB, Redis, dan Kafka di pod Podman.

Jendela utama meniru SSMS / DBeaver: **Object Explorer** di kiri, **tab dokumen** di kanan.

### Object Explorer

Pohon semua koneksi dari config.toml, dimuat saat cabang dibuka. Titik di baris koneksi
menunjukkan status pod (dicek tiap `poll_seconds`).

| Database | Struktur pohon |
|---|---|
| PostgreSQL | database → schema → Tables / Views / Materialized Views / Functions / Sequences → tabel → Columns / Keys & Constraints / Indexes / Triggers |
| SQL Server | database → Tables / Views / Stored Procedures / Functions → `schema.nama` → Columns / Keys & Constraints / Indexes / Triggers |
| MongoDB | database → koleksi → index |
| Redis | db → key |
| Kafka | topic → partisi |

- **Klik dua kali / Enter**: tabel, view, dan koleksi dibuka sebagai *Select Top N* (`row_limit`). Cabang lain dibuka atau ditutup. Fungsi, index, dan sejenisnya dibuka sebagai script CREATE.
- **Klik kanan / tombol Menu / Shift+F10**: Select Top N, Query Baru (dengan konteks database itu), **Script sebagai ▸ CREATE / SELECT / INSERT / UPDATE / DELETE / DROP / EXECUTE**, Properti, Salin nama, dan Refresh. Di baris koneksi juga ada Putuskan koneksi, Pod ▸ Start/Stop/Restart, Log, Perawatan, dan Edit config.toml.
- Script **tidak pernah dijalankan otomatis**: hasilnya dibuka di tab Query baru. Template UPDATE/DELETE memakai `WHERE false` / `WHERE 1 = 0` sampai kondisinya diganti.
- **Kotak filter** menyaring objek yang sudah dimuat berdasarkan nama. Kolom, index, dan isi lain dari sebuah tabel ikut tampil kalau nama tabelnya cocok.
- **F5** di pohon me-refresh node yang dipilih.

### Tab dokumen

| Tab | Isi |
|---|---|
| **Query** | Editor + tabel hasil. SQL untuk Postgres/SQL Server (`GO` memisahkan batch), JSON `runCommand` untuk MongoDB, perintah Redis (satu per baris), perintah Kafka (`topics`, `describe`, `consume`, `produce`, `create-topic`, `delete-topic`). Ctrl+Enter atau F5 menjalankan teks yang dipilih, atau seluruh isi editor kalau tidak ada yang dipilih. Hasil bisa disalin/disimpan sebagai TSV. Tab Query bisa dibuka sebanyak apa pun. |
| **Properti** | Server, database, tabel/view, koleksi, key, atau topic. Untuk tabel: perkiraan baris, ukuran, owner, VACUUM/ANALYZE terakhir, kolom, index, constraint, dan FK yang mereferensikannya. |
| **Perawatan** | Versi server, start/stop/restart pod, database tempat aksi dijalankan, aksi bawaan driver (VACUUM, backup, FLUSHDB, buat/hapus topic, ...) dan aksi kustom dari config. Aksi berbahaya meminta konfirmasi. |
| **Log** | `podman logs --tail N <container>`, dengan mode ikuti. |

Banner muncul di tab milik koneksi yang pod-nya berhenti.

### Pintasan

| Tombol | Aksi |
|---|---|
| Ctrl+N / Ctrl+T | Query baru untuk koneksi/database yang dipilih di pohon |
| Ctrl+Enter / F5 | Jalankan query |
| Ctrl+W | Tutup tab |
| Ctrl+Tab, Ctrl+PgUp/PgDn | Pindah tab |
| Ctrl+R | Muat ulang config.toml dan style.css |
| Ctrl+Q | Keluar |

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
   `scripts`/`script` (menu *Script sebagai*), `properties`, `builtin_actions`, `query_hint`,
   `context_label`, `context_of`, `disconnect`. `Node::folder` membuat folder (key diawali `@`), dan
   `NodeKind` menentukan ikon serta menu klik kanan.
2. Tambahkan `mod <nama>;` dan satu baris di `driver::create()`.
3. Pakai `kind = "<nama>"` di config.toml.

Driver yang ada bisa dijadikan contoh: [redis.rs](src/driver/redis.rs) adalah yang paling ringkas,
[postgres.rs](src/driver/postgres.rs) dan [sqlserver.rs](src/driver/sqlserver.rs) contoh pohon bertingkat dengan
script dan properti.

## Struktur

```
src/
  main.rs          aplikasi adw::Application
  config.rs        parsing config.toml + interpolasi ${VAR}
  model.rs         Node, NodeKind, ScriptKind, PropSection, QueryResult, ActionSpec
  runtime.rs       runtime tokio + jembatan ke main loop GTK
  podman.rs        status/start/stop pod, logs, exec
  driver/          satu file per database
  ui/
    window.rs      jendela: Object Explorer + tab dokumen, status pod, pintasan
    explorer.rs    pohon objek: lazy load, filter, menu klik kanan
    tabs.rs        tab dokumen + banner pod
    query.rs  properties.rs  maintenance.rs  logs.rs  actions.rs
```

## Test

```sh
cargo test                              # unit test (config, parsing hasil)
cargo test -- --ignored --test-threads=1   # integration test ke pod yang sedang berjalan
```

Integration test Redis menulis lalu menghapus `dbdeck:test` di DB 15, dan test Kafka membuat lalu
menghapus topic sementara `dbdeck-test-<pid>`. Test Postgres dan SQL Server membuat database
sementara `dbdeck_test` (tabel, FK, index, view, fungsi, trigger), menguji pohon, script, dan
properti, menjalankan ulang DDL hasil script, lalu menghapus database itu. Test MongoDB melakukan hal
yang sama dengan `dbdeck_test_<pid>`.

Build debug juga punya helper untuk mengecek UI tanpa klik:
`DBDECK_OPEN=postgres DBDECK_EXPAND=postgres/public DBDECK_TAB=properties DBDECK_SCREENSHOT=/tmp/x.png cargo run`.
Variabel lainnya: `DBDECK_QUERY=<teks>`, `DBDECK_TAB=query|properties|maintenance|logs`,
`DBDECK_FILTER=<teks>`, `DBDECK_SHOT_DELAY=<ms>`. Path `DBDECK_EXPAND` memakai key node (folder
diawali `@`, misalnya `app/public/@tables/users`).
