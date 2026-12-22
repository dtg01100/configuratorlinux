# Spec 4 — CLI reference

**Status:** implementation-ready spec
**Authoritative for:** every CLI subcommand, flag, output format, and exit code.
**Reference:** each GUI action calls the same backend as one of these subcommands.

---

## Conventions

- **Invocation:** `configuratorlinux <subcommand> [flags] [<positional args>]`
- **No args:** launches the GUI (out of scope for this spec).
- **Subcommands** are grouped by domain: `device`, `org`, `enroll`, `profile`, `config`.
- **Unknown flags are a usage error.** A flag a verb does not accept exits 2
  with `error: unknown flag --x for <verb>` and the verb's usage line, and it
  is rejected *before* the verb runs — so a typo cannot create an org, rotate
  a supervision chain, or write a profile. (`enroll run --yes` is the
  one flag that skips a prompt rather than gating acceptance; see
  §enroll run.)
- **Value-taking flags accept both `--flag value` and `--flag=value`.** The
  space form rejects a value that begins with `-` (use `--flag=-value` for
  that), and a flag that is present without a value exits 2.
- **Global flags** come before the subcommand:
  - `--config-dir <path>` — override the default platform config dir. Useful for tests.
  - `--json` — emit machine-readable JSON instead of human text. Every subcommand honors this.
  - `--no-color` — strip ANSI color codes from text output. Accepted for
    compatibility: the text output is plain (no colour codes are
    emitted), so this is currently a no-op.
  - `-v` / `--verbose` — extra log output (RUST_LOG=debug).
  - `-h` / `--help` — per-subcommand help.
  - `-V` / `--version` — version + commit hash.

### Output formats

Each subcommand has two output modes:

**Text (default):** human-readable, with the values the operator needs at a glance. Examples below.

**JSON (`--json`):** stable, machine-parsable. Every subcommand's JSON shape is documented. JSON is the contract used by the GUI during tests and by shell scripts.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | Generic / unexpected error |
| 2 | User input error (bad flag, unknown subcommand, missing arg, validation failure) |
| 3 | Device error (no device, pairing failure, lockdown timeout, MobileConfigService error) |
| 4 | Network / system service error (usbmuxd unreachable, MDM server unreachable) |
| 5 | Certificate / profile error (chain not generated, fingerprint mismatch, plist invalid) |
| 130 | SIGINT (Ctrl-C during a long-running op) |

The GUI surfaces these as toasts / live-log entries mapped by exit code. Exit 130 never produces structured output; the GUI catches SIGINT itself.

---

## `configuratorlinux device`

Device-side I/O. All subcommands operate on a connected, paired (where required) iOS device.

`configuratorlinux device` with no verb prints the module usage to stderr and exits 2. `device --help` prints usage and exits 0. Value flags may appear before or after the positional UDID (`device info --json <udid>` and `device info <udid> --json` both work).

### `device list`

List devices visible over usbmuxd.

```
$ configuratorlinux device list
UDID                                STATE      MODEL        iOS
00008110-001234ABCD                 paired     iPad13,4     17.5.1
00008120-001234EF12                 unpaired   iPhone15,3   18.0
00008130-0012347890                 paired     iPhone15,2   17.5.1
```

`STATE` is one of: `paired`, `unpaired`, `recovery`, `locked` (lockdown refused the session). Devices in Recovery mode still show up but most actions will refuse them.

JSON:
```json
[
  {
    "udid": "00008110-001234ABCD",
    "device_name": "Acme-iPad-07",
    "product_type": "iPad13,4",
    "product_version": "17.5.1",
    "state": "paired",
    "is_supervised": true,
    "model_number": "MP2F3LL/A"
  },
  ...
]
```

Flags: `--json`, `-v` (include serial + WiFi MAC + UDID full)

Exit: 0 when at least one device is listed, 4 otherwise. The two ways to get
4 are now distinguishable in the message, because they call for opposite
actions:

| Cause | stderr | Exit |
|---|---|---|
| usbmuxd answered, no device attached | `(no devices connected — usbmuxd is running and lists no iOS device)` | 4 |
| daemon unreachable (no socket, refused) | `error: usbmuxd is not reachable: <transport detail>` | 4 |
| socket exists, not openable by this user (EACCES) | `error: permission denied on the usbmuxd socket: <detail>` + a hint naming the group / udev rule | 4 |

All three are the same *class* of failure (system service), so the exit code
is shared; a script that needs to branch on which one reads stderr. Earlier
builds folded an enumeration error into an empty list, so all three
printed `(no devices connected — start usbmuxd and plug in an iOS device)`
and pointed at the wrong fix for two of them.

