# Releasing

`evtx` (and `utf16-simd`, when its version is new) is published to crates.io, with `evtx_dump`
binaries attached to a GitHub release.

## One-time setup

- A crates.io token in the `CRATES_IO_TOKEN` Actions secret.

## Cut a release

1. Pick the version. While on 0.x, a breaking change or a new feature bumps the minor version
   and fixes alone bump the patch version. `cargo semver-checks check-release` flags API breaks.
2. Open a `chore(release): X.Y.Z` PR that bumps `version` in `Cargo.toml`, refreshes every
   tracked lockfile (`cargo update -w` beside each file that `git ls-files '*Cargo.lock'`
   lists), and adds a `## [X.Y.Z - YYYY-MM-DD]` heading under `## [Unreleased]` in
   `CHANGELOG.md`, so that `## [Unreleased]` stays, empty, for the next pull request.
   The new section becomes the GitHub release's notes, followed by GitHub's list of merged PRs,
   and CI fails the PR without it. Give it one subsection of each kind.
   If `utf16-simd` changed since its last release and still has the version that is on
   crates.io, bump its version too, in `utf16-simd/Cargo.toml` and in the `utf16-simd`
   requirement of `Cargo.toml`. A pull request that breaks the API of `utf16-simd` bumps both
   itself. No check catches a requirement that is left behind, because CI builds against the
   `utf16-simd` of the repository. The published `evtx` then builds on the old `utf16-simd`,
   or, when `evtx` needs what the old one lacks, `cargo publish` fails after the tag.
   Run `cargo publish --dry-run` before you open it; CI runs the tests. When the version of
   `utf16-simd` is not on crates.io yet, the dry run cannot find it: add
   `--config "patch.crates-io.utf16-simd.path=\"$PWD/utf16-simd\""`, as CI does.
3. Merge it when the macOS tests have passed on its last commit: in the `macos-latest` job of
   its CI, or with `cargo test` on Omer's Mac when GitHub had no Mac for that job. Nothing later
   in the release tests macOS, and the crate is published without waiting for a Mac.

The merge runs `.github/workflows/auto-tag.yml`. It sees a `Cargo.toml` version with no tag,
pushes the `vX.Y.Z` tag on the merge commit, and runs `.github/workflows/release.yml` on the
tag: Linux and Windows binaries, GitHub release, then `cargo publish`. The macOS binaries are
built after the GitHub release exists, and join it when they are ready. If the version has no
notes in `CHANGELOG.md`, auto-tag fails without tagging it; merging a PR that adds them runs it
again.

`release.yml` publishes only when it runs on a tag. On a pull request that changes `Cargo.toml`,
`Cargo.lock`, `build_pgo.sh` or the workflow itself, it builds the Linux and Windows binaries,
packages the crates with `cargo publish --dry-run`, and publishes nothing.
`gh workflow run release.yml --ref <branch>` does the same and builds the macOS binaries too.

After the merge, check that the `release.yml` run passed, that the GitHub release `vX.Y.Z`
exists, and that crates.io shows the new versions.

Pushing a `vX.Y.Z` tag by hand still works if the version has notes; auto-tag skips a version
whose tag exists. If auto-tag pushed the tag but no release started, run `release.yml` on the tag
from the Actions tab. To retry a failed release, re-run the failed jobs of its `release.yml` run.
If it failed because of the code, leave the tag where it is and ship the fix as the next patch
release; the crates.io publish runs last, so that version never reached crates.io.

The Python bindings ([pyevtx-rs](https://github.com/omerbenamram/pyevtx-rs)) release next,
once the crate is on crates.io.

## When GitHub has no Mac

GitHub sometimes has no Mac for a job. It cancels the job after 15 minutes, with no steps and no
logs. The release goes out without that macOS binary, and its run ends as failed.

1. Re-run the failed jobs of the run. That builds and attaches only the binaries that are
   missing. If there is still no Mac, try again after one hour and after four.
2. If those runs got no Mac either, build the binaries on Omer's Mac. On Apple
   silicon this builds both. Rosetta runs the Intel one for its profile.

   ```sh
   (
     set -e
     export VERSION=vX.Y.Z RUSTUP_TOOLCHAIN=1.92.0 MACOSX_DEPLOYMENT_TARGET=10.12
     git clone --depth 1 --branch "$VERSION" https://github.com/omerbenamram/evtx "/tmp/evtx-$VERSION"
     cd "/tmp/evtx-$VERSION"
     rustup toolchain install "$RUSTUP_TOOLCHAIN" --no-self-update --component llvm-tools \
       --target x86_64-apple-darwin
     mkdir dist
     for target in aarch64-apple-darwin x86_64-apple-darwin; do
       TARGET=$target REQUIRE_PROFILE_MATCH=1 ./build_pgo.sh
       cp "target/$target/release/evtx_dump" "dist/evtx_dump-$VERSION-$target"
     done
     gh release upload "$VERSION" dist/*
   )
   ```

   The toolchain is the one in `release.yml`. `gh release upload` refuses to replace a file, so
   leave out a target whose binary GitHub built.
