# Local macro patch: trusted filters on private fields

Source: graphql-orm 0.336.0, workspace tag `workspace-2026.12.16.3`, revision
`f951d9e6d33de3b0e837053c2d8282a36c49816c`, `crates/graphql-orm-macros`.
The MIT license is included. Runtime/storage/backup crates use the same tag.

The manifest expands inherited workspace dependencies and lints into standalone
entries with matching version ranges so this vendored crate builds independently
and can run its own `--locked --features schema-export-only` test target.

## Optional schema export mode (upstream)

`schema-export-only` is now built into upstream `graphql-orm-macros` (since
0.92.0) and retained verbatim here. It remains **off by default**. The backend
forwards its same-named feature through an optional direct path dependency on
this patched macro package, unifying that host feature with the ORM's transitive
proc-macro dependency.

`src/schema_export.rs` postprocesses generated `GraphQLOperations` and
`GraphQLRelations` syntax trees (including `RepositoryEntity` operations),
replacing async and Future/Stream runtime bodies with panicking stubs while
preserving all signatures, types, attributes, defaults, metadata, and schema
registrations. With the feature disabled, upstream expansion is returned
verbatim.

The backend binary and unit/doctest builds emit `compile_error!` under this
feature, and `run()` fails closed before starting Tokio/services. Use it only
for dedicated SDL export tooling (`--example export-schema --features
schema-export-only`) and verify SDL parity against the normal runtime schema.

## Trusted (Rust-only) filters on private fields (local patch)

`#[graphql_orm(private, trusted_filter)]` (with `#[filterable(type = "...")]`)
keeps a private field filterable through the generated Rust `WhereInput` while
marking that `WhereInput` field `#[graphql(skip)]`, keeping `ColumnDef.is_filterable`
false, and excluding it from generated public input metadata so it is absent from
the GraphQL schema and GraphQL callers can never set it. Outputs, ordering,
subscriptions, and inputs stay private as with plain `private`.

Used by `RefreshToken.token_hash` so the trusted credential store finds a refresh
token with one indexed, bounded repository read (librarian #92). The option is
rejected on non-private or non-filterable fields.