### `device info <udid>`

Print every lockdown key we read for the named device. Same format as the GUI Info panel.

```
$ configuratorlinux device info 00008110-001234ABCD
DeviceName              Acme-iPad-07
ProductType             iPad13,4
ProductVersion          17.5.1
BuildVersion            21F90
SerialNumber            F2LXY9ABCDE
UniqueDeviceID          00008110-001234ABCD
ModelNumber             MP2F3LL/A
HardwareModel           J307AP
DeviceClass             iPad
ActivationState         Activated
IsSupervised            true
OrganizationName        Acme Corp
OrganizationMagic      7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f
WiFiMACAddress          a4:5e:60:de:7f:01
```

Flags: `--json` (accepted before or after `<udid>`)

Exit: 0 success, 2 unknown UDID, 3 device error.

### `device pair <udid>`

Pair the host with the device. The device shows a "Trust This Computer?" dialog; the user taps Trust + enters passcode. The handshake runs in-process (lockdown `Pair` request) — no `idevicepair` tool required.

```
$ configuratorlinux device pair 00008120-001234EF12
✓ paired 00008120-001234EF12
```

Flags: `--json`, `--timeout <seconds>` (default 60; must be 1–86400, otherwise exit 2).

`--timeout` bounds the **whole** attempt — reaching usbmuxd, the key/certificate
generation, the trust-prompt poll — not just the prompt. A peer that accepts
the connection and never answers therefore fails as `PairingTimeout` instead of
hanging indefinitely. A debug build generates the host key slowly, so a short
`--timeout` can expire before the prompt appears; `--timeout 300` is the answer.

Exit: 0 success, 2 unknown UDID, 3 user rejected / timeout / device refused the
session, 4 usbmuxd unreachable or not openable (see `device list` for the three
usbmuxd causes).

### `device reset <udid>`

Erase all content and settings through MCInstall `EraseDevice`. The installed
iOS version is kept; this is not a firmware restore and does not flash an IPSW.
The device reboots to Setup Assistant. The command is available for any paired
device; if the device refuses `EraseDevice` (typical on an unsupervised device)
the MCInstall error is reported.

```
$ configuratorlinux device reset 00008110-001234ABCD --yes
✓ reset requested for 00008110-001234ABCD (content erased; iOS kept)
```

`--yes` is required — without it the command refuses before opening a device
connection. The GUI's **Reset** action uses the same request and requires the
operator to type `ERASE` in its confirmation dialog.

Flags: `--yes`, `--json`

Exit: 0 success, 2 missing `--yes` or UDID, 3 device/service error.

### `device afc ls <udid> <path>`

Read-only AFC browse over `com.apple.afc`: list the entries at
`<path>` on the device, one full path per line (`.`/`..` dropped).
Each entry is annotated with its `GetFileInfo` stat (`st_ifmt`,
`st_size`) — a stat the device does not answer leaves the entry
with its bare name rather than failing the listing. There is no
write path behind the verb.

```
$ configuratorlinux device afc ls 00008110-001234ABCD /var/mobile/Library/Logs/CrashReporter
/var/mobile/Library/Logs/CrashReporter/DiagnosticLogs-2026-09-30-090011.ipd
/var/mobile/Library/Logs/CrashReporter/LastCrashReporter-2026-10-14-101522.ips
```

With `--recursive` the walk descends into subdirectories (never
following `.`/`..`). With `--json` it prints
`{"path": "…", "recursive": bool, "entries": [{"path", "name",
"kind", "size", "link_target"}, …]}`. A path the device does not
carry fails with the AFC error (exit 3); a missing sub-verb or
argument is a usage error (exit 2).

Flags: `--json`, `--recursive`.

### `device syslog <udid>`

Tail the device's syslog relay (`com.apple.syslog_relay`) to stdout:
one line per device log message, flushed as each arrives. Lines are
framed `<line>\n\x00` on the wire and reassembled across read
boundaries. The tail runs until the relay ends (the device drops the
socket) or the operator interrupts — both exit 0; a device-side
failure exits with the device error. There is no colouring of the
stream (lines are plain device text; `--no-color` is accepted for
parity and is a no-op in practice).

```
$ configuratorlinux device syslog 00008110-001234ABCD
Oct 14 13:11:02 Acme-iPad-07 SpringBoard[72]: …applicationWillResignActive…
Oct 14 13:11:03 Acme-iPad-07 profiled[142]: …applying MDM profile…
```

Flags: `--filter <substring>` (repeatable; a line must contain every
filter substring), `--no-color`.

