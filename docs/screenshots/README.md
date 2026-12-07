# Screenshots

These are rendered from the real egui app, not design mockups. `scripts/screenshots.sh`
runs the compiled binary on a headless Xvfb display, points it at the virtual
bench (so the Devices row is a paired device), seeds a demo store with two orgs,
a supervision chain, managed Wi-Fi and a built profile, then clicks through the
top bar and captures each screen at 1280x800.

| File | Screen |
|---|---|
| `01-devices.png` | Devices — one paired device from the virtual bench |
| `02-orgs.png` | Orgs — one org ready (chain + Wi-Fi), one pending |
| `03-enrollment.png` | Enrollment — org and device selected, Run enabled |
| `04-enrollment-confirm.png` | Enrollment — the confirmation modal |
| `05-enrollment-complete.png` | Enrollment — all five steps done, history row added |
| `06-firmware.png` | Firmware — check/download form; Erase enabled on Linux, Restore/Update disabled |
| `07-profiles.png` | Profiles — a built `.mobileconfig`, labelled with its org |
| `08-about.png` | About — versions (stamped from `Cargo.lock`), capabilities, state paths |

## Regenerate

```bash
./scripts/screenshots.sh
```

Needs `xvfb-run` (Xvfb), `xdotool`, and `ffmpeg`; it skips with a message when
one is missing. No USB device and no real usbmuxd are involved — the bench
supplies the device.

The script clicks fixed top-bar coordinates for a 1280x800 window. If the nav
layout changes, update the `CLICK_*` values in the script; it captures after
every click, so a miss is immediately visible in the output.

## Mockups

`docs/ui/*.html` are the pre-implementation designs (`mockup.html`,
`empty-states.html`, `modals.html`). They remain useful as the design record —
including states these screenshots do not cover, like empty/loading/error
variants — but where a mockup and a PNG disagree, the PNG is what ships.
