# Records implementation

- [Identity](identity.rs) owns wire names, local numbers, ledger high-water and retirement checks, and package symbols. Duplicate active claims on one package name fail before override resolution.
- [Schemas](schema.rs) declares the shared descriptors, typed record links, and deterministic descriptor fingerprints. A native subsystem or game module registers its schema, validator, and current version.
- [Resolution](resolution.rs) checks the selected profile, computes whole-record winners, and verifies the effective graph. Each snapshot owns one package-name table, a dense list of candidate metadata, and a sorted exact-key directory into the candidate list. Bodies remain with the source. A handle holds a weak generation association and a packed key. An interned symbol or packed key is meaningful only in its owning table.
- [Storage](storage.rs) opens and verifies per-package catalogs and record bodies through VFS, and persists package edits and prepared data. [Inspection](storage/inspection.rs) marks unsupported loose source records for read-only inspection and prevents incomplete editor snapshots from serving dependent records.