### `device restart <udid> --yes`

Reboot the device via MCInstall (`RequestType = RestartDevice`). The
device drops off the service socket as it goes down; the disconnect
that follows is treated as success (the same contract as
`device reset`). A reboot interrupts any in-flight enrollment or
restore, so `--yes` is required — without it the verb refuses (exit 2)
and never touches the device.

```
$ configuratorlinux device restart 00008110-001234ABCD --yes
✓ restart requested for 00008110-001234ABCD
```

With `--json`, prints `{"udid": "…", "restart": "ok"}`. On a
device-side failure the verb exits 3.

Flags: `--yes` (required), `--json`.

### `device recovery <udid> --yes`

Send the device into recovery mode via the lockdown `EnterRecovery`
request. The device acks and then reboots into recovery, dropping the
session — the ack is the success signal. A reboot interrupts any
in-flight enrollment or restore, so `--yes` is required — without it
the verb refuses (exit 2) and never touches the device. Nothing is
flashed.

```
$ configuratorlinux device recovery 00008110-001234ABCD --yes
✓ entering recovery for 00008110-001234ABCD
```

With `--json`, prints `{"udid": "…", "recovery": "ok"}`. On a
device-side failure the verb exits 3.

Flags: `--yes` (required), `--json`.

---

## `configuratorlinux org`

Org CRUD. See [org-json-schema.md](./org-json-schema.md) for the storage format.

### `org list`

List every org on this host.

```
$ configuratorlinux org list
UUID                                    NAME              CHAIN          MDM URL
7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f    Acme Corp         ready          https://mdm.acme.example.com/mdm
a2b8d4f1-1e3c-4a90-b6d8-7e2f9c0a3b41    Northwind Traders  not-generated  https://mdm.northwind.example.com/mdm
```

`CHAIN` is `ready` or `not-generated`.

Flags: `--json`

Exit: 0 success; 5 on list, render, or JSON error.

### `org create --name <n> --mdm-url <u>`

Create a new org. Generates a UUID, writes the JSON, prints the UUID.

```
$ configuratorlinux org create --name "Acme Corp" --mdm-url https://mdm.acme.example.com/mdm
✓ created org 7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f
Next: run `configuratorlinux enroll init --org 7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f`
```

Flags: `--json`, `--address <a>`, `--phone <p>`, `--email <e>`, `--notes
<text>` (all optional, stored on the org; notes are local-only and not
carried by `.organization` export).

Exit: 0 success, 2 validation (name too long, mdm-url not https), 5 disk error.

### `org delete <uuid>`

Delete the org JSON **and** the supervision cert chain directory. Requires `--yes`; without it the command prints what would be deleted and exits 2 (there is no interactive prompt).

```
$ configuratorlinux org delete 7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f --yes
Deleting org Acme Corp (7f3a1e62…)
  ✓ removed org JSON
  ✓ removed supervision chain
⚠ Devices supervised under this org are now orphaned.
```

Flags: `--yes`, `--json`

Exit: 0 success, 2 unknown UUID.

### `org update <uuid>`

Patch an org's metadata. Flags below are all optional; only those provided are changed.

```
$ configuratorlinux org update 7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f --name "Acme Corp HQ" --mdm-url https://mdm-v2.acme.example.com/mdm --skip-pane appleid --skip-pane touchid --no-skip-pane tos
✓ updated org Acme Corp HQ (7f3a1e62…)
```

Flags:
- `--name <n>`
- `--mdm-url <u>`
- `--address <a>`, `--phone <p>`, `--email <e>`, `--notes <text>` (empty string clears)
- `--skip-pane <p>` (repeatable, ADD to skip list)
- `--skip-preset minimal|standard|all` (ADD every pane in the preset)
- `--no-skip-pane <p>` (repeatable, REMOVE from skip list)
- `--mdm-unremovable` / `--no-mdm-unremovable`
- `--json`

Skip pane names are validated before the write; an unknown pane exits 2.

Exit: 0 success, 2 unknown UUID or validation.

### `org set-wifi <uuid>`

Store a managed Wi-Fi `.mobileconfig` for the org. Enrollment installs it
after supervision and before the vendor MDM profile. The file is written
beside the org JSON as `<uuid>.wifi.mobileconfig`, mode 0600, because the
profile carries the network password.

```
$ configuratorlinux org set-wifi 7f3a1e62-… --ssid example_wlan --password '…' --encryption WPA2
✓ Wi-Fi configured for Acme Corp (SSID: example_wlan, WPA2)

$ configuratorlinux org set-wifi 7f3a1e62-… --path ~/wifi.mobileconfig
✓ Wi-Fi configured for Acme Corp (SSID: example_wlan, WPA)
```

