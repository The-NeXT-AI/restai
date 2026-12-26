//! Single connection owned by the existing bounded accounting writer.
//! All reads that determine a mutation and the append share one root row lock.
use super::*;
use sqlx::{
    Connection, PgConnection,
    postgres::{PgConnectOptions, PgSslMode},
};
use tokio::runtime::Runtime;

// The optional SQLx driver requires Rust 1.94. The default build keeps its older MSRV.
#[clippy::msrv = "1.94.0"]
pub(super) fn open_outbox(path: &std::path::Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    file.try_lock()
        .map_err(|_| Error::Config("database outbox is already in use".into()))?;
    Ok(file)
}

pub(super) struct Store {
    pub(super) config: super::super::PostgresLedger,
    pub(super) cursor: i64,
    pub(super) startup_head: i64,
    locked: Option<i64>,
    installation: String,
    header: String,
    conn: PgConnection,
    options: PgConnectOptions,
    rt: Runtime,
}
fn unavailable() -> Error {
    Error::Config("PostgreSQL ledger unavailable or inconsistent".into())
}
fn run<T>(rt: &Runtime, task: impl Future<Output = sqlx::Result<T>>) -> Result<T> {
    rt.block_on(async { tokio::time::timeout(Duration::from_secs(10), task).await })
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())
}
fn receipts(records: &[CompletionRecord]) -> Result<(Vec<String>, Vec<Vec<u8>>)> {
    let mut ids = Vec::with_capacity(records.len());
    let mut hashes = Vec::with_capacity(records.len());
    for record in records {
        ids.push(format!(
            "{:032x}:{}",
            u128::from_be_bytes(record.boot),
            record.sequence
        ));
        hashes.push(
            ring::digest::digest(&ring::digest::SHA256, &serde_json::to_vec(record)?)
                .as_ref()
                .to_vec(),
        );
    }
    Ok((ids, hashes))
}
impl Store {
    pub(super) fn connect(config: super::super::PostgresLedger, url: &str) -> Result<Self> {
        let options: PgConnectOptions = url.parse().map_err(|_| unavailable())?;
        if options.get_socket().is_none()
            && !matches!(
                options.get_host(),
                "127.0.0.1" | "::1" | "[::1]" | "localhost"
            )
            && !matches!(options.get_ssl_mode(), PgSslMode::VerifyFull)
        {
            return Err(Error::Config(
                "remote ledgers require sslmode=verify-full".into(),
            ));
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut conn = run(&rt, PgConnection::connect_with(&options))?;
        let (installation, startup_head) = run(
            &rt,
            sqlx::query_as::<_,(String,i64)>(
                "SELECT installation::text,head FROM restai_ledger.roots WHERE ledger_id=$1 AND version=1",
            ).bind(&config.ledger_id).fetch_one(&mut conn),
        )?;
        let header = format!(
            "restai-postgres-outbox-v1 {} {}\n",
            config.ledger_id, installation
        );
        Ok(Self {
            config,
            conn,
            rt,
            options,
            installation,
            header,
            cursor: 0,
            startup_head,
            locked: None,
        })
    }
    pub(super) fn header_len(&self) -> u64 {
        self.header.len() as u64
    }
    pub(super) fn stage(&self, file: &mut File, records: &[CompletionRecord]) -> Result<()> {
        if file.metadata()?.len() != self.header_len() {
            return Err(unavailable());
        }
        let bytes = serde_json::to_vec(records)?;
        if bytes.len() > 4 * 1024 * 1024 - 128 {
            return Err(Error::Limit("database settlement bytes"));
        }
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    }
    pub(super) fn pending(&self, file: &mut File) -> Result<Vec<CompletionRecord>> {
        let len = file.metadata()?.len();
        if len == 0 {
            file.write_all(self.header.as_bytes())?;
            file.sync_all()?;
            return Ok(vec![]);
        }
        if len > self.header_len() + 4 * 1024 * 1024 {
            return Err(unavailable());
        }
        let mut bytes = Vec::new();
        file.take(len).read_to_end(&mut bytes)?;
        let body = bytes.strip_prefix(self.header.as_bytes()).ok_or_else(|| {
            Error::Config("wrong database outbox or legacy accounting journal".into())
        })?;
        if body.is_empty() {
            return Ok(vec![]);
        }
        if body.last() != Some(&b'\n') {
            return Err(unavailable());
        }
        let records: Vec<CompletionRecord> = serde_json::from_slice(body)?;
        if records.is_empty() {
            return Err(unavailable());
        }
        Ok(records)
    }
    fn lock(&mut self) -> Result<i64> {
        let conn = &mut self.conn;
        run(&self.rt, async {
            sqlx::query("BEGIN ISOLATION LEVEL READ COMMITTED")
                .execute(&mut *conn)
                .await?;
            sqlx::query("SET LOCAL synchronous_commit = on")
                .execute(&mut *conn)
                .await?;
            sqlx::query_scalar("SELECT head FROM restai_ledger.roots WHERE ledger_id=$1 AND installation::text=$2 AND version=1 FOR UPDATE")
                .bind(&self.config.ledger_id).bind(&self.installation).fetch_one(conn).await
        })
    }
    pub(super) fn begin(&mut self) -> Result<i64> {
        if let Some(n) = self.locked {
            return Ok(n);
        }
        // A disconnected idle session is safe to replace before any mutation.
        let n = match self.lock() {
            Ok(n) => n,
            Err(_) => {
                self.conn = run(&self.rt, PgConnection::connect_with(&self.options))?;
                self.lock()?
            }
        };
        if n < self.cursor {
            return Err(unavailable());
        }
        self.locked = Some(n);
        Ok(n)
    }
    pub(super) fn read_page(&mut self, head: i64) -> Result<Vec<Event>> {
        let rows = run(
            &self.rt,
            sqlx::query_as::<_, (i64, String)>(
                "SELECT position,payload FROM restai_ledger.events
                 WHERE ledger_id=$1 AND position>$2 AND position<=$3 ORDER BY position LIMIT 8",
            )
            .bind(&self.config.ledger_id)
            .bind(self.cursor)
            .bind(head)
            .fetch_all(&mut self.conn),
        )?;
        if rows.is_empty() {
            return Err(unavailable());
        }
        let mut events = Vec::new();
        for (pos, text) in rows {
            if pos != self.cursor + 1 || pos > head {
                return Err(unavailable());
            }
            events.push(serde_json::from_str(&text)?);
            self.cursor = pos;
        }
        Ok(events)
    }
    pub(super) fn unlock(&mut self) -> Result<()> {
        if self.locked.take().is_some() {
            run(&self.rt, sqlx::query("ROLLBACK").execute(&mut self.conn))?;
        }
        Ok(())
    }
    pub(super) fn receipted(&mut self, records: &[CompletionRecord]) -> Result<bool> {
        let (ids, hashes) = receipts(records)?;
        let rows = run(
            &self.rt,
            sqlx::query_as::<_, (String, Vec<u8>)>(
                "SELECT event_id,fingerprint FROM restai_ledger.receipts
                 WHERE ledger_id=$1 AND event_id=ANY($2)",
            )
            .bind(&self.config.ledger_id)
            .bind(&ids)
            .fetch_all(&mut self.conn),
        )?;
        if rows.is_empty() {
            return Ok(false);
        }
        let old: HashMap<_, _> = rows.into_iter().collect();
        if old.len() != ids.len() || ids.iter().zip(hashes).any(|(k, v)| old.get(k) != Some(&v)) {
            return Err(Error::Config(
                "conflicting PostgreSQL settlement replay".into(),
            ));
        }
        Ok(true)
    }
    pub(super) fn commit(
        &mut self,
        event: &Event,
        payload: &[u8],
        balances: &[serde_json::Value],
    ) -> Result<()> {
        if self.locked != Some(self.cursor) {
            return Err(unavailable());
        }
        let next = self.cursor.checked_add(1).ok_or_else(unavailable)?;
        let entries = match event {
            Event::Batch { records, .. } => Some(receipts(records)?),
            Event::Video { change } => match change.as_ref() {
                VideoEvent::Reserve { record, .. } => Some(receipts(std::slice::from_ref(record))?),
                _ => None,
            },
            _ => None,
        };
        let data = std::str::from_utf8(payload).map_err(|_| unavailable())?;
        let projection = serde_json::to_string(balances)?;
        let conn = &mut self.conn;
        let ledger = &self.config.ledger_id;
        run(&self.rt, async {
            sqlx::query(
                "INSERT INTO restai_ledger.events (ledger_id,position,payload) VALUES ($1,$2,$3)",
            )
            .bind(ledger)
            .bind(next)
            .bind(data)
            .execute(&mut *conn)
            .await?;
            if let Some((ids, hashes)) = entries {
                sqlx::query(
                    "INSERT INTO restai_ledger.receipts(ledger_id,event_id,fingerprint,position)
                    SELECT $1,id,hash,$2 FROM unnest($3::text[],$4::bytea[]) AS items(id,hash)",
                )
                .bind(ledger)
                .bind(next)
                .bind(ids)
                .bind(hashes)
                .execute(&mut *conn)
                .await?;
            }
            if !balances.is_empty() {
                let result = sqlx::query(
                    "INSERT INTO restai_ledger.accounts AS a
                    (ledger_id,account_id,currency,funded_quanta,spent_quanta,held_quanta)
                    SELECT $1,id,currency,funded,spent,held FROM json_to_recordset($2::json)
                    AS b(id numeric,currency text,funded numeric,spent numeric,held numeric)
                    ON CONFLICT (ledger_id,account_id) DO UPDATE
                    SET spent_quanta=excluded.spent_quanta,held_quanta=excluded.held_quanta
                    WHERE a.currency=excluded.currency AND a.funded_quanta=excluded.funded_quanta
                        AND a.spent_quanta<=excluded.spent_quanta",
                )
                .bind(ledger)
                .bind(projection)
                .execute(&mut *conn)
                .await?;
                if result.rows_affected() != balances.len() as u64 {
                    return Err(sqlx::Error::RowNotFound);
                }
            }
            let updated = sqlx::query(
                "UPDATE restai_ledger.roots SET head=$2 WHERE ledger_id=$1 AND head=$3",
            )
            .bind(ledger)
            .bind(next)
            .bind(self.cursor)
            .execute(&mut *conn)
            .await?;
            if updated.rows_affected() != 1 {
                return Err(sqlx::Error::RowNotFound);
            }
            sqlx::query("COMMIT").execute(&mut *conn).await?;
            Ok(())
        })?;
        self.locked = None;
        self.cursor = next;
        Ok(())
    }
}
