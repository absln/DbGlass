# Changelog

English | [简体中文](CHANGELOG_zh.md)

All notable changes to DbGlass are documented in this file. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project follows
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

UI labels are quoted as the app shows them, so this file quotes the English strings;
[`CHANGELOG_zh.md`](CHANGELOG_zh.md) quotes the 简体中文 ones.

## [0.1.28] - 2026-12-22

### Added

- Connection tree: a field row's context menu copies the field name, or the field name with its
  type, with the name quoted for the connection's dialect.

### Changed

- Release: the macOS channel is back — CI builds `macos-arm64` and `macos-x64` `DbGlass.app`
  archives (ad-hoc signed, macOS 12 or newer).
- Mirror: the CNB token is now read from the `CNB_TOKEN` environment secret, so the mirror no
  longer needs a repository-level secret.

## [0.1.27] - 2026-12-17

### Added

- Backup: PostgreSQL tables are now streamed through the server-side `COPY` channel instead of
  `INSERT … VALUES` batches, and restored with `COPY … FROM STDIN` (tables with a
  `GENERATED ALWAYS AS IDENTITY` column keep the `INSERT … OVERRIDING SYSTEM VALUE` path).
  Archives record the row encoding per object; the container moves to format version 2 and
  version 1 archives are no longer read.
- Backup: user-defined types (PostgreSQL enums and domains) are now a 类型 group of their own in
  the object tree, in the archive and in `dbg --objects`, so a restore no longer fails with
  `type "…" does not exist` on tables whose columns use an enum. Types are restored before tables.
- SQL dump: a dumped script now starts with the `CREATE TYPE`/`CREATE DOMAIN` statements its tables
  depend on.
- Backup: expression indexes such as `lower(email)` are dumped with the server's own
  `pg_get_indexdef` text; they used to be dropped from both backups and SQL dumps.

### Fixed

- Connection tree: a click now only selects a row, a double-click expands it (a table also opens
  its data grid and its field list) and every chevron expands on its own — connections, databases,
  groups, categories and tables used to mix single-click, double-click and chevron behaviour.

## [0.1.26] - 2026-12-17

### Added

- Connection tree: a chevron on every table and view row opens its column level — name, type and
  primary key, read on demand through the same cache the editor's completion uses.
- SQL editor: dragging a table, view or column out of the connection tree pastes its
  dialect-quoted name (`"public"."users"`, `[dbo].[users]`, `` `users` ``) at the caret, as one
  undoable edit.

### Changed

- Backup: the container extension is `.dbbak`; the file magic is `DBBACKUP`.
- Connection tree: long column types are ellipsized, with the full text in a hover tooltip.
- The interface ships English and Simplified Chinese only.

### Fixed

- Connection tree: expanding a table's columns crashed the app with a GPUI double-borrow.

### Removed

- The VuePress documentation site and its Pages workflow.
- The macOS release channel: CI publishes Windows and Linux archives only.
- The development scripts under `tools/` (fake-data seeders, the proxy labs and the benchmark
  harness).