Flags (two modes, mutually exclusive):
- `--path <file>` — preserve an existing profile byte for byte. `--password`,
  `--password-stdin`, and an explicit `--encryption` are rejected in this mode
  (exit 2), because the profile already carries its credentials.
- `--ssid <ssid> (--password <password> | --password-stdin) [--encryption WPA|WPA2|WPA3|WEP|None]`
  — generate a managed Wi-Fi profile. `--password` and `--password-stdin` are
  mutually exclusive; a password is not required when `--encryption None`.
  `--password-stdin` reads one line from stdin (trailing newline/CR stripped)
  so the password does not appear in shell history or process arguments.
- `--json`

Exit: 0 success, 1 unreadable file or stdin read error, 2 validation / unknown UUID, 5 write error.

### `org clear-wifi <uuid>`

Remove the org's stored Wi-Fi profile and companion file.

Flags: `--json`

Exit: 0 success (including "nothing configured"), 2 unknown UUID, 5 write error.

### `org import --from <org.json> | --from-dir <backup-dir> | --from-ios-enroll [<path>]`

Adopt an org (or an entire backup) from another location into the
canonical config dir. The source JSON is schema- and chain-validated
before anything is copied; the cert files are then moved into
`<config_dir>/supervision/<uuid>/` and the JSON's stored paths are
rewritten to point at the new location.

Single-file import:

```
$ configuratorlinux org import --from /mnt/backup/orgs/7f3a1e62-….json
✓ imported org Acme Corp (7f3a1e62-…)
```

Directory import expects a backup layout of `orgs/*.json` and
`supervision/<uuid>/{root,intermediate,intermediate.key}.pem`:

```
$ configuratorlinux org import --from-dir /mnt/backup/
✓ imported org Acme Corp (7f3a1e62-…)
✓ imported org Northwind Traders (a2b8d4f1-…)
```

Legacy `apple_device_cli` import adopts the layout the original
ios-enroll Python tool wrote: `cert.der` + `key.der` + `org.json`.
`--from-ios-enroll` accepts either one org directory or a whole store
(the parent directory whose subdirectories are orgs), so migrating off
the Python tool is one command:

```
$ configuratorlinux org import --from-ios-enroll
✓ imported org Acme Corp (88888888-…)
✓ imported org Northwind Traders (11111111-…)
– skipped /home/user/.config/apple_device_cli/orgs/NewTestOrg (no org.json: nothing to name or enroll against)
```

With no value the flag reads the standard store,
`$XDG_CONFIG_HOME/apple_device_cli/orgs` (else
`~/.config/apple_device_cli/orgs`); with a value it reads that path.

**Identity.** The org id comes from the first of these that exists:

1. **The Apple identity UUID in the cert's subject CN** —
   `CN=Apple Configurator: <name> (<UUID>)`. Orgs adopted from an
   Apple Configurator 2 `.organization` carry this, and it must be
   the org id so devices keep the cert chain they were supervised
   under.
2. **`org.json`'s `org_id`** — either a bare UUID or the MDM-topic
   form `com.apple.mgmt.External.<uuid>`. This is the only identity
   the Python tool recorded for orgs it minted itself (`identity.py`
   writes `CN=Apple Configurator: <name>`, no UUID).
3. **A UUID derived from the certificate's SHA-256**, when nothing was
   recorded. Deterministic, so re-importing the same cert lands on
   the same org rather than creating a duplicate; the CLI prints a
   `note:` and `--json` lists the id under `derived_ids`.

**Batch behaviour.** One unadoptable directory never aborts the run:
directories with no `org.json` are reported as skipped, and directories
that fail validation are reported as failures, both on stderr (`–
skipped <dir> …`, `✗ failed <dir>: <reason>`) and in the JSON body
(`skipped` / `failed`). The run succeeds if at least one org was
adopted.

Name, MDM URL, and the optional contact fields (`address`, `phone`,
`email`) plus `created_at` are carried over from `org.json`. Its
`checkin_url`, `mdm_topic`, `identity_ref`, `mdm_description` and
`*.mobileconfig` paths have no home in the org schema and are dropped.

If an imported UUID already exists locally, the operator is prompted
to confirm the overwrite unless `--yes` is passed. The refusal happens
*before* anything is written: the import is planned, the collision is
reported, and the existing org JSON and supervision chain are left
untouched (the exit code is 2). With `--yes` the org and its chain are
replaced — the new chain is staged and renamed into place, so a failure
mid-import still leaves the previous identity intact.

