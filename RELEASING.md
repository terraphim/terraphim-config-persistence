# Releasing

The crates in this workspace are published to two registries. The committed
manifests are written for crates.io; the terraphim registry release applies
an override at publish time and never changes the committed files.

## Inter-set terraphim dependencies

These dependencies come from other Terraphim repositories (terraphim-core) or
from this workspace. In the committed manifests they carry no `registry` key,
so cargo resolves them from crates.io.

- `terraphim_config`: `terraphim_rolegraph`, `terraphim_types`,
  `terraphim_automata`, `terraphim_persistence` and `terraphim_settings`
- `terraphim_persistence`: `terraphim_settings`, `terraphim_types`
- `terraphim_settings`: `terraphim_onepassword_cli` (optional)
- `terraphim_atomic_client`, `terraphim_onepassword_cli`: none

The publish script prints this list from `cargo metadata` on every run. A new
terraphim dependency declared on one line (`name = "1.0"` or
`name = { ... }`) is rewritten without editing the script; one declared as a
`[dependencies.name]` table is not rewritten, and the script stops with an
error naming it.

## Channel 1: crates.io

Run the `Publish Crates` workflow (`.github/workflows/publish-crates.yml`)
with the crate names in dependency order. It publishes straight from the
committed manifests, so every terraphim dependency resolves from crates.io.
Leave `dry_run` at `true` first.

## Channel 2: the terraphim registry

Fleet consumers (terraphim-tinyclaw and others) take `terraphim_types` and
the rest of terraphim-core from the terraphim registry at
`git.terraphim.cloud`. A crate published there must name that registry for
every terraphim dependency, or the consumer builds two copies of
`terraphim_types` and trait implementations stop matching (this is why
`terraphim_persistence` 1.21.0 was yanked).

Always publish to the terraphim registry with the script:

```bash
# Dry run (the default): package, check, then cargo publish --dry-run.
bash scripts/publish-terraphim-registry.sh terraphim_persistence

# Publish for real, from a clean work tree.
bash scripts/publish-terraphim-registry.sh --execute terraphim_persistence
```

The script:

1. copies the work tree (tracked and untracked, not ignored files, plus any
   local `Cargo.lock`) to a temporary directory;
2. in the copy only, adds `registry = "terraphim"` to every dependency whose
   name starts with `terraphim_` or `terraphim-`, in every workspace
   manifest, and fails if `cargo metadata` still shows one resolving from
   anywhere else;
3. runs `cargo package -p CRATE --registry terraphim --locked` and checks the
   `Cargo.toml` inside `target/package/CRATE-VERSION.crate`: every terraphim
   dependency must carry the terraphim `registry-index`, or the script stops;
4. runs `cargo publish -p CRATE --registry terraphim --locked`, with
   `--dry-run` unless `--execute` was given.

Set `TERRAPHIM_REGISTRY_INDEX` to use a different index URL. Publishing
needs a token for the `terraphim` registry in the cargo credential store.

To check a `.crate` file built some other way:

```bash
bash scripts/publish-terraphim-registry.sh --check-crate path/to/CRATE-VERSION.crate
```

The script's tests run offline over temporary manifests and archives:

```bash
bash scripts/test-publish-terraphim-registry.sh
```

Publish dependencies before their dependents, for example
`terraphim_onepassword_cli`, then `terraphim_settings`, then
`terraphim_persistence`, then `terraphim_config`, skipping any version
already present in the registry.
