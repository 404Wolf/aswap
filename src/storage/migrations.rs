//! Versioned Postgres schema. Migrations run in one transaction under a
//! transaction-scoped advisory lock, so concurrent first connections
//! serialize and a failed step leaves the previous schema intact. A
//! database whose schema is newer than this release is refused rather than
//! written with an older understanding of it.
use crate::{Error, Result};

/// Each entry is applied once, in order; never edit a released entry.
pub const MIGRATIONS: &[(i32, &str)] = &[(
    1,
    r#"
CREATE TABLE aswap_documents (
    namespace  text        NOT NULL,
    kind       text        NOT NULL
               CHECK (kind IN ('state', 'coordination', 'switch_gate', 'usage')),
    provider   text        NOT NULL DEFAULT '',
    label      text        NOT NULL DEFAULT '',
    body       bytea       NOT NULL,
    sha256     bytea       NOT NULL CHECK (octet_length(sha256) = 32),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (namespace, kind, provider, label)
);

-- Credential blobs are only ever stored sealed: AES-256-GCM ciphertext
-- (with its tag), the 96-bit nonce and the id of the key that sealed it.
-- The AAD binds each row to (namespace, provider:label, file).
CREATE TABLE aswap_credentials (
    namespace  text        NOT NULL,
    kind       text        NOT NULL CHECK (kind IN ('credential', 'mcp_auth')),
    provider   text        NOT NULL,
    label      text        NOT NULL DEFAULT '',
    file       text        NOT NULL,
    key_id     text        NOT NULL,
    nonce      bytea       NOT NULL CHECK (octet_length(nonce) = 12),
    ciphertext bytea       NOT NULL CHECK (octet_length(ciphertext) >= 16),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (namespace, kind, provider, label, file)
);

-- Exactly one refresh owner per namespace.
CREATE TABLE aswap_refresh_owner (
    namespace    text        PRIMARY KEY,
    host         text        NOT NULL,
    claimed_at   timestamptz NOT NULL DEFAULT now(),
    heartbeat_at timestamptz NOT NULL DEFAULT now()
);
"#,
)];

/// The newest schema version this release understands.
pub fn latest() -> i32 {
    MIGRATIONS.last().map_or(0, |(version, _)| *version)
}

/// Advisory lock key serializing schema migrations ("aswapmig").
const MIGRATION_LOCK: i64 = 0x6173_7761_706d_6967;

/// Bring the schema up to [`latest`]; returns the version afterwards.
pub fn migrate(client: &mut postgres::Client) -> Result<i32> {
    let mut tx = client
        .transaction()
        .map_err(|_| Error("cannot migrate postgres storage schema"))?;
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK])
        .map_err(|_| Error("cannot migrate postgres storage schema"))?;
    tx.batch_execute(
        "CREATE TABLE IF NOT EXISTS aswap_schema (
             version    integer     PRIMARY KEY,
             applied_at timestamptz NOT NULL DEFAULT now()
         )",
    )
    .map_err(|_| Error("cannot migrate postgres storage schema"))?;
    let current: i32 = tx
        .query_one("SELECT COALESCE(MAX(version), 0) FROM aswap_schema", &[])
        .and_then(|row| row.try_get(0))
        .map_err(|_| Error("cannot migrate postgres storage schema"))?;
    if current > latest() {
        return Err(Error(
            "postgres storage schema is newer than this aswap; upgrade aswap",
        ));
    }
    for (version, sql) in MIGRATIONS.iter().filter(|(v, _)| *v > current) {
        tx.batch_execute(sql)
            .map_err(|_| Error("cannot migrate postgres storage schema"))?;
        tx.execute("INSERT INTO aswap_schema (version) VALUES ($1)", &[version])
            .map_err(|_| Error("cannot migrate postgres storage schema"))?;
    }
    tx.commit()
        .map_err(|_| Error("cannot migrate postgres storage schema"))?;
    Ok(latest())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_strictly_increasing_from_one() {
        for (expected, (version, sql)) in (1..).zip(MIGRATIONS) {
            assert_eq!(*version, expected);
            assert!(!sql.trim().is_empty());
        }
        assert_eq!(latest(), MIGRATIONS.len() as i32);
    }

    #[test]
    fn credentials_table_has_no_plaintext_column() {
        let (_, sql) = MIGRATIONS[0];
        let table = sql
            .split("CREATE TABLE aswap_credentials")
            .nth(1)
            .unwrap()
            .split(");")
            .next()
            .unwrap();
        assert!(table.contains("ciphertext"));
        assert!(table.contains("nonce"));
        assert!(table.contains("key_id"));
        assert!(!table.contains(" body "));
        assert!(!table.contains("sha256"));
    }
}