JSON output (`--json`):

```json
{
  "imported": [
    {
      "id": "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f",
      "name": "Acme Corp",
      "chain": "ready",
      "mdm_url": "https://mdm.acme.example.com/mdm"
    }
  ],
  "overwritten": [],
  "count": 1,
  "format": "ios-enroll-legacy",
  "skipped": ["/home/user/.config/apple_device_cli/orgs/NewTestOrg"],
  "failed": [{"source": "…/Broken", "error": "invalid org: cert DER parse: …"}],
  "derived_ids": []
}
```

Flags:
- `--from <path>` — source file. The format is auto-detected from the
  extension:
  - `.organization` (or any binary plist with an `identityReference`
    key) → Apple Configurator 2 export; the PKCS#12 blob is decoded
    with Apple's default password `password` and adopted as the
    supervision cert chain.
  - `.json` → native Org JSON (single file, the JSON's stored
    supervision-chain paths must point to readable cert files).
- `--from-dir <path>` — directory containing `orgs/*.json` (and matching
  `supervision/<uuid>/` subdirs). Mutually exclusive with `--from` and
  `--from-ios-enroll`. Native format only; Apple `.organization`
  directory exports are not yet supported.
- `--from-ios-enroll [<path>]` — legacy `apple_device_cli` source: one
  org directory, or a store of them. The path may be omitted to use the
  standard `apple_device_cli/orgs` location. Each org directory holds
  `cert.der` + `key.der` + `org.json` (the `mdm.mobileconfig`,
  `wifi.mobileconfig` and `*.lock` siblings are ignored). Mutually
  exclusive with `--from` and `--from-dir`.
- `--yes` — replace existing org(s) instead of refusing the import.
- `--json` — emit JSON instead of text. Output has one top-level `format`
  field (`"native"`, `"apple-organization"`, or `"ios-enroll-legacy"`);
  `apple_organization: true` is included only when the source was an
  Apple `.organization` file.

Exit:
- 0 success (a batch import that adopted at least one org, even if
  other directories were skipped or failed — inspect `failed` in JSON)
- 1 source path does not exist (`--from` / `--from-dir` /
  `--from-ios-enroll` was not found, or the bare flag found no store
  at the standard location)
- 2 malformed JSON, schema validation, an existing org without `--yes`,
  missing source flag, mutually-exclusive flags, unsupported file
  format, or a source directory with no adoptable orgs
- 5 supervision chain error (cert file unreadable, PEM invalid,
  Apple PKCS#12 blob malformed / wrong password,
  fingerprint mismatch) — same family as `enroll validate` chain errors

### `org export <UUID> (--to <path.organization> | --stdout)`

Build an Apple Configurator 2 compatible `.organization` file from an
existing org. Round-trip partner to `org import` — the produced file
can be re-imported with `org import --from <file.organization>` and
the UUID + cert fingerprint will be byte-equal to the source.

Requires the org to have a supervision chain (run `enroll init` first).

```
$ configuratorlinux org export 66666666-7777-4888-8999-aaaaaaaaaaaa \
    --to /tmp/Acme.organization
✓ exported org Acme Corp (66666666-…) to /tmp/Acme.organization
   (3100 bytes, 1 cert, 1 key)
```

`--stdout` writes an `.organization` file to stdout instead of a file,
so the export can be piped anywhere without a temp file:

```
$ configuratorlinux org export 66666666-… --stdout > Acme.organization
✓ exported org Acme Corp (66666666-…) to stdout (3100 bytes, 1 cert, 1 key)
```

The summary line goes to **stderr** in this mode, so stdout carries the
payload and nothing else. Both destinations call the same builder, so
their content cannot drift apart (the embedded PKCS#12 is encrypted
with a fresh random salt on every encode, so two exports of one org are
not byte-identical — but both carry the same cert and key and re-import
to the same identity). Since the plist embeds the supervision private
key (see below), `--stdout` never creates a file on disk — a pipe, or a
file you redirect to, is the only copy.

The exported file is a binary plist with the canonical Apple keys
documented in [apple-organization-format.md](./apple-organization-format.md):
`name`, `UUID`, `mdmServer`, optional `address`/`phone`/`email` (if set
on the org), and `identityReference` (the supervision cert + private
key as a PKCS#12 PFX, encrypted with Apple's hard-coded default
password `password`).

Flags:
- `--to <path>` — destination `.organization` file. Mutually
  exclusive with `--stdout`; exactly one is required. The file is
  written atomically, mode 0600.
- `--stdout` — write the bytes to stdout. Mutually exclusive with
  `--to` and with `--json` (the payload and a JSON document cannot
  share stdout); either combination exits 2 before anything is
  written.
