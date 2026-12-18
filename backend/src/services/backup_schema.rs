//! Librarian's versioned backup identity preserves two distinct pinned ORM contracts.
//!
//! The manifest SHA-256 and HMAC seal cover both this opaque identity and manifest
//! metadata. The physical component is the introspected SchemaModel fingerprint,
//! normalized solely for `graphql-orm`'s narrow pre-0.92 SQLite text-timestamp
//! default retention rule (`unixepoch()` vs `strftime('%Y-%m-%dT%H:%M:%f000Z','now')`
//! on `TEXT` columns whose current entity default is `strftime(...)`), so an
//! additively migrated database restores cleanly to a fresh staging target while
//! keeping strict validation of types, nullability, defaults, constraints, and
//! indexes. When a live database still retains those pre-0.92 defaults, its exact
//! unnormalized physical fingerprint is recorded in authenticated manifest metadata
//! (`librarian.backup/source_physical_schema_hash`) so reviewed schema migrations
//! continue to verify the exact live source hash. The descriptor component retains
//! logical types, field mappings and backup policies. The pinned backup orchestrator
//! compares the complete string before restore, including dry runs. Neither component
//! is a substitute for the other.
use std::collections::BTreeMap;

use anyhow::{Result, bail, ensure};
use graphql_orm::graphql::orm::{SchemaModel, canonicalize_column_default_expression};

const IDENTITY_VERSION: &str = "librarian-schema-v1";

/// Authenticated manifest metadata key recording the exact unnormalized live
/// SQLite `SchemaModel::stable_hash()` whenever it differs from the canonical
/// restore physical hash (because the source database retains pre-0.92
/// `unixepoch()` text-timestamp defaults).
pub(super) const SOURCE_PHYSICAL_SCHEMA_HASH_METADATA_KEY: &str =
    "librarian.backup/source_physical_schema_hash";

/// Pre-0.92 `graphql-orm` SQLite implicit default for `TEXT` `created_at`/`updated_at`
/// columns (`migrations/diff.rs` retains this without planning `AlterColumn`).
const SQLITE_PRE_092_TEXT_TIMESTAMP_DEFAULT: &str = "unixepoch()";

/// Current `graphql-orm` SQLite implicit default for `TEXT` `created_at`/`updated_at`
/// columns.
const SQLITE_CURRENT_TEXT_TIMESTAMP_DEFAULT: &str = "strftime('%Y-%m-%dT%H:%M:%f000Z','now')";

pub(super) fn canonical_backend(backend: &str) -> Result<&'static str> {
    match backend {
        // The pinned ORM uses Debug for DatabaseBackend; the backup adapter's
        // documented backend identifier and Librarian's verifier use lowercase.
        "Sqlite" | "sqlite" => Ok("sqlite"),
        _ => bail!("Unsupported Librarian backup backend {backend:?}; expected sqlite"),
    }
}

/// Both pinned ORM hash functions emit 16 lowercase hexadecimal FNV-1a64 digits.
pub(super) fn is_valid_schema_hash_component(hash: &str) -> bool {
    hash.len() == 16
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SchemaIdentity<'a> {
    pub physical_schema_hash: &'a str,
    pub descriptor_schema_hash: &'a str,
}

impl<'a> SchemaIdentity<'a> {
    pub fn new(physical_schema_hash: &'a str, descriptor_schema_hash: &'a str) -> Self {
        Self {
            physical_schema_hash,
            descriptor_schema_hash,
        }
    }

    pub fn encode(&self) -> String {
        format!(
            "{IDENTITY_VERSION}:{}:{}",
            self.physical_schema_hash, self.descriptor_schema_hash
        )
    }

    pub fn parse(identity: &'a str) -> Result<Self> {
        let mut parts = identity.split(':');
        ensure!(
            parts.next() == Some(IDENTITY_VERSION),
            "Backup has no supported physical/descriptor schema identity; create a new full backup with a qualified source-schema recovery build"
        );
        let physical = parts.next().unwrap_or_default();
        let descriptor = parts.next().unwrap_or_default();
        // Both pinned functions produce lowercase, sixteen-digit FNV-1a64
        // fingerprints. A future format/algorithm needs a distinct version.
        ensure!(
            parts.next().is_none()
                && is_valid_schema_hash_component(physical)
                && is_valid_schema_hash_component(descriptor),
            "Malformed versioned Librarian backup schema identity"
        );
        Ok(Self::new(physical, descriptor))
    }
}

