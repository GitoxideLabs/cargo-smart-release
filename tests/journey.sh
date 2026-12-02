#!/usr/bin/env bash
set -eu

exe=${1:?First argument must be the executable to test}

root="$(cd "${0%/*}" && pwd)"

# if exe path is relative eval it from the parent of this script's location
if [[ $exe != /* ]]; then
  exe="${root}/../$exe"
fi

# shellcheck disable=1090
source "$root/utilities.sh"
snapshot="$root/snapshots"
fixtures="$root/fixtures"

SUCCESSFULLY=0
# WITH_FAILURE=1

function set-static-git-environment() {
  set -a
  export GIT_AUTHOR_DATE="2021-09-09 09:06:03 +0200"
  export GIT_COMMITTER_DATE="${GIT_AUTHOR_DATE}"
  export GIT_AUTHOR_NAME="Sebastian Thiel"
  export GIT_COMMITTER_NAME="${GIT_AUTHOR_NAME}"
  export GIT_AUTHOR_EMAIL="git@example.com"
  export GIT_COMMITTER_EMAIL="${GIT_AUTHOR_EMAIL}"
  set +a
}

function init-git-repo() {
  git init . &&
  git config commit.gpgsign false &&
  git config tag.gpgsign false &&
  git add . && git commit -q -m "initial"
}

function normalize-crates-io-versions() {
  sed -E \
    -e 's/[0-9]+\.[0-9]+\.[0-9]+[^ ,]* on crates\.io/<version> on crates.io/g' \
    -e 's/(latest released version )[0-9]+\.[0-9]+\.[0-9]+[^ ,]*/\1<version>/g'
}

