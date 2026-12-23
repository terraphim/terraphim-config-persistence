#!/usr/bin/env bash
# Publish one crate of this workspace to the Terraphim Gitea registry.
#
# The committed manifests are crates.io-ready: inter-set terraphim
# dependencies carry no `registry` key, so `publish-crates.yml` can publish
# them to crates.io. A crate packaged from those manifests for the terraphim
# registry would name crates.io for every terraphim dependency, and consumers
# that take `terraphim_types` from the terraphim registry would end up with
# two copies of it (terraphim_persistence 1.21.0 was yanked for this).
#
# This script therefore works on a temporary copy of the workspace, adds
# `registry = "terraphim"` to every terraphim dependency in the copy only,
# packages the crate, and refuses to go further unless the packaged
# Cargo.toml names the terraphim registry for every terraphim dependency.
#
# Usage:
#   bash scripts/publish-terraphim-registry.sh CRATE              # dry run (default)
#   bash scripts/publish-terraphim-registry.sh --execute CRATE    # really publish
#   bash scripts/publish-terraphim-registry.sh --check-crate FILE.crate
#
# Environment:
#   TERRAPHIM_REGISTRY_INDEX  index URL of the terraphim registry
#                             (default: the git.terraphim.cloud sparse index)
#
# Requires: git, cargo, jq, tar.

set -euo pipefail

TERRAPHIM_REGISTRY_INDEX="${TERRAPHIM_REGISTRY_INDEX:-sparse+https://git.terraphim.cloud/api/packages/terraphim/cargo/}"

log() { printf '%s\n' "$*" >&2; }
die() {
    log "error: $*"
    exit 1
}

usage() {
    sed -n '/^# Usage:/,/^# Requires:/p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//' >&2
}

# Copy the files cargo would see (tracked plus untracked, not ignored) of the
# git work tree SRC into the empty directory DEST, plus a local Cargo.lock.
copy_workspace() {
    local src="$1" dest="$2"
    (cd "$src" && git ls-files -z --cached --others --exclude-standard) |
        tar -C "$src" --null --ignore-failed-read -T - -cf - |
        tar -C "$dest" -xf -
    if [[ -f "$src/Cargo.lock" ]]; then
        cp "$src/Cargo.lock" "$dest/Cargo.lock"
    fi
}

# Add `registry = "terraphim"` to every terraphim dependency declared on a
# single line in the manifest FILE, in either inline-table or version-string
# form. Declarations that already name a registry are left alone. Anything
# this does not rewrite is caught by check_workspace_registries.
add_registry_override() {
    local file="$1"
    sed -E -i \
        -e '/^[[:space:]]*terraphim[_-][A-Za-z0-9_-]*[[:space:]]*=[[:space:]]*\{/{/registry[[:space:]]*=/!s/\{[[:space:]]*/{ registry = "terraphim", /}' \
        -e 's/^([[:space:]]*terraphim[_-][A-Za-z0-9_-]*[[:space:]]*=[[:space:]]*)("[^"]*")[[:space:]]*$/\1{ version = \2, registry = "terraphim" }/' \
        "$file"
}

# Make the terraphim registry known to cargo inside the copy DIR.
configure_registry() {
    local dir="$1" config="$1/.cargo/config.toml"
    mkdir -p "$dir/.cargo"
    if [[ -f "$config" && "$(<"$config")" == *"[registries.terraphim]"* ]]; then
        return
    fi
    printf '\n[registries.terraphim]\nindex = "%s"\n' "$TERRAPHIM_REGISTRY_INDEX" >>"$config"
}