- `--json` — emit JSON instead of text:
  ```json
  {
    "exported": true,
    "uuid": "66666666-7777-4888-8999-aaaaaaaaaaaa",
    "path": "/tmp/Acme.organization",
    "size": 3100,
    "format": "apple-organization"
  }
  ```

Exit:
- 0 success
- 2 unknown UUID (mapped from the typed `ExportError::OrgNotFound`, so a
  rewording of the message cannot change the exit code; this is the same
  code the exit-code table above assigns to a user-input error)
- 2 missing destination (neither `--to` nor `--stdout`), both given, or
  `--stdout --json`
- 5 missing supervision chain (no `root.pem` / `intermediate.key` in
  `<config_dir>/supervision/<uuid>/`), or an existing org JSON that fails
  to load/validate (corrupt JSON or fingerprint mismatch)
- 1 stdout write failed (a closed pipe)

---

## `configuratorlinux enroll`

The core supervised enrollment flow. See [mobileconfig-schema.md](./mobileconfig-schema.md) for the artifacts.

### `enroll init --org <uuid>`

Generate the supervision identity for an org. Apple Configurator uses a **single self-signed cert**, so there is no root→intermediate hierarchy: the same PEM bytes are written to both `root.pem` and `intermediate.pem` (see [`apple-organization-format.md`](./apple-organization-format.md) §Cert). `enroll validate` asserts the two files are byte-identical.

```
$ configuratorlinux enroll init --org 7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f
Generating cert for Acme Corp…
  ✓ self-signed cert (20y, rsa-2048) — fingerprint 1416…
✓ chain ready
```

Flags: `--json`, `--root-validity-years <n>` (default 20), `--key-type <rsa-2048|ecdsa-p256>` (default `rsa-2048`). A missing or non-numeric `--root-validity-years`, a value below 1, or a value above 200, is a usage error (exit 2).

`--intermediate-validity-years <n>` caps the single cert's validity:
the cert is valid for `min(--root-validity-years,
--intermediate-validity-years)` years (both `not_after` fields in the
JSON report agree — there is only one cert). A cap above the root
value, or a malformed/absent value, is a usage error (exit 2).

Exit: 0 success, 2 unknown org, 5 generation error, 1 unexpected.

### `enroll run --org <uuid> --udid <udid>`

Run the full supervised enrollment on a single device.

Prerequisites: device is paired; org has a cert chain (`enroll init`); device is in normal mode (not Recovery).

```
$ configuratorlinux enroll run --org 7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f --udid 00008110-001234ABCD
[1/5] Pair                  ✓ already paired
[2/5] Push cert + supervision ✓ push
[3/5] Wi-Fi                 ✓ managed Wi-Fi installed
[4/5] Verify supervised     ✓ IsSupervised=true after 4.2s
[5/5] MDM enroll            ✓ MDM URL/profile ready
✓ enrollment complete
```

Flags:
- `--org <uuid>` — the org whose chain/profile to push (required)
- `--udid <udid>` — the target device (required)
- `--timeout <seconds>` (default 30; a missing or non-numeric value, one below 1, or one above 86400 (24 h), exits 2)
- `--mdm-only` — the device is presumed already supervised: skip the
  cloud-config/cert push (`push` reports `skipped`) and install only
  Wi-Fi + the vendor MDM profile. Pair and verify still run. The JSON
  report carries `"mdm_only": true`.
- `--no-verify` — skip the supervision poll (`verify` reports
  `skipped`, `"no_verify": true`); the run can still succeed. The two
  flags cannot be combined — refused with exit 2 before anything runs.
- `--yes` — skip the confirmation prompt. Without it, `enroll run`
  prints the org/device plan and asks on stdin (`Proceed? [y/N]`);
  anything but `y`/`yes` (including EOF) aborts with exit 2 before
  the device is touched. Scripts that enroll unattended pass `--yes`.
- `--fail-on-mdm-error` — treat a `mdm_enroll` step that ends `warning`
  (profile staged for Setup Assistant) or `failed` as exit 4. Without it the
  run still exits 0 with `mdm_enroll: warning`, which is the normal
  deferred-enrollment state on a device with no network yet.
- `--json` — machine-readable report

JSON output:
```json
{
  "org_id": "7f3a1e62-…",
  "udid": "00008110-…",
  "pair": "ok",
  "push": "ok",
  "wifi": "ok",
  "verify": "ok",
  "mdm_enroll": "ok",
  "mdm_only": false,
  "no_verify": false,
  "elapsed_seconds": 12.4,
  "errors": []
}
```

