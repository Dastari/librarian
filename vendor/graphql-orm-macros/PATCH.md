# Vendored macro package (no source changes)

Source: graphql-orm 0.343.1, workspace tag `workspace-2026.12.18.1`, revision
`e00cd89b`, `crates/graphql-orm-macros`. The MIT license is included.
Runtime/storage/backup crates use the same tag.

The Rust source is upstream's, unchanged. Only the manifest differs: it expands
inherited workspace dependencies and lints into standalone entries with matching
version ranges, so this crate builds independently and can run its own
`--locked --features schema-export-only` test target. The copy stays in the tree
because the recovery rehearsal (`scripts/rehearsal-dispatch-stage.py`) replaces
`src/schema_export.rs` in an isolated source copy.

The former local `trusted_filter` option is now upstream as
`#[graphql_orm(private, filter = "repository")]`: a private field stays
filterable through the generated Rust `WhereInput` and is absent from the GraphQL
schema. `RefreshToken.token_hash` and the password reset token use it, so their
stores find a row with one indexed read and no API caller can match on it.

## Optional schema export mode (upstream)

`schema-export-only` remains **off by default**. The backend forwards its
same-named feature through an optional direct path dependency on this package,
unifying that host feature with the ORM's transitive proc-macro dependency.

`src/schema_export.rs` postprocesses generated `GraphQLOperations` and
`GraphQLRelations` syntax trees (including `RepositoryEntity` operations),
replacing async and Future/Stream runtime bodies with panicking stubs while
preserving all signatures, types, attributes, defaults, metadata, and schema
registrations. With the feature disabled, expansion is returned verbatim.

The backend binary and unit/doctest builds emit `compile_error!` under this
feature, and `run()` fails closed before starting Tokio/services. Use it only
for dedicated SDL export tooling (`--example export-schema --features
schema-export-only`) and verify SDL parity against the normal runtime schema.
