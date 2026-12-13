# Isocast on the Anomaly release service

GitHub is the release gate. The [Release workflow](../.github/workflows/release.yml)
builds the packages and prepares a draft. Publishing that draft ships the
update to users. The separate [Publish to Anomaly workflow](../.github/workflows/publish-release.yml)
mirrors the latest public stable release to `isocast/desktop/stable`.
Creating a tag or draft does not update the mirror.

## Enable the mirror

1. Deploy the `isocast` registry entry in `anomalyco/release`. It must
   authorize the `anomalyco/isocast` repository and owner IDs, the
   `.github/workflows/publish-release.yml` workflow, the `release`
   environment, and `refs/tags/v*` and `refs/heads/main`. The publisher
   exchanges GitHub OIDC for a short-lived grant. There is no shared
   publishing key.
2. Land the publisher on `main` before tagging. To mirror a release that
   predates the workflow, or retry a failed mirror, run **Publish to
   Anomaly** from `main` and approve the `release` environment. There is
   no version input: a retry always resolves the latest stable release.
3. Check [the app index](https://anoma.ly/release/isocast/index.json) and
   [the stable manifest](https://anoma.ly/release/isocast/desktop/stable.json).
   Match `release.version`, the GitHub release link and target digests to
   the published assets. These URLs need a deployed registry entry and a
   successful first publication.

The workflow pins GitHub's SHA-256 for every installer before publishing.
A Mac-only release has one target, `macos-arm64` (DMG). When Linux assets
are present, both `linux-x64` and `linux-arm64` tarballs and both `.deb`
variants of each (`-deb-debian12` and `-deb-ubuntu2404`) are required.
A Windows release also needs the `windows-x64` setup executable.
The pinned official client verifies the downloads after publication.
The channel links use `https://anoma.ly/release/isocast/desktop/stable/<target>`.

## Desktop updates

The mirror distributes installers. Native update checks still use the
signed Sparkle and WinSparkle feeds on GitHub; Linux updates are manual.
Older Mac installations rely on GitHub redirecting `R44VC0RP/isocast` to
`anomalyco/isocast`. Reusing the old repository name would break that
redirect. Desktop clients do not yet poll the service for usage analytics.
