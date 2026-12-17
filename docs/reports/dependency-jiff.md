# Dependency vetting: jiff (rule 1.5)

Date: 2026-12-14. Scope: new direct dependency of `rakazo-core`, for
real IANA time-zone validity (`is_valid_iana_timezone`, ACC-23
`update_preferences` P2: TS validates through `Intl.DateTimeFormat`).

## Version pinned

`jiff = "1.1.1"` (latest stable at vetting time, published 2026-12-08).
Default features (platform tzdb with the bundled fallback); no
`tzdb-bundle-always`, so binaries do not embed the full database on
platforms that ship one. The crate is already in the local registry
cache, so `--locked --offline` builds resolve it.

## Security and health

- Latest stable confirmed on crates.io listings (1.1.1, Dec 2026);
  1.0 shipped 2026-11-15 with the author's public promise to stay on
  1.x absent a serious API defect.
- Maintainer: Andrew Gallant (BurntSushi; ripgrep, regex). Actively
  maintained — releases through Dec 2026, bundled IANA tzdb 2026c.
- Adoption: behind `uv` and Cargo itself, per multiple independent
  write-ups found in the search.
- Advisories: none found for jiff in the search results.

## Alternatives weighed

- **chrono-tz 0.10.4** (latest stable 2025-07-11): rejected. The
  search surfaced RUSTSEC-2026-0555 ("chrono-tz is unmaintained; all
  versions affected") and cargo-deny audit write-ups flagging chrono-tz
  (and its chrono base) unmaintained. Rule 1.5 rejects unmaintained
  libraries.
- **OS tzdata (`/usr/share/zoneinfo`)**: rejected — absent on Windows
  and in slim containers; validation would differ per environment.
- **Hand-rolled shape check**: the existing
  `valid_timezone_or_utc` accepts any IANA-shaped name, including
  nonexistent zones ("Mars/Olympus"), which TS `Intl` rejects. That
  is the gap this dependency closes; the shape fallback itself stays
  for the scheduler, which resolves offsets through its own callback.

## Why jiff won

Actively maintained, latest stable pinned, embedded-platform tzdb
with a bundled fallback, no advisories found, and the exact
name-validation semantics TS gets from `Intl.DateTimeFormat`
(jiff's `TimeZone::get` plus the same leading-`+`/`-` rejection TS
applies for fixed offsets).
