# configuratorlinux — docs

Planning and design artifacts for the project. Everything that isn't Rust source
or a config file lives here.

## Layout

```
docs/
├── README.md            ← this file
├── RELEASING.md         ← maintainer pre-push checklist for cutting a release
├── ui/
│   ├── mockup.html      ← populated-state mockup of the original five screens (Firmware was added later)
│   ├── empty-states.html  ← empty / loading / error variants of every screen
│   └── modals.html      ← every modal dialog (New org, Delete confirm, etc.) + toasts
├── flows/
│   ├── README.md        ← prose descriptions of every user flow (27 total)
│   └── index.html       ← visual SVG diagrams for the critical journeys
├── specs/               ← implementation contracts
│   ├── org-json-schema.md        # Org struct + JSON file format
│   ├── mobileconfig-schema.md    # .mobileconfig file + cloud config payload
│   ├── lockdown-keys.md          # every lockdown.GetValue key we read
│   ├── cli-reference.md          # every subcommand, flag, output, exit code
│   ├── apple-organization-format.md  # reverse-engineered Apple Configurator 2
│   │                              # `.organization` file layout (plist + PKCS#12)
│   └── test-strategy.md          # mocks, fixtures, hermetic-vs-real split
├── screenshots/
│   └── README.md        ← screenshot regeneration and provenance (PNGs are rendered from the app)
└── plans/               ← bite-sized task breakdowns for each phase
    ├── phase-1-device-enumeration.md
    ├── phase-2-org-and-profile.md
    ├── phase-3-cert-chain.md
    ├── phase-4-enrollment.md
    ├── phase-5-ui-wiring.md
    ├── phase-6-packaging.md
    └── phase-7-distribution.md
```

## How to read

**For a quick visual sense of the app:**
1. Open `docs/ui/mockup.html` in a browser. Click between the tabs at the top.
2. Open `docs/flows/index.html` for visual flow diagrams.

**For full flow descriptions:**
- `docs/flows/README.md` — every interaction in the app, in prose.

**For the engineering plan:**
- `docs/plans/` — per-phase implementation plans with task breakdowns and
  verification steps.

## Status

| Artifact | State |
|---|---|
| UI mockup | Final — populated state + empty/loading/error variants + modals, all rendered (`docs/ui/mockup.html`, `empty-states.html`, `modals.html`). These are historical design mockups; the rendered screenshots are current. |
| User flows (prose) | 36 flows enumerated: setup (2), devices (9), orgs (6), enrollment (5), profiles (4), maintenance (4), error/recovery (6). |
| User flow diagrams | 6 SVG diagrams covering first-run, run-enrollment, error tree, backup/migration, pairing sequence, cert rotation. |
| Spec docs | 6 implementation contracts: Org JSON schema, mobileconfig + cloud config schemas, lockdown keys, full CLI reference, Apple `.organization` file format, test strategy. Phases 1-7 reference these. |
| Detailed phase plans | 7 files in `docs/plans/`: each phase has its own task list with file paths, code sketches, verification steps, commits. They are historical design plans; the shipped tree and `CHANGELOG.md` supersede details where they differ. |
| Implementation | Linux is the supported platform; Windows is best-effort. `main` and the `v0.2.0` tag are the only published source; no binaries are published. `cargo build --release` works, the test suite passes, and the binary launches without panic. |
| Packaging | `packager.toml` targets `cargo-packager` v0.11.8. The Windows MSI is the only bundle produced (best-effort, unsupported platform); `.github/workflows/windows.yml` builds and uploads it as a workflow artifact for tags and manual dispatch, and publishes no Release. Linux AppImage was dropped on 2026-10-15; Linux users build with `cargo build --release`. |
| Release state | `v0.2.0` is tagged and pushed (2026-12-07). There is no GitHub Release and no binary asset; the only bundles are CI workflow artifacts. The older local `v0.1.0` tag was never pushed. See `CHANGELOG.md` and `docs/RELEASING.md`. |
| Post-tag work | PNG screenshots in `docs/screenshots/` (rendered from the app; the PNG wins where a mockup and a screenshot differ), plus the `[Unreleased]` entries in `CHANGELOG.md`. |
| Open decisions | All five locked (D1–D5). |

## Conventions

- HTML files are self-contained (no CDNs, no external assets). Open via
  `file://` or serve with any static server.
- SVG diagrams are hand-authored inline.
- Prose in `flows/README.md` is the source of truth for flow names + numbering;
  the SVG diagrams reference those section numbers (e.g. "Section 3.1").