Exit:
- 0 all steps OK (`mdm_enroll` may be `warning` if MDM is unreachable — still
  exit 0; the output shows `mdm_enroll: warning`)
- 3 device error paired
- 5 chain/profile push failed, or a hard step failed
- 4 `mdm_enroll` ended `warning` or `failed` (only with `--fail-on-mdm-error`)

### `enroll validate --org <uuid>`

Dry-run: validate the org's setup without touching a device.

```
$ configuratorlinux enroll validate --org 7f3a1e62-…
✓ Org present
✓ Supervision chain present
✓ Root cert on disk, fingerprint matches
✓ Intermediate cert on disk, fingerprint matches
✓ Intermediate valid until 2027-10-14 (363 days)
✗ MDM URL https://mdm.acme.example.com/mdm — DNS resolves, HTTPS unreachable
```

Flags: `--json`, `--check-mdm` (resolve the hostname and probe its TCP endpoint, 3 s connect/read), `--no-check-mdm` (default skip). A host that does not resolve or refuses the connection fails the check; `--check-mdm --no-check-mdm` exits 2.

Exit: 0 all OK, 5 any check failed, 2 usage or mutually exclusive flags.

### `enroll status --udid <udid>`

Report a device's activation + supervision + MDM state.

```
$ configuratorlinux enroll status --udid 00008110-001234ABCD
Device           Acme-iPad-07 (iPad13,4, 17.5.1)
ActivationState  Activated
IsSupervised     true
Organization     Acme Corp (7f3a1e62-…)
MDM enrolled     unknown (not probed)
```

Flags: `--json`

Exit: 0 success, 3 device error.

### `enroll activate --udid <udid>`

Activate a paired, unactivated device.

```
$ configuratorlinux enroll activate --udid 00008110-001234ABCD
Activating Acme-iPad-07…
✓ activation complete
```

Flags: `--json`

Exit: 0 success, 3 device error, 2 already activated.

### `enroll re-enroll --udid <udid>`

Erase the device through MCInstall `EraseDevice` (with `PreserveDataPlan` and
`DisallowProximitySetup` set): all content and settings are removed and the
device reboots to Setup Assistant. This is a factory reset; there is no
cloud-configuration-only request. `--yes` is required — without it the command
exits 2 before opening a device connection, even with `--json`, which changes
only the output format.

```
$ configuratorlinux enroll re-enroll --udid 00008110-001234ABCD --yes
Requesting EraseDevice on 00008110-001234ABCD (all content and settings)…
✓ erase requested; the device will reboot to Setup Assistant
```

Flags: `--yes` (required), `--json`

Exit: 0 success, 2 missing `<udid>` or missing `--yes`, 3 device error.

---

## `configuratorlinux profile`

`.mobileconfig` builder (independent of enrollment — useful for testing or for distributing profiles to other tools).

### `profile build <org-uuid> --out <path>`

Build the `.mobileconfig` for an org and write to disk.

```
$ configuratorlinux profile build 7f3a1e62-… --out /tmp/acme.mobileconfig
✓ wrote /tmp/acme.mobileconfig (3.2 kB, 3218 bytes)
Fingerprint: 8f3a1e62
```

The fingerprint is the first 4 bytes of the profile's SHA-256 as 8 hex
characters (not MD5).

Flags: `--json`

Exit: 0 success; 2 unknown org or invalid profile data (bad stored vendor profile / unparseable root PEM); 5 absent chain, I/O, or plist error.

---

## `configuratorlinux config`

Operational / introspection commands (not for normal user workflows).

### `config where`

Print the resolved config dir paths.

```
$ configuratorlinux config where
config_dir    /home/user/.config/configuratorlinux
orgs_dir      /home/user/.config/configuratorlinux/orgs
supervision_dir /home/user/.config/configuratorlinux/supervision
logs_dir      /home/user/.config/configuratorlinux/logs
log_file      /home/user/.config/configuratorlinux/logs/configuratorlinux.log
platform      linux x86_64 (fedora 44)
```

Flags: `--json`

Exit: 0 success; 2 if the config dir cannot be resolved; 5 on JSON error.

### `config capabilities`

Print the live capability table (same statuses as the GUI About screen).

```
$ configuratorlinux config capabilities
usbmuxd        reachable
idevice        0.1.65
enumerate_devices available
device_info    available
pair           available
afc_browse     available
syslog_tail    available
restart        available
enter_recovery available
supervise      available
mdm_enroll     available
store_wifi_profile available
device_reset   available
configure_via_apple_cert unavailable
firmware_restore_ipsw available
enter_dfu      unavailable
exit_dfu       unavailable
app_install_via_configurator_sign unavailable
blueprint_push unavailable
```

