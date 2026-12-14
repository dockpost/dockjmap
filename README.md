# Dockjmap

The JMAP provider of [Dockpost](https://github.com/dockpost/dockpost), the open-source,
add-on based mail client: mail, calendars and tasks from JMAP servers such as Stalwart.

It is add-on `dockpost.jmap`, a WebAssembly component (`wasm32-wasip2`) that implements
Dockpost's provider interface, `dockpost:provider`, and builds on the
[`dockpost-jmap`](https://crates.io/crates/dockpost-jmap) and
[`dockpost-model`](https://crates.io/crates/dockpost-model) crates. It moved here from the
Dockpost repository with its history.

## Install

Dockpost offers it in its first-run setup, and under Add-ons → Available add-ons.

## Development

```sh
cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked
cargo build --locked --release --target wasm32-wasip2   # what CI runs
```

The component lands in `target/wasm32-wasip2/release/dockpost_jmap_provider.wasm`.
`wit/provider.wit` is a copy of the contract in Dockpost's
[`wit/`](https://github.com/dockpost/dockpost/tree/main/wit); take a new version of it from
there when Dockpost changes it.

A released Dockpost installs a `dockpost.*` add-on only when it is signed with the project
key, so a package built here does not install there; Dockpost's development builds and
integration tests run this provider instead (see the Development section of Dockpost's
README).

## Releasing

1. Set `version` in `addon.toml` and commit it.
2. Tag the commit `v` plus that version and push the tag.
3. `.github/workflows/release.yml` tests and builds the component, signs the package with
   Dockpost's project key (the Actions secret `ADDON_SIGNING_KEY`) and publishes it as a
   release. Its summary shows the version's entry: add it under `dockpost.jmap` in
   Dockpost's `registry/v2/index.json` in a pull request.

## Licence

[MPL-2.0](LICENSE).
