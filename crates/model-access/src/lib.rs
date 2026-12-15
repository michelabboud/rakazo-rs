//! Empty foundation crate for model access.
//!
//! The migration foundation creates this crate before any package runs
//! (`docs/plans/muse/00-common.md`, foundation list); MOD-8 fills it with
//! token refresh and linked-key handling and wires the edges to
//! `rakazo-contracts`, `rakazo-core`, `rakazo-auth`, `rakazo-db` and
//! `rakazo-adapters`. Until then it intentionally exposes nothing, so no
//! package can grow model access in the wrong layer.
