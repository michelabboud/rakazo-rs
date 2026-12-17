# Gzip native envelopes: refused until an inflate crate is vetted

ACC-20 decision 3 for N2 is not taken. The native monitoring
route (`POST /api/monitoring/native/{surface}/api/0/envelope/`)
answers `gzip` content-encoded envelopes with a bodyless 400
and forwards nothing, exactly like every other unsupported
encoding. `identity` and unencoded envelopes work as TS.

Native SDKs normally send the envelope unencoded (the iOS and
Android SDKs post raw bodies; gzip only appears when a proxy
compresses in transit). When an inflate crate is vetted and
added, `sanitize_native_envelope` gains a gzip branch after
the 4 MiB decoded cap from the plan, and this note is deleted.
