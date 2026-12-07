# Phase 7 — Distribution & docs polish (detailed)

**Status:** historical design plan — never completed as written
**Builds on:** Phases 0-6. The binary works; this phase was meant to make it findable + shippable.
**Reference decisions:** D1 (public GitHub repo), D2 (no docs site in v1), D3 (`cargo-packager`).

> **Publication status:** `v0.2.0` is tagged and pushed (2026-12-07), but no
> GitHub Release and no binary asset has been published. `main` and that tag
> are the only published source, and the Windows CI workflow produces MSI
> artifacts without publishing a Release (Windows is not a supported
> platform). The local `v0.1.0` tag was never pushed. Treat the task list below
> as the original plan, not as a record of shipped artifacts.

**Goal recap (as planned):** GitHub Releases per tag; bundle artifacts attached; `LICENSE` + `CHANGELOG.md` + screenshots; people can find the project on the web.

---

## Task 7.1: `LICENSE` file

**Files:** Create `LICENSE` in repo root.

**Step 1:** Write the MIT license text. Use the standard form, copyright `2026 David LaFreniere`.

**Commit:** `docs: add MIT LICENSE file`

---

## Task 7.2: `CHANGELOG.md`

**Files:** Create `CHANGELOG.md`.

**Step 1:** Initial entry:

```markdown
# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- Initial scaffold (`cargo build`, `cargo test`, `cargo run` work)
- CLI subcommands: device list/info/pair, org list/create/delete/update, enroll init/run/validate/status/activate/re-enroll, profile build
- GUI: Devices, Orgs, Enrollment, Profiles, About screens
- Supervision cert chain generation (rcgen-based)
- `MobileConfigService` protocol implementation
- `.mobileconfig` + cloud-config payload builders
- Local CI scripts (`scripts/ci.sh`, `scripts/ci.ps1`)
- AppImage (Linux) and MSI (Windows) bundles via `cargo-packager`

### Known limitations
- macOS not supported (Apple Configurator 2 covers it)
- No DEP / Apple Business Manager enrollment
- No bulk operations
- No crates.io publish (GitHub-only)
```

**Commit:** `docs: initial CHANGELOG.md`

---

## Task 7.3: Screenshots in `docs/screenshots/`

**Files:** Create `docs/screenshots/` dir.

**Step 1:** Capture screenshots of the running GUI:

- `01-devices.png` — Devices screen with 3 devices (paired / unpaired / recovery)
- `02-orgs.png` — Orgs screen with 2 cards (one ready, one pending)
- `03-enrollment.png` — Enrollment screen mid-run (stepper active, live log)
- `04-profiles.png` — Profiles screen with 2 files
- `05-about.png` — About screen showing versions + capabilities + state locations
- `06-first-run.png` — Orgs screen with + New org modal open

Use a clean VM screenshot or egui's offscreen render.

**Step 2:** Reference in `README.md` (a `## Screenshots` section with `![Devices](../screenshots/01-devices.png)` etc).

**Commit:** `docs: GUI screenshots`

---

## Task 7.4: GitHub Actions release workflow

> **Historical note:** this plan predates the tracked workflow. `.github/workflows/windows.yml`
> now builds and uploads the Windows MSI as a workflow artifact on tags and manual
> dispatch, and Linux AppImage support was dropped on 2026-10-15. The steps below
> record the original plan, not current practice — see `docs/RELEASING.md`.

**Files:** None — this is a maintainer workflow, not part of `scripts/ci.sh`.

**Step 1:** Document the release process in `docs/RELEASING.md`:

1. Bump version in `Cargo.toml`
2. Run `scripts/ci.sh` (or `.ps1`) locally
3. Run `cargo packager --formats appimage` on Linux → produces `.AppImage`
4. Run `cargo packager --formats msi` on Windows → produces `.msi`
5. (Planned, not performed) `git tag v0.1.0 && git push --tags`
6. (Planned, not performed) on GitHub, create a Release from the tag and attach the AppImage + MSI
7. Update `CHANGELOG.md` with the released version

**Commit:** `docs: release process`

---

## Task 7.5: Tag and release v0.1.0

> **Never published.** A local tag was created, but it was not pushed and no
> Release was made.

**Files:** Update `Cargo.toml` (version).

**Step 1:** Tag v0.1.0:

```bash
git tag -a v0.1.0 -m "Initial release"
git push origin v0.1.0
```

**Step 2 (not done):** create the GitHub Release with the AppImage + MSI
artifacts attached. No GitHub Release exists; do not push the local `v0.1.0`
tag without re-tagging the scrubbed commit.

**Commit:** `chore: tag v0.1.0` (the version bump in Cargo.toml) — the tag was
created locally but never pushed.

---

## Task 7.6: README polish

**Files:** Modify `README.md`.

**Step 1:** Sections (per Phase 0 Task 0.6):

- What is this
- Prerequisites (Linux: `usbmuxd` + udev; Windows: iTunes/Apple Mobile Device Support; macOS: not supported)
- Screenshots
- Build (`cargo build` / `cargo run`)
- Run (GUI default; CLI examples)
- Architecture (one-liner pointing at `src/app.rs`, `src/device/`, `src/enrollment/`)
- Test (`cargo test`)
- Development (`./scripts/ci.sh` on Linux, `.\scripts\ci.ps1` on Windows)
- Backup & migration
- License (MIT)

**Commit:** `docs: README polish`

---

## Task 7.7: Top-level docs/README.md status update

**Files:** Modify `docs/README.md`.

**Step 1:** Update the Status table:

| Artifact | State |
|---|---|
| UI mockup | Final — empty-state variants added in Phase 5 |
| User flows (prose) | 27 flows documented |
| User flow diagrams | 6 SVG diagrams |
| Spec docs | 5 implementation contracts |
| Implementation plan | Phases 0-7 all planned |
| v0.1.0 release | Planned; never published (no GitHub Release, no bundle) |

**Commit:** `docs: post-release status`

---

## Phase 7 acceptance

- `LICENSE` present in repo root (MIT, copyright 2026)
- `CHANGELOG.md` documents the v0.1.0 release
- `docs/screenshots/` has PNGs referenced from README
- ~~GitHub Releases has `v0.1.0` with AppImage + MSI attached~~ (not met — no Release was published)
- ~~`README.md` links to the release page~~ (not met)
- `docs/RELEASING.md` documents the release process
- `docs/README.md` reflects shipped state

These acceptance criteria were never met. **No v0.1.0 release was published.**

---

## Post-v0.1.0 ideas (parking lot)

Tracked here so they're not forgotten, but not part of any phase.

- **macOS port.** Would require only platform-specific packaging; the binary already targets via `cargo` — but the Apple Configurator 2 mission argument (D1 decision) means this is intentionally skipped.
- **DEP / Apple Business Manager integration.** Needs an Apple-account + server component. v2+.
- **Bulk operations.** Per-decision (D5.1), explicitly out of scope.
- **`crates.io` publishing.** Per-decision (D3), GitHub-only; this won't flip.
- **mdbook docs site.** Per-decision (D2), no docs site in v1; can add in v2 if it gets past a single README.
- **Authenticode certificate.** Per-decision (D4), no cert; this won't flip.
- **Apple iOS 17+ Restore flow.** Different protocol (NSKeyedArchiver-based) — would be a Phase 8+.