/// Returns the exact live source physical schema hash attested by a verified
/// manifest, preferring the authenticated `source_physical_schema_hash` metadata
/// entry when present and failing closed if it is malformed.
pub(super) fn attested_source_physical_hash<'a>(
    identity: &'a SchemaIdentity<'a>,
    metadata: &'a BTreeMap<String, String>,
) -> Result<&'a str> {
    if let Some(raw) = metadata.get(SOURCE_PHYSICAL_SCHEMA_HASH_METADATA_KEY) {
        ensure!(
            is_valid_schema_hash_component(raw),
            "Malformed source physical schema hash in backup manifest metadata"
        );
        Ok(raw.as_str())
    } else {
        Ok(identity.physical_schema_hash)
    }
}

/// Normalizes an introspected SQLite `SchemaModel` solely for `graphql-orm`'s
/// directional pre-0.92 text-timestamp default retention rule: a `TEXT` column
/// whose live default is `unixepoch()` and whose entity target default is
/// `strftime('%Y-%m-%dT%H:%M:%f000Z','now')` is normalized to the current
/// timestamp default. All types, nullability, keys, non-timestamp defaults,
/// check constraints, foreign keys, and indexes remain untouched.
pub(super) fn canonical_restore_physical_schema(
    physical: &SchemaModel,
    target: &SchemaModel,
) -> SchemaModel {
    rewrite_sqlite_text_timestamp_defaults(
        physical,
        target,
        SQLITE_PRE_092_TEXT_TIMESTAMP_DEFAULT,
        SQLITE_CURRENT_TEXT_TIMESTAMP_DEFAULT,
    )
}

/// Produces the exact pre-0.92 SQLite equivalent of `physical` by rewriting
/// current `strftime('%Y-%m-%dT%H:%M:%f000Z','now')` defaults on entity-declared
/// `TEXT` timestamp columns back to `unixepoch()`. Used strictly to verify
/// already-sealed pre-fix `librarian-schema-v1` snapshots created on a pre-0.92
/// migrated database before metadata attestation existed.
pub(super) fn pre_092_physical_schema(physical: &SchemaModel, target: &SchemaModel) -> SchemaModel {
    rewrite_sqlite_text_timestamp_defaults(
        physical,
        target,
        SQLITE_CURRENT_TEXT_TIMESTAMP_DEFAULT,
        SQLITE_PRE_092_TEXT_TIMESTAMP_DEFAULT,
    )
}

fn rewrite_sqlite_text_timestamp_defaults(
    physical: &SchemaModel,
    target: &SchemaModel,
    from_default: &str,
    to_default: &str,
) -> SchemaModel {
    let target_tables: BTreeMap<&str, BTreeMap<&str, (&str, Option<String>)>> = target
        .tables
        .iter()
        .map(|table| {
            let columns = table
                .columns
                .iter()
                .map(|column| {
                    (
                        column.name.as_str(),
                        (
                            column.sql_type.as_str(),
                            column
                                .default
                                .as_deref()
                                .map(canonicalize_column_default_expression),
                        ),
                    )
                })
                .collect();
            (table.table_name.as_str(), columns)
        })
        .collect();

    let mut normalized = physical.clone();
    for table in &mut normalized.tables {
        let Some(target_columns) = target_tables.get(table.table_name.as_str()) else {
            continue;
        };
        for column in &mut table.columns {
            let Some((target_sql_type, target_default)) = target_columns.get(column.name.as_str())
            else {
                continue;
            };
            if !column.sql_type.eq_ignore_ascii_case("TEXT")
                || !target_sql_type.eq_ignore_ascii_case("TEXT")
            {
                continue;
            }
            if target_default.as_deref() != Some(SQLITE_CURRENT_TEXT_TIMESTAMP_DEFAULT) {
                continue;
            }
            let live_default = column
                .default
                .as_deref()
                .map(canonicalize_column_default_expression);
            if live_default.as_deref() == Some(from_default) {
                column.default = Some(to_default.to_string());
            }
        }
    }
    normalized
}
