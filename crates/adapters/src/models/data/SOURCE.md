# Model catalog data

`catalog.json` is generated from `@earendil-works/pi-ai` 1.7.0
(npm package; MIT — see `LICENSE`, taken from the upstream
repository `github.com/earendil-works/pi` at tag `v1.7.0`,
`packages/ai`).

Shape: `{"version":"1.7.0","providers":[{"id","name","apiKey","oauth","models"}]}`
in the package's `builtinProviders()` order; `models` are each
provider's `getModels()` (chat models only) as the package gives
them.

Regenerate: run the package's data through a Node script calling
`builtinProviders()` and `listPiCatalog()` (Rakazo adapters) with
every `RAKAZO_*`/`PI_DEFAULT_*` variable unset, writing
`catalog.json` here and `catalog.golden.json` under
`crates/adapters/tests/fixtures/`.
