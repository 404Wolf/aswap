//! `aswap storage status | migrate | verify`.
//!
//! Each command walks the same stores as every other command (the main
//! Claude/Codex store and, if configured, a separate agy store), each as
//! its own namespace. Reports carry record names and counts, never
//! contents, keys or connection passwords.
use super::{BackendKind, Selection, StorageBackend, fs::FsBackend, transfer};
use crate::store::{Store, StoreView};
use crate::{Error, Result};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where `migrate` and `verify` read from and write to.
pub struct Target {
    pub url: Option<String>,
    pub key_file: Option<PathBuf>,
}

/// The rendered result of a command: JSON, human text, and success.
pub struct Outcome {
    pub json: Value,
    pub text: String,
    pub ok: bool,
}

/// The configured selection with CLI overrides, always Postgres.
fn postgres_selection(view: &StoreView, target: &Target) -> Result<Selection> {
    let mut selection = view.storage().clone();
    selection.kind = BackendKind::Postgres;
    if target.url.is_some() {
        selection.url = target.url.clone();
    }
    if selection.url.is_none() {
        return Err(Error(
            "postgres storage needs a url: pass --url, set ASWAP_STORAGE_URL or [storage] url",
        ));
    }
    if let Some(path) = &target.key_file
        && !path.is_absolute()
    {
        return Err(Error("--key-file must be an absolute path"));
    }
    Ok(selection)
}

/// The stores on the file layout, whatever backend is configured.
fn file_stores(view: StoreView) -> Result<Vec<Store>> {
    view.with_storage(Selection::fs()).stores(None)
}

fn role(store: &Store) -> Result<&'static str> {
    let settings = crate::coordination::settings(store)?;
    Ok(if settings.host.is_some() {
        "follower"
    } else if settings.owner {
        "owner"
    } else {
        "refresh-disabled"
    })
}

fn open_destination(
    selection: &Selection,
    store: &Store,
    key_file: Option<&Path>,
) -> Result<Arc<dyn StorageBackend>> {
    super::open(selection, &store.root, store.storage_scope(), key_file)
}

pub fn status(view: StoreView) -> Result<Outcome> {
    let selection = view.storage().clone();
    let host = selection.host_name().ok();
    let mut stores = Vec::new();
    let mut text = vec![format!("backend: {}", selection.kind.as_str())];
    let mut ok = true;
    for store in file_stores(view)? {
        let namespace = selection.namespace_for(store.storage_scope());
        let local_role = role(&store)?;
        let mut entry = json!({
            "namespace": namespace,
            "root": store.root,
            "role": local_role,
        });
        let backend = super::open(&selection, &store.root, store.storage_scope(), None);
        let line = match backend {
            Err(err) => {
                ok = false;
                entry["error"] = json!(err.to_string());
                format!("{namespace}: unavailable ({err})")
            }
            Ok(backend) => {
                entry["location"] = json!(backend.describe());
                entry["key_id"] = json!(backend.key_id());
                match (
                    backend.schema_version(),
                    backend.refresh_owner(),
                    backend.counts(),
                ) {
                    (Ok(schema), Ok(owner), Ok(counts)) => {
                        entry["reachable"] = json!(true);
                        entry["schema_version"] = json!(schema);
                        entry["records"] =
                            counts.iter().map(|(k, n)| (k.clone(), json!(n))).collect();
                        entry["refresh_owner"] = json!(owner.as_ref().map(|o| json!({
                            "host": o.host,
                            "claimed_at": o.claimed_at,
                            "heartbeat_at": o.heartbeat_at,
                        })));
                        let conflict = owner
                            .as_ref()
                            .is_some_and(|o| Some(&o.host) != host.as_ref())
                            && local_role == "owner";
                        if conflict {
                            ok = false;
                        }
                        entry["owner_conflict"] = json!(conflict);
                        let records: i64 = counts.iter().map(|(_, n)| n).sum();
                        format!(
                            "{namespace}: {} ({records} records{}{}), local role {local_role}{}",
                            backend.describe(),
                            schema.map(|v| format!(", schema v{v}")).unwrap_or_default(),
                            backend
                                .key_id()
                                .map(|id| format!(", key {id}"))
                                .unwrap_or_default(),
                            match &owner {
                                Some(o) => format!(", refresh owner {}", o.host),
                                None if selection.kind == BackendKind::Postgres =>
                                    ", no refresh owner recorded".into(),
                                None => String::new(),
                            }
                        )
                    }
                    (schema, owner, counts) => {
                        ok = false;
                        let err = schema
                            .err()
                            .or(owner.err())
                            .or(counts.err())
                            .unwrap_or(Error(""));
                        entry["reachable"] = json!(false);
                        entry["error"] = json!(err.to_string());
                        format!("{namespace}: {} unreachable ({err})", backend.describe())
                    }
                }
            }
        };
        text.push(line);
        stores.push(entry);
    }
    Ok(Outcome {
        json: json!({
            "backend": selection.kind.as_str(),
            "host": host,
            "stores": stores,
            "ok": ok,
        }),
        text: text.join("\n"),
        ok,
    })
}

