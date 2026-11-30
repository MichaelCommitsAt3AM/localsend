# Syncing with upstream LocalSend

This fork tracks [localsend/localsend](https://github.com/localsend/localsend) by **merging upstream release tags** into `main`.
It keeps its own version line (`1.0.x`), so upstream's version numbers never land here.

**Principle:** fork behaviour wins. Take upstream's changes everywhere they don't overwrite a fork feature. Where upstream
reimplemented the same thing, prefer upstream's code *only if* it gives the fork's behaviour, and pin that behaviour with a test.

## Sync log

| Date       | Upstream tag | Merge base before                   | Merge commit | Notes                                                                                                        |
|------------|--------------|-------------------------------------|--------------|--------------------------------------------------------------------------------------------------------------|
| 2026-11-30 | `v1.19.0`    | `14f3a874` (`v1.18.2-65`)           | `bcaaf139`   | 71 upstream commits, 20 conflicts. Discovery store replaced by upstream's inbound/outbound model (see below). |

Add a row after every sync. The merge commit message holds the per-file resolution details.

## Why merge, not rebase

- `main` is published and fork releases (`v1.0.x`) are tagged on it; rebasing would rewrite released history.
- A merge records exactly which upstream release the fork is based on: `git merge-base main upstream/main`.
- `git rerere` can replay recorded conflict resolutions next time.

Merge **release tags**, not `upstream/main`: tags are tested releases and make the log above meaningful.

## One-time setup

```powershell
git remote add upstream https://github.com/localsend/localsend.git
git config rerere.enabled true
```

`rerere` only remembers resolutions made on this machine after it is enabled.

## Procedure

### 1. Inspect

```bash
git fetch upstream --tags
git tag -l 'v1.*' --sort=-v:refname | head -3                 # newest upstream release
TAG=v1.20.0                                                    # the release to sync
git describe --tags $(git merge-base main $TAG)                # where the fork currently sits
git rev-list --count $(git merge-base main $TAG)..$TAG         # upstream commits incoming
MB=$(git merge-base main $TAG)
comm -12 <(git diff --name-only $MB main | sort) <(git diff --name-only $MB $TAG | sort)   # files both sides changed
```

The last list predicts the conflicts. For each non-trivial one, read the fork commit(s) that touched it (`git log $MB..main -- <file>`)
so you know which behaviour you must keep.

### 2. Merge on a branch

Start from a clean tree on `main`:

```bash
git switch main && git pull
git switch -c sync/upstream-$TAG
git merge --no-ff --no-commit $TAG
git diff --name-only --diff-filter=U                           # conflicted files
```

### 3. Resolve conflicts

Work through the categories below. Stage each file once it is resolved.

**Version strings → keep ours.** Upstream's version must never land. These files all carry the version and are checked against
each other by CI (see "Release notes" in `AGENTS.md`):

- `app/pubspec.yaml` (also keep our build number)
- `cli/Cargo.toml`
- `support/scripts/compile_windows_exe-inno.iss`
- `support/build/appimage/AppImageBuilder_{arm_64,x86_64}.yml`
- `support/build/msix/content/AppxManifest.xml`
- `.github/ISSUE_TEMPLATE/bug_report.yml` (placeholder)

To keep our side of each conflict *hunk* while keeping upstream's non-conflicting edits to the same file, use this awk filter. Do
**not** use `git checkout --ours`, which drops upstream's auto-merged hunks too:

```bash
cat > /tmp/keep_ours.awk <<'EOF'
/^<<<<<<< /{s=1; next}
/^=======$/ && s==1 {s=2; next}
/^>>>>>>> / && s==2 {s=0; next}
s!=2 {print}
EOF
awk -f /tmp/keep_ours.awk FILE > /tmp/out && cat /tmp/out > FILE && git add FILE
```

**Fork-specific CI and packaging → keep ours**, then check that upstream's other edits in the file still make sense.
Known: `.github/workflows/build_windows_zip_arm64.yml` (fork's `copy_windows_runtime.ps1` helper, `vars.*` signing config).

**Generated files → never hand-merge.** Take upstream's version, then regenerate (step 4):

```bash
git checkout --theirs Cargo.lock app/lib/gen/strings.g.dart \
  packages/localsend_isolates/lib/rust/frb_generated.dart \
  packages/localsend_isolates/lib/rust/frb_generated.io.dart \
  packages/localsend_isolates/lib/rust/frb_generated.web.dart \
  packages/localsend_isolates/rust/src/frb_generated.rs
cargo update --workspace          # re-adds the fork's crates with minimal lockfile churn
git add Cargo.lock
```

**Imports → keep both** and keep them sorted.

**Logic conflicts → combine by hand.** The usual pattern: upstream changed an API or type, and the fork added handling around the
old one. Port the fork's handling onto upstream's new API. Then search for fork call sites of removed APIs that merged *without*
conflict and no longer compile, for example:

```bash
grep -rn 'SomeRemovedApi' --include=*.dart --include=*.rs app/lib app/test packages cli server
```

**add/add conflicts in tests → keep both test sets** in one file, adapting the fork's tests to upstream's types.

### 4. Regenerate

PowerShell (fvm's Flutter must be on `PATH` for FRB codegen):

```powershell
$env:PATH = "$env:USERPROFILE\fvm\versions\$((Get-Content .fvmrc | ConvertFrom-Json).flutter)\bin;$env:PATH"
Set-Location packages/localsend_isolates; flutter_rust_bridge_codegen generate   # version must match the =x.y.z pin in rust/Cargo.toml
fvm dart run build_runner build --delete-conflicting-outputs
Set-Location ../../app
fvm flutter pub get
fvm dart run slang
fvm dart run build_runner build --delete-conflicting-outputs
fvm dart format lib test; Set-Location ../packages/localsend_isolates; fvm dart format lib test
```

If the Flutter pin (`.fvmrc`) differs between the fork and the upstream tag, follow "Bump Flutter" in `CONTRIBUTING.md` first.

Check for noise afterwards: files that neither side changed but show up in the diff.

```bash
MB=$(git merge-base main $TAG)
for f in $(git diff --cached --name-only main); do
  git diff --quiet $MB main -- "$f" && git diff --quiet $MB $TAG -- "$f" && echo "$f"
done
```

New mocks or `flutter_gen` output caused by upstream dependency bumps are fine; formatting churn (80 columns) is not.

### 5. Verify

```bash
grep -rln '^<<<<<<< \|^>>>>>>> ' --include=*.{dart,rs,yaml,yml,json,toml,md} . | grep -v '/target/\|/build/\|\.dart_tool'
(cd packages/core && cargo test --features full --no-fail-fast)
(cd packages/localsend_isolates/rust && cargo check); (cd server && cargo check); (cd cli && cargo check)
```

```powershell
Set-Location app; fvm flutter analyze; fvm flutter test
Set-Location ../packages/localsend_isolates; fvm flutter analyze lib test; fvm flutter test
```

Known, not caused by syncing:

- `model::transfer::tests::formats_nanosecond_timestamp` fails on Windows (`SystemTime` has 100 ns resolution). It passes in Linux CI.
- `fvm flutter analyze` in `packages/localsend_isolates` without `lib test` reports errors in `rust_builder/cargokit/build_tool`,
  which resolves standalone (CI runs `pub get` there separately).

Then smoke-test the fork features in a real build: clipboard sync Windows ↔ Android, pairing, the updater, and discovery of a
manually added device.

### 6. Commit, PR, record

```bash
git commit          # message: "Merge upstream $TAG into fork" + per-file resolution notes
git push -u origin sync/upstream-$TAG
```

Open a PR into `main`. Merge it with a **merge commit**, not squash: squashing loses the upstream parent and the next sync would
re-conflict on everything. Then add a row to the sync log above.

The sync does **not** bump the fork version. Release separately (see `support/updater/README.md`), mentioning the upstream release
in the release notes (`support/releases/`).

## Fork hotspots

Areas where the fork diverges and conflicts are likely. Update this list when a sync teaches you something new.

| Area                                                                       | Fork change                                                                                                        | How to resolve                                                                                                                                                                                                                                                                                                                                                                                   |
|----------------------------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Version files (list above)                                                 | Own `1.0.x` line                                                                                                   | Keep ours.                                                                                                                                                                                                                                                                                                                                                                                       |
| `packages/core/src/discovery/`                                             | `b6790ee2`: rank register source addresses below verified channels                                                 | Since v1.19.0, upstream's inbound/outbound model covers this (`Outbound::Untested` ranks below `Reachable`). Take upstream's code. The fork's scenario is pinned by `test_inbound_only_source_ranks_below_reachable_channel` in `store.rs`; keep that test passing.                                                                                                                              |
| `packages/localsend_isolates/lib/src/task/discovery/discovery.dart`        | `4089cf1f`: restart generations, `_ready` completer, scans rebind stale sockets, listener error recovery           | Keep the fork logic on top of upstream's stream type. Fork tests: `packages/localsend_isolates/test/task/discovery/discovery_test.dart`.                                                                                                                                                                                                                                                       |
| `packages/localsend_isolates/lib/src/isolate/child/discovery_isolate.dart` | try/catch around the task switch that reports `IsolateTaskStreamResult.error`                                      | Wrap upstream's switch in the fork's try/catch.                                                                                                                                                                                                                                                                                                                                                  |
| `app/lib/provider/network/nearby_devices_provider.dart` and its test       | try/finally so failed scans reset the spinner and running IPs                                                      | Keep the try/finally. Keep both test sets.                                                                                                                                                                                                                                                                                                                                                       |
| `app/lib/widget/dialogs/address_input_dialog.dart`                         | Feeds manually dialed devices into discovery (clipboard address recovery)                                          | Since v1.19.0 it uses `IsolateDiscoveryObserveInboundAction`.                                                                                                                                                                                                                                                                                                                                  |
| `app/lib/config/init.dart`                                                 | Connection log, clipboard sync, updater bootstrap                                                                  | Usually import-only conflicts: keep both. Preserve `[FOSS_REMOVE]` markers.                                                                                                                                                                                                                                                                                                                      |
| `packages/localsend_isolates/rust/src/api/clipboard.rs`                    | Fork-only FRB API                                                                                                  | No conflict itself, but always regenerate FRB so the bindings contain both it and upstream's API changes.                                                                                                                                                                                                                                                                                       |
| `app/assets/CHANGELOG.md`                                                  | Fork release entries (`## 1.1.0` …) sit above upstream's; the "What's new" dialog needs an entry matching the app version | Keep both: fork entries first, then upstream's new release sections. In each fork entry, say which upstream version it is based on.                                                                                                                                                                                                                                                        |
| `.github/workflows/winget.yml`                                             | Job guarded with `if: github.repository == 'localsend/localsend'`                                                  | Keep the guard. It stops fork releases from submitting to upstream's official WinGet package. After a sync, check any *new* upstream workflow triggered by `release` or tag pushes and add the same guard.                                                                                                                                                                                  |
| `.github/workflows/build_windows_zip_arm64.yml`                            | Runtime DLL helper script, signing via repo `vars`                                                                 | Keep ours.                                                                                                                                                                                                                                                                                                                                                                                       |
| `README.md`, `AGENTS.md`                                                   | Fork intro, fork sections                                                                                          | Keep the fork sections and take upstream's edits elsewhere.                                                                                                                                                                                                                                                                                                                                     |