title "changelog"
(sandbox
  set-static-git-environment
  export CARGO_HOME="$(mktemp -t cargo-home.XXXXXX -d)"

  snapshot="$snapshot/triple-depth-workspace-changelog"
  cp -R $fixtures/tri-depth-workspace/* .
  { echo $'target/' > .gitignore && init-git-repo; } &>/dev/null

  (when "interacting with 'a'"
    (with 'dry-run only'
      it "succeeds" && {
        WITH_SNAPSHOT="$snapshot/a-dry-run-success-multi-crate" \
        expect_run $SUCCESSFULLY "$exe" changelog a --no-preview
      }
    )
    (with '--write'
      it "succeeds" && {
        expect_run $SUCCESSFULLY "$exe" changelog a --write
      }
      (with ".git and target/ directories removed"
        rm -Rf .git/ target/
        it "managed to write a changelog" && {
          expect_snapshot "$snapshot/crate-a-released" .
        }
      )
    )
  )
)

title "conventional scopes route changes"
(sandbox
  set-static-git-environment
  export CARGO_HOME="$(mktemp -t cargo-home.XXXXXX -d)"

  cp -R $fixtures/tri-depth-workspace/* .
  { echo $'target/' > .gitignore && init-git-repo; } &>/dev/null

  touch b/routed
  git add b/routed && git commit -q -m "feat(a): routed feature"

  it "uses the routed commit for automatic bumps" && {
    expect_run_sh $SUCCESSFULLY \
      "\"$exe\" smart-release a --no-push --no-publish -v --allow-dirty 2>&1 | grep -F 'Bump a v0.8.0'"
  }
  it "writes the routed commit only to the named crate" && {
    expect_run $SUCCESSFULLY "$exe" changelog a b --write --no-preview
    expect_run $SUCCESSFULLY grep -F "routed feature" a/CHANGELOG.md
    expect_run 1 grep -F "routed feature" b/CHANGELOG.md
  }

  touch c/unscoped
  git add c/unscoped && git commit -q -m "chore(workspace): path-routed change"
  it "falls back to changed paths for unknown scopes" && {
    expect_run $SUCCESSFULLY "$exe" changelog c --write --no-preview --allow-dirty
    expect_run $SUCCESSFULLY grep -F "path-routed change" c/CHANGELOG.md
  }
)

title "smart-release"
(sandbox
  set-static-git-environment
  export CARGO_HOME="$(mktemp -t cargo-home.XXXXXX -d)"

  snapshot="$snapshot/triple-depth-workspace"
  cp -R $fixtures/tri-depth-workspace/* .
  { echo 'target/' > .gitignore && init-git-repo; } &>/dev/null

  (with "'c'"
    (with '-d minor to bump minor dependencies'
      it "succeeds" && {
        expect_run $SUCCESSFULLY "$exe" smart-release c -d minor -b keep --no-push
      }
    )
  )

  (with_program gh
    (when "releasing 'a'"
      (with 'dry-run only'
        SNAPSHOT_FILTER=normalize-crates-io-versions
        (with 'conditional version bumping'
          (with 'explicit bump specification'
            it "succeeds" && {
              WITH_SNAPSHOT="$snapshot/a-dry-run-success-multi-crate" \
              expect_run $SUCCESSFULLY "$exe" smart-release a --no-push --no-publish -v --allow-dirty -b minor
            }
          )
          (with 'implicit bump specification derived from commit history'
            it "succeeds" && {
                WITH_SNAPSHOT="$snapshot/a-dry-run-success-multi-crate-auto-bump-no-change" \
                expect_run $SUCCESSFULLY "$exe" smart-release a --no-push --no-publish -v --allow-dirty
            }
            (with "a breaking change"
              (cd a && touch break && git add break && git commit -m "refactor!: break") &>/dev/null
              it "succeeds" && {
                WITH_SNAPSHOT="$snapshot/a-dry-run-success-multi-crate-auto-bump-breaking-change" \
                expect_run $SUCCESSFULLY "$exe" smart-release a --no-push --no-publish -v --allow-dirty --allow-fully-generated-changelogs
              }
              (with "unconditional version bumping"
                it "succeeds" && {
                  WITH_SNAPSHOT="$snapshot/a-dry-run-success-multi-crate-auto-bump-breaking-change-no-bump-on-demand" \
                  expect_run $SUCCESSFULLY "$exe" smart-release a --no-push --no-publish -v --allow-dirty --allow-fully-generated-changelogs --no-bump-on-demand --auto-publish-of-stable-crates
                }
                (with "--no-auto-publish-of-stable-crates"
                  it "succeeds" && {
                    WITH_SNAPSHOT="$snapshot/a-dry-run-success-multi-crate-auto-bump-breaking-change-no-bump-on-demand-no-publish-stable" \
                    expect_run $SUCCESSFULLY "$exe" smart-release a --no-push --no-publish -v --allow-dirty --allow-fully-generated-changelogs --no-bump-on-demand
                  }
                )
              )
              (when 'releasing "c" as well with unconditional version bumping'
                it "succeeds" && {
                  WITH_SNAPSHOT="$snapshot/a-dry-run-success-multi-crate-auto-bump-breaking-change-dependant-publish" \
                  expect_run $SUCCESSFULLY "$exe" smart-release c a --no-push --no-publish -v --allow-dirty --allow-fully-generated-changelogs --no-bump-on-demand --auto-publish-of-stable-crates
                }
              )
              git reset --hard HEAD~1 &>/dev/null
            )
            (with "a new feature"
              (cd a && touch feat && git add feat && git commit -m "feat: new") &>/dev/null
              it "succeeds" && {
                WITH_SNAPSHOT="$snapshot/a-dry-run-success-multi-crate-auto-bump-minor-change" \
                expect_run $SUCCESSFULLY "$exe" smart-release a --no-push --no-publish -v --allow-dirty
              }
              git reset --hard HEAD~1 &>/dev/null
            )
            (when 'releasing "c" as well'
              it "succeeds" && {
                WITH_SNAPSHOT="$snapshot/c-dry-run-success-multi-crate-auto-bump-no-change" \
                expect_run $SUCCESSFULLY "$exe" smart-release c a --no-push --no-publish -v --allow-dirty
              }
              (with "a breaking change"
                (cd c && touch break && git add break && git commit -m "refactor!: break") &>/dev/null
                it "succeeds" && {
                  WITH_SNAPSHOT="$snapshot/c-dry-run-success-multi-crate-auto-bump-breaking-change" \
                  expect_run $SUCCESSFULLY "$exe" smart-release c a --no-push --no-publish -v --allow-dirty
                }
                git reset --hard HEAD~1 &>/dev/null
              )
              (with "a new feature"
                (cd c && touch feat && git add feat && git commit -m "feat: new") &>/dev/null
                it "succeeds" && {
                  WITH_SNAPSHOT="$snapshot/c-dry-run-success-multi-crate-auto-bump-minor-change" \
                  expect_run $SUCCESSFULLY "$exe" smart-release c a --no-push --no-publish -v --allow-dirty
                }
                git reset --hard HEAD~1 &>/dev/null
              )
            )
          )
        )
        (with 'unconditional version bumping'
          it "succeeds" && {
            WITH_SNAPSHOT="$snapshot/a-dry-run-success-multi-crate-unconditional" \
            expect_run $SUCCESSFULLY "$exe" smart-release a --no-push --no-publish -v --no-bump-on-demand -b minor --auto-publish-of-stable-crates
          }
          (when 'releasing b as well'
            it "succeeds" && {
              WITH_SNAPSHOT="$snapshot/a-b-dry-run-success-multi-crate-unconditional" \
              expect_run $SUCCESSFULLY "$exe" smart-release b a --no-push --no-publish -v --no-bump-on-demand -b minor --auto-publish-of-stable-crates
            }
          )
        )
        (with 'existing release tags and an adjusted direct dependency'
          git tag a-v0.8.0
          git tag b-v0.8.0
          git tag c-v8.0.0
          (cd a && touch feat && git add feat && git commit -m "feat: new") &>/dev/null
          it "publishes unchanged selected crates indirectly" && {
            WITH_SNAPSHOT="$snapshot/b-dry-run-success-indirect-change" \
            expect_run $SUCCESSFULLY "$exe" smart-release b --no-push --no-publish -v --allow-dirty
          }
          it "propagates promoted dependency changes transitively" && {
            WITH_SNAPSHOT="$snapshot/b-dry-run-success-indirect-change-transitive" \
            expect_run $SUCCESSFULLY "$exe" smart-release b --no-push --no-publish -v --allow-dirty -b minor --no-bump-on-demand --auto-publish-of-stable-crates
          }
          git reset --hard HEAD~1 &>/dev/null
          git tag -d a-v0.8.0 b-v0.8.0 c-v8.0.0 &>/dev/null
        )
      )
      (with '--execute but without side-effects'
        it "succeeds" && {
          expect_run $SUCCESSFULLY "$exe" smart-release a -b keep -d keep --no-push --no-publish --execute --allow-dirty --no-changelog-preview --auto-publish-of-stable-crates
        }
        (with ".git and target/ directories removed"
          rm -Rf .git/ target/
          it "managed to bump B's minor but left C alone as it's not pre-release anymore" && {
            expect_snapshot "$snapshot/crate-a-released" .
          }
          (with 'unconditional version minor bumping'
            init-git-repo &>/dev/null
            it "succeeds" && {
              expect_run $SUCCESSFULLY "$exe" smart-release -b minor a --no-push --no-publish --no-bump-on-demand --execute --allow-dirty --no-changelog-preview --auto-publish-of-stable-crates
            }
            rm -Rf .git/
            it "managed additionally bumped b but not c as it's not pre-release" && {
              expect_snapshot "$snapshot/crate-a-released-force-bump" .
            }
          )
        )
      )
    )
  )
)

(sandbox
  set-static-git-environment
  export CARGO_HOME="$(mktemp -t cargo-home.XXXXXX -d)"

  snapshot="$snapshot/triple-depth-workspace"
  cp -R $fixtures/tri-depth-workspace/* .
  { echo 'target/' > .gitignore && init-git-repo; } &>/dev/null

  cat <<'EOF' >> a/Cargo.toml

[features]
docs-rs-feature = []

[package.metadata.docs.rs]
features = ["docs-rs-feature"]
all-features = true
no-default-features = true
EOF

  (with_program gh
    (with "docs.rs publish metadata"
      it "forwards docs.rs feature flags to cargo publish" && {
        expect_run_sh $SUCCESSFULLY \
          "\"$exe\" smart-release a --no-push -v --allow-dirty -b minor --allow-empty-release-message --publish-uses-docs-rs-metadata 2>&1 | grep -F '\"cargo\" \"publish\" \"--features\" \"docs-rs-feature\" \"--all-features\" \"--no-default-features\"'"
      }
    )
  )
)

if [[ -n ${CARGO_REGISTRIES_REHEARSAL_INDEX:-} ]]; then
  title "publish and consume a release rehearsal"
  (sandbox
    set-static-git-environment
    set -o pipefail
    work="$PWD"
    trap 'rm -rf -- "$work"' EXIT
    export CARGO_HOME="$work/cargo-home"
    mkdir -p "$CARGO_HOME" source/{api,client}/src consumer/{.cargo,src}
    cat > "$CARGO_HOME/config.toml" <<'EOF'
[registries.rehearsal]
credential-provider = "cargo:token"
EOF

    curl --fail --silent --show-error --retry 30 --retry-connrefused --retry-delay 1 \
      --max-time 5 "${CARGO_REGISTRIES_REHEARSAL_INDEX#sparse+}config.json" >/dev/null

    # Each run can use the same registry without colliding with earlier uploads.
    suffix=$(printf '%s' "${work##*.}" | tr '[:upper:]' '[:lower:]')
    api="csr-journey-api-$suffix"
    client="csr-journey-client-$suffix"
    cd source
    cat > Cargo.toml <<'EOF'
[workspace]
members = ["api", "client"]
resolver = "2"
EOF
    cat > api/Cargo.toml <<EOF
[package]
name = "$api"
version = "1.0.0"
edition = "2021"
license = "MIT"
description = "API fixture for the release journey"

[features]
unstable = []

[package.metadata.smart-release]
api-check = ["bash", "check-api.sh"]
EOF
    cat > client/Cargo.toml <<EOF
[package]
name = "$client"
version = "0.1.0"
edition = "2021"
license = "MIT"
description = "Client fixture for the release journey"

[dependencies]
api = { package = "$api", version = "1.0.0", path = "../api" }
EOF
    cat > api/src/lib.rs <<'EOF'
mod stable;
pub use stable::Stable;

#[cfg(feature = "unstable")]
pub fn before() {}
EOF
    printf '%s\n' 'pub struct Stable(pub u8);' > api/src/stable.rs
    printf '%s\n' 'pub fn make() -> api::Stable { api::Stable(0) }' > client/src/lib.rs
    cat > check-api.sh <<'EOF'
set -euo pipefail
baseline=$(jq -er 'select(.unstable_features == ["unstable"]) | .baseline_revision')
git show "$baseline:api/src/stable.rs" | diff -u - api/src/stable.rs || exit 10
EOF
    init-git-repo >/dev/null 2>&1
    git tag "$api/v1.0.0"
    git tag "$api/v0.1.0"
    git tag "$client/v0.1.0"
    sed 's/fn before()/fn after()/' api/src/lib.rs > api/src/renamed
    mv api/src/renamed api/src/lib.rs
    git commit -qm 'refactor!: rename the experimental API' -- api/src/lib.rs
    printf '%s\n' 'pub fn make() -> api::Stable { api::Stable(1) }' > client/src/lib.rs
    git commit -qm 'fix: return the corrected value' -- client/src/lib.rs
    refs=$(git show-ref)

    stepn "publish the stable API, experimental companion, and dependent client"
    "$exe" smart-release "$api" "$client" --dry-run-registry rehearsal --no-changelog --no-bump-on-demand \
      > "$work/consumer/.cargo/config.toml"
    expect_equals "$refs" "$(git show-ref)"
    expect_run 0 test -z "$(git status --porcelain)"

    cd "$work/consumer"
    cat > Cargo.toml <<EOF
[package]
name = "journey-consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
client = { package = "$client", version = "=0.1.1", registry = "rehearsal" }
stable = { package = "$api", version = "=1.0.1", registry = "rehearsal" }
experimental = { package = "$api", version = "=0.2.0", registry = "rehearsal" }
EOF
    cat > src/main.rs <<'EOF'
fn main() {
    let _: stable::Stable = client::make();
    experimental::after();
}
EOF
    it "builds a separate consumer with the three published versions" &&
      expect_run 0 cargo check
    metadata=$(cargo metadata --locked --format-version 1)
    it "omits the unstable feature from the stable artifact" &&
      expect_run 0 jq -e --arg api "$api" \
        'any(.packages[]; .name == $api and .version == "1.0.1" and (.features | has("unstable") | not))' <<< "$metadata"
  )
fi
