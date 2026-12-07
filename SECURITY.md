# Security policy

## Supported versions

Security fixes are made against `main`. The latest tag (`v0.2.0`) is also
supported.

| Version | Supported |
| --- | --- |
| `main` | Yes |
| `v0.2.0` (latest tag) | Yes |
| Older versions | No |

## Reporting a vulnerability

Use GitHub's private reporting flow: open the repository's **Security** tab and
choose **Report a vulnerability**, or go directly to
<https://github.com/dtg01100/configuratorlinux/security/advisories/new>.
This creates a private GitHub Security Advisory visible only to you and the
maintainers.

If private advisories are unavailable, open a minimal issue that asks for a
private channel. Do **not** include exploit details in that issue.

In either case, do not include any of the following in the initial report or in
public issues:

- exploit details or proof-of-concept code before a private channel exists
- real device identifiers (UDIDs, serial numbers, ECIDs) or device names
- pairing records, `EscrowBag` values, or supervision private keys
- certificates or private keys used for supervision
- `.organization` export files (they contain private key material)
- real `.mobileconfig` profiles or MDM credentials

Redact logs and screenshots. If a reproduction needs real data, describe the
shape of the input and wait for a private channel before sharing it.

## Scope

`configuratorlinux` performs supervised iOS enrollment and firmware operations
over USB. Two areas deserve particular care:

- **Firmware restore/erase is destructive.** Erase wipes all content and
  settings and orphans supervision; it is enabled on Linux only. Update
  (data-preserving restore) is not validated and remains disabled. Do not run a
  restore test against a device whose data you need.
- **Identity material.** Supervision private keys and `.organization` exports
  authenticate this tool to devices and Apple services. Anyone holding them can
  act as the organization's supervision identity. Keep them out of reports,
  logs, patches, and test fixtures; never commit real keys, pairing records,
  certificates, or device data to the repository.

Reports about documentation, packaging, or CI configuration are welcome through
the same channel when they affect security (for example, a workflow that could
expose secrets).