`idevice` is the version Cargo resolved (stamped from `Cargo.lock` at build
time), not this project's own version — it used to print `0.1.0` there.
Every row after the first two is `Capability::is_available`; the reasons a
row is unavailable live in the JSON `tooltip` field and in the About screen's
hover text.

JSON:
```json
{
  "usbmuxd_reachable": true,
  "idevice_version": "0.1.65",
  "capabilities": [
    { "name": "enumerate_devices", "is_available": true, "tooltip": "Lists iOS devices via usbmuxd." },
    { "name": "afc_browse", "is_available": true, "tooltip": "Browses the device AFC tree read-only (com.apple.afc): lists a directory and stats each entry. No write path." }
  ]
}
```

The array lists every capability; the sample above is abbreviated to two rows.

Flags: `--json`

Exit: 0 success, 4 usbmuxd unreachable.

### `config log --tail`

Print the last N lines of the log file. Default `--tail 200`; `-n` is an alias.

Every run appends to `<config_dir>/logs/configuratorlinux.log`: one line per
invocation (command + verb + config dir, **never flag values**, so a Wi-Fi
password cannot reach the file) plus the operational events the verbs log
(`org create`, `org delete`, `org import`, `enroll init`, `enroll run`,
`device pair`, `device reset`, `profile build`). The file is created 0600
with `-rw-------`, is written by the GUI too, and rotates to
`configuratorlinux.log.1` when it passes 4 MiB.

```
$ configuratorlinux config log --tail 5
2026-12-01T19:13:18.395237Z  INFO configuratorlinux 0.1.0 (2aa08a862864): profile build (config /home/user/.config/configuratorlinux)
2026-12-01T19:13:18.400742Z  INFO profile build: 5629755a-ce60-4678-ae8f-bc9f1d8b64b7 -> /tmp/acme.mobileconfig
2026-12-01T19:14:02.118003Z  INFO configuratorlinux 0.1.0 (2aa08a862864): device pair (config /home/user/.config/configuratorlinux)
2026-12-01T19:14:09.551207Z  INFO device pair: 00008120-001234EF12 paired
2026-12-01T19:14:31.004481Z  INFO configuratorlinux 0.1.0 (2aa08a862864): config log (config /home/user/.config/configuratorlinux)
```

The console copy goes to **stderr** at `warn` by default (stderr at debug with
`-v`, or with `RUST_LOG`), which is why a `-v --json` run still emits a clean
JSON document on stdout. `config log` reads the file only.

Flags: `--tail <n>` / `-n <n>` (default 200; malformed, dangling, or above
1,000,000 exits 2), `--level <debug|info|warn|error>`, `--follow` (`-f`), `--json`.

`--tail 0 --json` prints `[]`; in text mode it prints nothing.

`--level` keeps only lines at or above the named severity (the level token is
taken from its position in the line, so a message that mentions "ERROR" is
still an INFO line). An unknown level is a usage error, exit 2.

`--follow` prints the tail and then streams lines appended by other processes
(a GUI session, a concurrent verb) until interrupted. It polls every 250 ms and
restarts from the top if the file is rotated or truncated. `--follow` cannot be
combined with `--json` — that would turn one JSON document into an unparseable
prefix followed by raw lines — and says so with exit 2.

Exit: 0 on EOF (or when the log file does not exist yet); 2 for an invalid
`--tail`/`-n`, an unknown `--level`, or `--follow --json`. With `--follow` and
no log file, the command waits for the first run to create it.

---

## GUI-to-CLI binding

The GUI does **not** shell out to these subcommands. It calls the same
backends in-process — `App` holds an `Arc<OrgStore>` and an
`Arc<dyn Idevice>` and drives `device::list::list_devices`,
`org_store`, `enrollment`, … directly — so the binary spawns no child
process for its own verbs (the only `Command::new` calls left in the tree are
`openssl` inside `#[cfg(test)]` modules).

The consequence for this spec: the CLI and the GUI are siblings over one
backend, not front-end and implementation. Earlier revisions of this section
claimed the GUI spoke to the CLI over a subprocess and that `src/cli/` was
the only module allowed to touch `org_store.rs` / `device/` / `enrollment/` /
`profile.rs`; neither was true of the code (`src/app.rs` imports all four),
and the in-process route is the deliberate design — it is also why the GUI
can show progress from a long restore without parsing stdout.

`--json` is still the stable machine contract: shell scripts and the
integration tests in `tests/` consume it.
