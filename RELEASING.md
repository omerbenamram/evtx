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
   If `utf16-simd` changed since its last release, bump its version too, in
   `utf16-simd/Cargo.toml` and in the `utf16-simd` requirement of `Cargo.toml`. Nothing fails
   when the requirement is left behind, and the published `evtx` could then build on the old
   `utf16-simd`.
   Run `cargo publish --dry-run` before you open it; CI runs the tests.
3. Merge it.

The merge runs `.github/workflows/auto-tag.yml`. It sees a `Cargo.toml` version with no tag,
pushes the `vX.Y.Z` tag on the merge commit, and runs `.github/workflows/release.yml` on the
tag: GitHub release, binaries, then `cargo publish` last. If the version has no notes in
`CHANGELOG.md`, auto-tag fails without tagging it; merging a PR that adds them runs it again.

After the merge, check that the `release.yml` run passed, that the GitHub release `vX.Y.Z`
exists, and that crates.io shows the new versions.

Pushing a `vX.Y.Z` tag by hand, or running `release.yml` from the Actions tab, still works if
the version has notes; auto-tag skips a version whose tag exists. If auto-tag pushed the tag but
no release started, run `release.yml` on the tag from the Actions tab. To retry a failed release,
re-run the failed jobs of its `release.yml` run. If it failed because of the code, leave the tag
where it is and ship the fix as the next patch release; the crates.io publish runs last, so that
version never reached crates.io.

The Python bindings ([pyevtx-rs](https://github.com/omerbenamram/pyevtx-rs)) release next,
once the crate is on crates.io.