# Read `cargo metadata` JSON on stdin and print one tab-separated line per
# terraphim dependency: package, dependency, kind, registry ("crates.io"
# when the dependency names no registry).
terraphim_dependencies() {
    jq -r '
        .packages[] as $p
        | $p.dependencies[]
        | select(.name | test("^terraphim[_-]"))
        | [$p.name, .name, (.kind // "normal"), (.registry // "crates.io")]
        | @tsv'
}

# Print the terraphim dependencies in the cargo metadata JSON file JSON and
# fail if any of them names a registry other than the terraphim registry.
# LABEL describes what is being checked in the output.
check_registries() {
    local json="$1" label="$2" bad=0 count=0 pkg dep kind registry deps
    # Run jq on its own so a failure stops the check instead of reading as
    # "no terraphim dependencies".
    deps="$(terraphim_dependencies <"$json")" || {
        log "error: could not read the dependencies of $label"
        return 1
    }
    log "terraphim dependencies in $label:"
    while IFS=$'\t' read -r pkg dep kind registry; do
        [[ -n "$pkg" ]] || continue
        count=$((count + 1))
        if [[ "$registry" == "$TERRAPHIM_REGISTRY_INDEX" ]]; then
            log "  ok   $pkg -> $dep ($kind): terraphim"
        else
            log "  FAIL $pkg -> $dep ($kind): $registry"
            bad=$((bad + 1))
        fi
    done <<<"$deps"
    if ((count == 0)); then
        log "  (none)"
    fi
    if ((bad > 0)); then
        log "error: $bad terraphim dependencies in $label do not point at the terraphim registry ($TERRAPHIM_REGISTRY_INDEX)"
        return 1
    fi
}

# Check every workspace manifest under DIR before packaging.
check_workspace_registries() {
    local dir="$1" json
    json="$(mktemp)"
    cargo metadata --no-deps --format-version 1 --manifest-path "$dir/Cargo.toml" >"$json"
    local status=0
    check_registries "$json" "the rewritten workspace" || status=$?
    rm -f "$json"
    return "$status"
}

# Check the Cargo.toml packaged inside the .crate file CRATE_FILE: this is the
# manifest consumers resolve dependencies from.
check_crate() {
    local crate_file="$1" scratch json status=0
    [[ -f "$crate_file" ]] || die "no such crate file: $crate_file"
    scratch="$(mktemp -d)"
    if ! tar -xzf "$crate_file" -C "$scratch"; then
        rm -rf "$scratch"
        die "could not unpack $crate_file"
    fi
    local manifest
    manifest="$(printf '%s\n' "$scratch"/*/Cargo.toml)"
    if [[ ! -f "$manifest" ]]; then
        rm -rf "$scratch"
        die "no Cargo.toml at the top of $crate_file"
    fi
    json="$scratch/metadata.json"
    if ! cargo metadata --no-deps --offline --format-version 1 --manifest-path "$manifest" >"$json"; then
        rm -rf "$scratch"
        die "cargo could not read the packaged manifest in $crate_file"
    fi
    check_registries "$json" "packaged $(basename "$crate_file")" || status=$?
    rm -rf "$scratch"
    return "$status"
}

package_version() {
    local dir="$1" crate="$2"
    cargo metadata --no-deps --format-version 1 --manifest-path "$dir/Cargo.toml" |
        jq -r --arg c "$crate" '.packages[] | select(.name == $c) | .version'
}

target_directory() {
    local dir="$1"
    cargo metadata --no-deps --format-version 1 --manifest-path "$dir/Cargo.toml" |
        jq -r '.target_directory'
}

main() {
    local execute=0 crate=""
    while (($# > 0)); do
        case "$1" in
        --execute) execute=1 ;;
        --dry-run) execute=0 ;;
        --check-crate)
            (($# == 2)) || die "--check-crate takes exactly one .crate file"
            check_crate "$2"
            return
            ;;
        -h | --help)
            usage
            return
            ;;
        -*) die "unknown option: $1" ;;
        *)
            [[ -z "$crate" ]] || die "only one crate may be published per run"
            crate="$1"
            ;;
        esac
        shift
    done
    [[ -n "$crate" ]] || {
        usage
        exit 2
    }

    local root
    root="$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)"
    if ((execute)) && [[ -n "$(git -C "$root" status --porcelain)" ]]; then
        die "the work tree has uncommitted changes; commit them before publishing"
    fi

    local work
    work="$(mktemp -d "${TMPDIR:-/tmp}/terraphim-publish.XXXXXX")"
    # shellcheck disable=SC2064
    trap "rm -rf '$work'" EXIT
    log "copying the workspace to $work"
    copy_workspace "$root" "$work"

    local manifest
    while IFS= read -r manifest; do
        add_registry_override "$work/$manifest"
    done < <(git -C "$root" ls-files --cached --others --exclude-standard -- '*Cargo.toml')
    configure_registry "$work"
    check_workspace_registries "$work"

    local version target crate_file
    version="$(package_version "$work" "$crate")"
    [[ -n "$version" ]] || die "no package named $crate in this workspace"
    target="$(target_directory "$work")"
    crate_file="$target/package/$crate-$version.crate"
    rm -f "$crate_file"

    # Bring the copied lock file in line with the rewritten sources (or create
    # one) so that --locked pins the verification build to it.
    (cd "$work" && cargo metadata --format-version 1 >/dev/null)

    # `cargo package` writes the .crate to <target-dir>/package on every cargo
    # version; `cargo publish --dry-run` keeps its copy in a build directory
    # whose layout varies. Package first so the check reads a known file.
    log "packaging $crate $version for the terraphim registry"
    (cd "$work" && cargo package -p "$crate" --registry terraphim --locked)
    [[ -f "$crate_file" ]] || die "cargo did not write $crate_file"
    check_crate "$crate_file"

    if ((execute)); then
        log "publishing $crate $version to the terraphim registry"
        (cd "$work" && cargo publish -p "$crate" --registry terraphim --locked)
    else
        log "publishing $crate $version to the terraphim registry (dry run)"
        (cd "$work" && cargo publish -p "$crate" --registry terraphim --locked --dry-run)
        log "dry run passed; rerun with --execute to publish $crate $version"
    fi
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi
