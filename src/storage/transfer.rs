//! Copying a store between backends, and checking two copies agree.
//!
//! Migration never deletes or modifies the source. It reads every record,
//! refuses to overwrite a destination record that differs unless forced,
//! writes everything in one transaction, then reads each record back from
//! the destination (decrypting credentials) and compares SHA-256 digests.
//! Reports name records (`credential/claude/work/.credentials.json`) and
//! digests of non-secret records only; contents never appear.
use super::{Change, Key, StorageBackend, crypto};
use crate::{Error, Result};
use serde::Serialize;

/// Where a record stands in the destination before or after a copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Not in the destination yet.
    Missing,
    /// Byte-identical (SHA-256) in both.
    Identical,
    /// Present in both with different contents.
    Different,
    /// Only in the destination.
    Extra,
    /// Present in the destination but it cannot be read (tampered, wrong
    /// key, integrity failure).
    Unreadable,
}

#[derive(Debug, Serialize)]
pub struct Item {
    pub record: String,
    pub kind: &'static str,
    pub status: Status,
    pub bytes: usize,
    /// SHA-256 of the source bytes, for non-secret records only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// For migrations: whether the record was (or would be) written.
    pub copy: bool,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub namespace: String,
    pub source: String,
    pub destination: String,
    pub dry_run: bool,
    pub items: Vec<Item>,
    /// Records written (or that would be written on a dry run).
    pub copied: usize,
    pub identical: usize,
    pub conflicts: usize,
    /// After a real copy: every record re-read and matched.
    pub verified: bool,
    pub ok: bool,
}

pub struct Options {
    pub dry_run: bool,
    /// Overwrite destination records whose contents differ.
    pub force: bool,
}

/// The source's records with their bytes. The switch gate is a transient
/// queue of running supervisors and is not copied.
fn source_records(source: &dyn StorageBackend) -> Result<Vec<(Key, Vec<u8>)>> {
    let mut records = Vec::new();
    for key in source.keys()? {
        if key == Key::SwitchGate {
            continue;
        }
        let bytes = source
            .read(&key)?
            .ok_or(Error("a source record vanished while reading; retry"))?;
        records.push((key, bytes));
    }
    Ok(records)
}

fn compare(destination: &dyn StorageBackend, key: &Key, bytes: &[u8]) -> Status {
    match destination.read(key) {
        Ok(None) => Status::Missing,
        Ok(Some(other)) if crypto::sha256(&other) == crypto::sha256(bytes) => Status::Identical,
        Ok(Some(_)) => Status::Different,
        Err(_) => Status::Unreadable,
    }
}

fn item(key: &Key, bytes: &[u8], status: Status, copy: bool) -> Item {
    Item {
        record: key.display(),
        kind: key.kind(),
        status,
        bytes: bytes.len(),
        sha256: (!key.is_secret()).then(|| crypto::sha256_hex(bytes)),
        copy,
    }
}

/// Copy every record from `source` into `destination`.
pub fn migrate(
    namespace: &str,
    source: &dyn StorageBackend,
    destination: &dyn StorageBackend,
    options: &Options,
) -> Result<Report> {
    let records = source_records(source)?;
    let mut items = Vec::new();
    let mut conflicts = 0;
    let mut identical = 0;
    for (key, bytes) in &records {
        let status = compare(destination, key, bytes);
        let conflict = matches!(status, Status::Different | Status::Unreadable);
        if conflict {
            conflicts += 1;
        }
        if status == Status::Identical {
            identical += 1;
        }
        let copy = status == Status::Missing || (conflict && options.force);
        items.push(item(key, bytes, status, copy));
    }
    let blocked = conflicts > 0 && !options.force;
    let copied = items.iter().filter(|i| i.copy).count();
    let mut report = Report {
        namespace: namespace.to_owned(),
        source: source.describe(),
        destination: destination.describe(),
        dry_run: options.dry_run,
        items,
        copied,
        identical,
        conflicts,
        verified: false,
        ok: !blocked,
    };
    if options.dry_run || blocked {
        return Ok(report);
    }
    let changes: Vec<Change<'_>> = records
        .iter()
        .zip(&report.items)
        .filter(|(_, item)| item.copy)
        .map(|((key, bytes), _)| Change::Put(key, bytes))
        .collect();
    destination.apply(&changes)?;
    // Read everything back through the destination's own decoding.
    let mut verified = true;
    for ((key, bytes), item) in records.iter().zip(report.items.iter_mut()) {
        let status = compare(destination, key, bytes);
        if status != Status::Identical {
            verified = false;
        }
        item.status = status;
    }
    report.verified = verified;
    report.ok = verified;
    Ok(report)
}

/// Compare two copies record by record without writing anything.
pub fn verify(
    namespace: &str,
    source: &dyn StorageBackend,
    destination: &dyn StorageBackend,
) -> Result<Report> {
    let records = source_records(source)?;
    let mut items: Vec<Item> = records
        .iter()
        .map(|(key, bytes)| item(key, bytes, compare(destination, key, bytes), false))
        .collect();
    for key in destination.keys()? {
        if key == Key::SwitchGate || records.iter().any(|(k, _)| *k == key) {
            continue;
        }
        let status = match destination.read(&key) {
            Ok(_) => Status::Extra,
            Err(_) => Status::Unreadable,
        };
        items.push(Item {
            record: key.display(),
            kind: key.kind(),
            status,
            bytes: 0,
            sha256: None,
            copy: false,
        });
    }
    let identical = items
        .iter()
        .filter(|i| i.status == Status::Identical)
        .count();
    let conflicts = items
        .iter()
        .filter(|i| matches!(i.status, Status::Different | Status::Unreadable))
        .count();
    let ok = items.iter().all(|i| matches!(i.status, Status::Identical));
    Ok(Report {
        namespace: namespace.to_owned(),
        source: source.describe(),
        destination: destination.describe(),
        dry_run: true,
        items,
        copied: 0,
        identical,
        conflicts,
        verified: ok,
        ok,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Provider;
    use crate::storage::fs::FsBackend;

    fn seeded() -> (tempfile::TempDir, FsBackend, FsBackend) {
        let dir = tempfile::tempdir().unwrap();
        let source = FsBackend::new(dir.path().join("source"));
        let destination = FsBackend::new(dir.path().join("destination"));
        source
            .write(
                &Key::State,
                br#"{"accounts":[{"provider":"claude","label":"work"}],"active":{}}"#,
            )
            .unwrap();
        source
            .write(
                &Key::Credential {
                    provider: Provider::Claude,
                    label: "work".into(),
                    file: ".credentials.json",
                },
                br#"{"claudeAiOauth":{"accessToken":"synthetic-access"}}"#,
            )
            .unwrap();
        source
            .write(
                &Key::Usage {
                    provider: Provider::Claude,
                    label: "work".into(),
                },
                b"{}",
            )
            .unwrap();
        source
            .write(&Key::Coordination, br#"{"owner":true}"#)
            .unwrap();
        source.write(&Key::SwitchGate, br#"{"queue":[]}"#).unwrap();
        (dir, source, destination)
    }

    #[test]
    fn dry_run_writes_nothing() {
        let (_dir, source, destination) = seeded();
        let report = migrate(
            "main",
            &source,
            &destination,
            &Options {
                dry_run: true,
                force: false,
            },
        )
        .unwrap();
        assert!(report.ok && report.dry_run && !report.verified);
        assert_eq!(report.copied, 4, "switch gate is not copied");
        assert!(destination.keys().unwrap().is_empty());
        assert!(!destination.root().exists());
    }

    #[test]
    fn migration_copies_verifies_and_keeps_the_source() {
        let (_dir, source, destination) = seeded();
        let before: Vec<_> = source
            .keys()
            .unwrap()
            .into_iter()
            .map(|k| (k.clone(), source.read(&k).unwrap()))
            .collect();
        let report = migrate(
            "main",
            &source,
            &destination,
            &Options {
                dry_run: false,
                force: false,
            },
        )
        .unwrap();
        assert!(report.ok && report.verified, "{report:?}");
        assert_eq!(report.copied, 4);
        let after: Vec<_> = source
            .keys()
            .unwrap()
            .into_iter()
            .map(|k| (k.clone(), source.read(&k).unwrap()))
            .collect();
        assert_eq!(before, after, "the source is never modified");
        let check = verify("main", &source, &destination).unwrap();
        assert!(check.ok, "{check:?}");
        // Secrets never carry a digest in reports.
        for item in &check.items {
            assert_eq!(item.sha256.is_some(), item.kind != "credential");
        }
        // Running again copies nothing.
        let again = migrate(
            "main",
            &source,
            &destination,
            &Options {
                dry_run: false,
                force: false,
            },
        )
        .unwrap();
        assert_eq!((again.copied, again.identical), (0, 4));
    }

    #[test]
    fn conflicts_block_unless_forced() {
        let (_dir, source, destination) = seeded();
        destination.write(&Key::Coordination, b"{}").unwrap();
        let options = Options {
            dry_run: false,
            force: false,
        };
        let report = migrate("main", &source, &destination, &options).unwrap();
        assert!(!report.ok);
        assert_eq!(report.conflicts, 1);
        assert_eq!(
            destination.read(&Key::Coordination).unwrap().unwrap(),
            b"{}",
            "a blocked migration writes nothing"
        );
        assert_eq!(destination.read(&Key::State).unwrap(), None);
        let forced = migrate(
            "main",
            &source,
            &destination,
            &Options {
                dry_run: false,
                force: true,
            },
        )
        .unwrap();
        assert!(forced.ok && forced.verified);
        assert_eq!(
            destination.read(&Key::Coordination).unwrap().unwrap(),
            br#"{"owner":true}"#
        );
    }

    #[test]
    fn verify_reports_drift() {
        let (_dir, source, destination) = seeded();
        migrate(
            "main",
            &source,
            &destination,
            &Options {
                dry_run: false,
                force: false,
            },
        )
        .unwrap();
        let cred = Key::Credential {
            provider: Provider::Claude,
            label: "work".into(),
            file: ".credentials.json",
        };
        destination.write(&cred, b"tampered").unwrap();
        destination
            .write(
                &Key::McpAuth {
                    provider: Provider::Codex,
                },
                b"{}",
            )
            .unwrap();
        source.remove(&Key::Coordination).unwrap();
        let report = verify("main", &source, &destination).unwrap();
        assert!(!report.ok);
        let status = |record: &str| {
            report
                .items
                .iter()
                .find(|i| i.record == record)
                .map(|i| i.status)
        };
        assert_eq!(
            status("credential/claude/work/.credentials.json"),
            Some(Status::Different)
        );
        assert_eq!(status("mcp_auth/codex/mcp-auth.json"), Some(Status::Extra));
        assert_eq!(status("coordination"), Some(Status::Extra));
        assert_eq!(status("state"), Some(Status::Identical));
    }
}
