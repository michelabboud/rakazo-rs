# Dependency vetting: unicode-normalization 0.1.26 (direct, rakazo-core)

ACC-18 adds `unicode-normalization = "0.1.26"` as a direct dependency of
`rakazo-core` for NFC normalization of bot names in export file names
(TS `String.prototype.normalize("NFC")`).

- **Version:** 0.1.26 is the latest stable (released 2026-10-16); pinned
  exactly. It was already in `Cargo.lock` transitively (via stringprep
  and optional sqlx), so the tree gains no new transitive code.
- **Health:** actively maintained (roughly a release every five months,
  Unicode 18 tables), first published 2015, very widely downloaded
  (over 125M recent downloads on the 0.1.22 range).
- **Security:** no known vulnerabilities recorded for the crate
  (vulertsecurity DB, checked 2026-12); pure table-driven data code.
- **Alternatives:** hand-rolling NFC needs the full composition table
  (thousands of entries) — not viable to audit; the unicode-rs crate is
  the canonical implementation and already ships in the lock. No other
  candidate considered.
