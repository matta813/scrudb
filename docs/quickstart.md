# scrudb Quickstart (DE / EN)

**scrudb** ist eine schlanke, in Rust implementierte SQL-Datenbank (Zero-External-Dependencies im Core) mit Embedded-API, CLI (`exec` / `repl`), WAL-Persistenz und PostgreSQL-v3-Wire-Protocol-Server (`pgwire`).

**scrudb** is a lightweight SQL database written in Rust featuring an embedded API, CLI (`exec` / `repl`), WAL-backed persistence, and a PostgreSQL v3 (`pgwire`) server.

---

## 1. Build & Verify

```bash
cargo build --release --locked
cargo test --locked
./target/release/scrudb --version
```

---

## 2. Embedded Rust API

```rust
use scrudb::Database;

fn main() -> scrudb::ApiResult<()> {
    // In-Memory oder dateibasiert: Database::open("./data/app.db")?
    let db = Database::open_in_memory()?;

    db.execute("CREATE TABLE users (id INT, name TEXT, score INT)")?;
    db.execute("INSERT INTO users VALUES (1, 'Alice', 90), (2, 'Bob', 75)")?;

    let out = db.execute("SELECT name, score FROM users WHERE score >= 80 ORDER BY score DESC")?;
    assert_eq!(out.rows, vec![vec!["Alice".to_string(), "90".to_string()]]);

    // Transaktion mit automatischem Rollback bei Err
    db.transaction(|tx| {
        tx.execute("UPDATE users SET score = 95 WHERE id = 1")?;
        Ok(())
    })?;

    Ok(())
}
```

---

## 3. CLI: Einmalige Abfrage (`exec`)

```bash
# In-Memory
scrudb exec "SELECT 1 + 1"

# Mit Persistenz-Verzeichnis
scrudb exec --data-dir ./my-data "CREATE TABLE notes (id INT, body TEXT)"
scrudb exec --data-dir ./my-data "INSERT INTO notes VALUES (1, 'Hallo Welt')"
scrudb exec --data-dir ./my-data "SELECT * FROM notes"
```

---

## 4. Interaktive REPL (`repl`)

```bash
scrudb repl --data-dir ./my-data
```

Unterstützte Meta-Kommandos:

| Kommando | Beschreibung / Description |
| --- | --- |
| `\dt` | Alle Tabellen auflisten / List tables |
| `\d <table>` | Spaltenschema anzeigen / Describe table |
| `\timing` | Laufzeitmessung umschalten / Toggle query timing |
| `\?` | Hilfe anzeigen / Show help |
| `\q` | Beenden / Quit |

Beispiel-Sitzung:

```sql
scrudb> CREATE TABLE users (id INT, name TEXT);
scrudb> INSERT INTO users VALUES (1, 'Alice');
scrudb> \timing
Timing is on.
scrudb> SELECT * FROM users;
```

---

## 5. PostgreSQL-Server (`serve` / `pgwire v3`)

```bash
scrudb serve --listen 127.0.0.1:5432 --data-dir ./my-data
```

Verbindung mit `psql` oder jedem PostgreSQL-v3-Client:

```bash
psql "host=127.0.0.1 port=5432 user=postgres sslmode=disable" -c "SELECT 1;"
```

---

## 6. Persistenz & Diagnose (`--data-dir` / `doctor`)

Mit `--data-dir <pfad>` schreibt `scrudb` Änderungen über das WAL-basierte Log (`WalLogStore`) und stellt den Zustand beim nächsten Start deterministisch wieder her.

```bash
# Zustand des Datenverzeichnisses prüfen (optional als JSON)
scrudb doctor --data-dir ./my-data
scrudb doctor --data-dir ./my-data --json
```

---

## 7. Docker

Das mitgelieferte [`Dockerfile`](../Dockerfile) baut ein statisches Release-Binary in einem minimalen `scratch`-Image (`USER 65532:65532`).

```bash
docker build -t scrudb:local .

docker run --rm -p 5432:5432 -v scrudb-data:/data \
  scrudb:local serve --listen 0.0.0.0:5432 --data-dir /data
```

Für Kubernetes-Deployments siehe [`docs/deployment-k8s.md`](./deployment-k8s.md).
