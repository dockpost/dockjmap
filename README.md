# Dockjmap

The JMAP provider of [Dockpost](https://github.com/dockpost/dockpost), the open-source,
add-on based mail client: mail with its folders and rules (Sieve), calendars with reminders and
guests, tasks and contacts from JMAP servers such as Stalwart. A message can go out from every address
the server has an identity for.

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
cargo deny --locked check
scripts/dist.sh   # builds the component into dist/, next to addon.toml
```
`wit/provider.wit` is a copy of the contract in Dockpost's
[`wit/`](https://github.com/dockpost/dockpost/tree/main/wit); take a new version of it from
there when Dockpost changes it.

A released Dockpost installs a `dockpost.*` add-on only when it is signed with the project
key, so a package built here does not install there. Dockpost's development builds and
tests take it instead, from a checkout of Dockpost next to this one:

```sh
DOCKPOST_LOCAL_ADDONS=../dockjmap/dist npm run tauri dev   # in ../dockpost
```

CI runs Dockpost's integration tests against Stalwart with the component built here the
same way, from Dockpost's `main` (job `Integration (Stalwart)`).

## Releasing

1. Set `version` in `addon.toml` and commit it.
2. Tag the commit `v` plus that version and push the tag.
3. `.github/workflows/release.yml` tests and builds the component, signs the package with
   Dockpost's project key (the Actions secret `ADDON_SIGNING_KEY`) and publishes it as a
   release. Its summary shows the version's entry: add it under `dockpost.jmap` in
   Dockpost's `registry/v2/index.json` in a pull request.

## Licence

[MPL-2.0](LICENSE).