fn summary(report: &transfer::Report, verb: Option<&str>) -> String {
    let mut lines = vec![format!(
        "{}: {} records, {}{} identical, {} conflicts{}",
        report.namespace,
        report.items.len(),
        verb.map(|verb| format!("{} {verb}, ", report.copied))
            .unwrap_or_default(),
        report.identical,
        report.conflicts,
        if report.verified {
            ", all verified by SHA-256"
        } else {
            ""
        },
    )];
    for item in &report.items {
        if !matches!(item.status, transfer::Status::Identical) || item.copy {
            lines.push(format!(
                "  {:<11} {}{}",
                format!("{:?}", item.status).to_lowercase(),
                item.record,
                if item.copy { " (copy)" } else { "" }
            ));
        }
    }
    lines.join("\n")
}

pub fn migrate(view: StoreView, target: &Target, dry_run: bool, force: bool) -> Result<Outcome> {
    let selection = postgres_selection(&view, target)?;
    let host = selection.host_name()?;
    let mut reports = Vec::new();
    let mut text = Vec::new();
    let mut ok = true;
    for store in file_stores(view)? {
        // The file lock keeps every local writer out while copying.
        let _lock = store.lock()?;
        // Validate the state before copying it anywhere.
        store.load()?;
        let local_role = role(&store)?;
        if local_role == "follower" {
            return Err(Error(
                "only the refresh owner's store moves to postgres; this host is a follower (it keeps a file store and syncs over SSH)",
            ));
        }
        let destination = open_destination(&selection, &store, target.key_file.as_deref())?;
        let owner = destination.refresh_owner()?;
        if local_role == "owner"
            && let Some(owner) = &owner
            && owner.host != host
        {
            return Err(Error(super::OWNER_CONFLICT));
        }
        if !dry_run && local_role == "owner" {
            destination.claim_refresh_owner(&host)?;
        }
        let source = FsBackend::new(store.root.clone());
        let namespace = selection.namespace_for(store.storage_scope());
        let report = transfer::migrate(
            &namespace,
            &source,
            destination.as_ref(),
            &transfer::Options { dry_run, force },
        )?;
        ok &= report.ok;
        text.push(summary(
            &report,
            Some(if dry_run { "to copy" } else { "copied" }),
        ));
        if report.conflicts > 0 && !force {
            text.push(
                "  postgres already holds different data for these records; nothing was written (rerun with --force to overwrite them)".into(),
            );
        }
        reports.push(report);
    }
    if ok && !dry_run {
        text.push(
            "The file store was left unchanged. To switch, set [storage] backend = \"postgres\" in config.toml.".into(),
        );
    }
    Ok(Outcome {
        json: json!({
            "to": "postgres",
            "dry_run": dry_run,
            "host": host,
            "stores": reports,
            "ok": ok,
        }),
        text: text.join("\n"),
        ok,
    })
}

pub fn verify(view: StoreView, target: &Target) -> Result<Outcome> {
    let selection = postgres_selection(&view, target)?;
    let mut reports = Vec::new();
    let mut text = Vec::new();
    let mut ok = true;
    for store in file_stores(view)? {
        // Under the file lock every change has been committed (a store
        // lock commits before it releases), so both copies are settled.
        let _lock = store.lock()?;
        let destination = open_destination(&selection, &store, target.key_file.as_deref())?;
        let source = FsBackend::new(store.root.clone());
        let namespace = selection.namespace_for(store.storage_scope());
        let report = transfer::verify(&namespace, &source, destination.as_ref())?;
        ok &= report.ok;
        text.push(summary(&report, None));
        reports.push(report);
    }
    text.push(if ok {
        "Postgres matches the file store.".into()
    } else {
        "Postgres and the file store differ.".into()
    });
    Ok(Outcome {
        json: json!({"stores": reports, "ok": ok}),
        text: text.join("\n"),
        ok,
    })
}
