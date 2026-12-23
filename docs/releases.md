# Release maintenance

Mousa uses Conventional Commit squash titles, release-plz 0.4.1, and one version
for the app and launcher. GitHub Releases are the distribution source; nothing
is published to crates.io. `v0.1.0` is the immutable baseline. The pre-policy
gapless audio fix (included in the bootstrap PR squash commit) is explicitly classified as a fix in the policy and
release-plz configuration; unknown unclassified commits fail preparation.

## Normal operation

Agents open PRs and enable squash auto-merge. Required checks are the two
platform builds and the trusted `Release policy` commit status. PR builds run
without bot or signing credentials. The policy workflow reads PR files as data
and always checks out main's policy implementation.

Required checks pass before merging by default. Only the repository owner may
explicitly approve bypassing identified checks for a specific PR after reviewing
their current state and the reason for bypass. Record the approval and reason on
that PR. Approval does not carry to another PR and never authorizes a direct push
to `main`, a force push, or moving a release tag.

At 17:00 UTC each day (10:00 PDT / 09:00 PST; GitHub schedules may be delayed),
Prepare release checks for releasable commits since the latest published tag.
It runs release-plz to generate the manifests and changelog, explicitly aligns
both package versions, verifies that dependencies did not change, and opens or
updates the single `release-plz/mousa` PR. No dependency upgrade is performed.
CI maintenance and documentation alone do not create a release.

`fix`/`perf` increment patch, `feat` increments minor, and the highest increment
wins. Breaking changes increment minor before 1.0 and major after 1.0. They need
an explanatory `BREAKING CHANGE:` footer. Breaking releases and the first 1.0.0
release require an APPROVED review from the repository owner on the current PR
head commit. A later change or dismissed/request-changes review invalidates it.
The `stable` dispatch input proposes 1.0.0 but never bypasses that approval.

Add `release/hold` to pause merging or publication. If added just as merging
finishes, publication also checks the label and stops; remove it and retry the
Release workflow for that exact merge SHA. Review and label events refresh the
policy gate without recompiling the application.

For an urgent release, dispatch Prepare release with `dry_run=false`. This only
bypasses the daily schedule. It never bypasses policy, checks, or owner approval.
The default manual invocation is a dry run: it uploads a preview patch and does
not create a branch, commit, PR, tag, or release.

## Publication and recovery

After a release PR merges, Release admits its exact squash commit, tests and
builds both operating systems, then signs the updater archives from that run.
It also packages a portable Windows ZIP and a Debian package for user-facing
installation. The Debian package is a conventional system installation and does
not use the per-user self-updater. Release creates one tag, uploads all packages,
the updater archives, and SHA256SUMS to a draft, verifies asset hashes,
rechecks approval/hold state, and publishes the immutable release. There is no
tag-triggered second build. Ordinary merges do not run release builds.

Publication runs are serialized. If a build fails, no tag or release is created.
If publication fails, use GitHub's **Re-run failed jobs** so the successful build
artifacts are reused. A manual Release dispatch accepts the exact merged release
commit for recovery. A rebuild can produce different bytes: if a draft already
contains a different asset, publication stops rather than overwriting it. Inspect
the original run and recover its artifacts; do not delete/recreate a published
release or move its tag. An existing published release at the same commit is a
no-op. Preparation refuses to proceed while a merged version or draft remains
unpublished. Workflow failures remain visible in GitHub Actions.

Archive verification uses zipsign signatures and GitHub asset SHA-256 digests.
`gh release verify` checks separate GitHub release attestations, which this
pipeline does not create. If an older run fails on that command after publishing,
the release is already public; do not recreate it or replace its assets.

To pause scheduled preparation between releases, set the repository variable
`RELEASE_AUTOMATION_ENABLED=false`. Restore it to `true` when ready to resume.
This does not unpublish an existing release or stop a publication already running;
use `release/hold` on the release PR to block publication.

The updater archive names, signature key, supported targets, and startup rollback
behavior are unchanged. Rollback still requires backward-compatible user data.

## GitHub setup and rollout

1. Create a GitHub App installed **only on jivanf/mousa**, with Contents and Pull
   requests read/write and implicit Metadata read. Disable webhooks; no callback
   or user authorization is needed. Store its ID in `RELEASE_APP_ID`, its bot login
   (`<app-slug>[bot]`) in `RELEASE_BOT_LOGIN`, and PEM key in the repository secret
   `RELEASE_APP_PRIVATE_KEY`. Never place the key in the repository or logs.
2. Keep `RELEASE_AUTOMATION_ENABLED=false` during setup. Keep the existing
   `MOUSA_RELEASE_SIGNING_KEY` available only to the trusted publication job.
3. Enable squash merging and auto-merge. Configure squash messages to preserve
   the PR title and body, including breaking-change footers. Disable merge and
   rebase merging. Protect main with PRs and required `Build / Linux`,
   `Build / Windows`, and `Release policy` checks, strict up-to-date validation,
   no required human review for routine PRs, and no force pushes or deletion.
4. Bootstrap this change through its implementation PR. Before the trusted policy
   workflow exists on main, run that policy locally against the implementation
   PR and post its status using the maintainer's authenticated CLI. Establish the
   required check names before enabling branch protection.
5. Run a dry preparation preview. Dispatch Prepare release with `probe=true` to
   create a temporary documentation PR using the App. Its intentionally invalid
   title blocks merging while the probe verifies both platform checks start and
   auto-merge can be requested. The probe closes the PR and removes its branch. Only then set `RELEASE_AUTOMATION_ENABLED=true`.

Python policy tests use only the standard library and run on Windows and Linux.
Run `python -m unittest discover -s tests/release -v` and `actionlint` when changing
the automation. Local agent commits still require the post-commit installation
skill; GitHub's ephemeral bot checkout is validated by the platform installer
and build jobs, not by accessing a developer's workstation.

## Playback dependencies

The Windows installer and Linux x86_64 packaging script verify pinned Deno
downloads and include the runtime and its license inside the Mousa executable.
Linux also embeds the standalone yt-dlp build with the YouTube challenge solver.
On Windows, the launcher already installs yt-dlp beside Mousa. Keeping the new
files inside the app lets older launchers install them during an ordinary update.

The first use extracts the tools into a per-user cache keyed by archive digest.
Removing that cache while Mousa is closed causes a fresh extraction on the next
launch. No separate runtime download is needed on the user's machine. When
updating the pins, check the platform digests and license files, then run the
packaged workspace tests and the ignored `youtube_prepared_stream_plays` test
with `MOUSA_PLAYBACK_BUNDLE` set to the absolute path of the generated archive.
Linux packaging requires curl, unzip, sha256sum and tar.

## Required compatibility recovery

When the library schema is newer than the running build supports, Mousa opens
the required-update screen before initializing accounts, playback or library
views. The Update action asks the supervising launcher to verify and install a
newer stable release, then closes the blocked window so the launcher can restart
the app. No available release and download/verification failures remain retryable.
Ordinary compatible updates retain their background staging and next-launch activation.

This recovery channel requires both the application and launcher from this
change or later. Older launchers and unmanaged developer runs display an explicit
manual-install explanation. This change cannot retrofit the new screen into
already published binaries. No database migration or schema downgrade is added.
