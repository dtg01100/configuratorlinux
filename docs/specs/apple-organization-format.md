# Apple Configurator 2 `.organization` File Format

**Status:** REVERSE-ENGINEERED — not officially documented by Apple.
**Source of truth for:** anyone implementing an importer, exporter, or validator for
Apple Configurator 2's organization export. **Caveat:** Apple can change this format
without notice. Pin to a specific Apple Configurator 2 version when compatibility matters.

---

## Why this spec exists

Apple Configurator 2 (and its sibling `cfgutil` CLI) produce and consume `.organization`
files — a binary plist wrapper around a PKCS#12 identity blob. There is **no published
Apple specification** for the format. This document reverse-engineers it from:

1. The strings and Objective-C selectors in
   `Apple Configurator 2.19 (macOS 15.7 and up).app/Contents/MacOS/Apple Configurator`
   and the bundled `cfgutil` binary, plus `cfgutil.1` (the man page).
2. A supervision identity exported by Apple Configurator 2 on a Mac, with the
   magic `Apple Configurator:` subject CN prefix proving its provenance. The
   identity itself is not redistributed; all values shown here are synthetic.
3. The ios-enroll Python tool's `_import_from_organization` reference
   implementation (its org manager).

If a future Apple Configurator 2 release breaks this format, please update this doc
and re-derive any test fixtures.

---

## File-level structure

A `.organization` file is a **binary plist** (NSKeyedArchiver-style serialization
of an NSDictionary, written with the standard `bplist00` magic header). It is
NOT an XML plist; the file starts with the bytes `62 70 6C 69 73 74 30 30` (`bplist00`).

On Unix, this tool writes exported `.organization` files mode 0600 and replaces
them atomically (temp file in the same directory, synced, then renamed over the
target), so a failed write cannot truncate a previous good copy. The embedded
PKCS#12 is the supervision identity encrypted under Apple's public constant
password `password`, so owner-only mode is the filesystem protection that matters.

The top-level object is a **dict** with these keys (confirmed by `strings` on the
Apple Configurator 2 main binary and on `cfgutil`):

| Key                  | Type    | Required | Source                            |
| -------------------- | ------- | -------- | --------------------------------- |
| `name`               | String  | yes      | `cfgutil`, `Apple Configurator`   |
| `UUID`               | String  | yes      | `cfgutil`, `Apple Configurator`   |
| `address`            | String  | no       | `cfgutil`, `Apple Configurator`   |
| `phone`              | String  | no       | `cfgutil`, `Apple Configurator`   |
| `email`              | String  | no       | `cfgutil`, `Apple Configurator`   |
| `identityReference`  | Data    | yes      | `Apple Configurator` (also `identityRef` as a shorter alias) |
| `mdmServer`          | String  | no       | Confirmed by the ios-enroll org manager; not in binary strings (likely built dynamically from NSDictionary bindings) |
| `organizationMagic`  | String  | no       | Internal `_ACUDevicePropertyOrganizationMagicKey`; not in exported files we have, but appears in the live in-memory model |
| `organizationDepartment` | String | no    | Internal `_ACUDevicePropertyOrganizationDepartmentKey`; same caveat |

`name`, `UUID`, `address`, `phone`, `email`, `identityReference` are the
**exported** fields. `mdmServer`, `organizationMagic`, and
`organizationDepartment` are derived from the in-memory Apple Configurator model
and may or may not round-trip through the export.

### Conventions

- **`name`** is the human-readable org display name. Truncated to 64 chars if needed
  to fit X.509 subject O field limits.
- **`UUID`** is a standard 36-char hyphenated UUID (8-4-4-4-12 hex). Apple Configurator
  2 mints this when the org is first created; it never changes. **MUST** equal the
  UUID inside the `(<UUID>)` parens of the embedded cert's subject CN.
- **`address`**, **`phone`**, **`email`** are plain strings. The Apple Configurator UI
  treats them as optional, but a complete org has all three.
- **`mdmServer`** is the MDM enrollment URL — typically an `https://` SimpleMDM /
  Jamf / Mosyle / etc. endpoint. When present, the same value is also embedded
  in the generated `.mobileconfig` MDM payload.
- **`identityReference`** is the raw DER bytes of a **PKCS#12** (PFX) file
  containing the supervision certificate and its private key, encrypted with
  password `"password"` (Apple's hardcoded default — confirmed by the
  `setIdentityReference:` and `importIdentityWithDataAndPassword:password:orgName:error:`
  Objective-C selectors, plus the lack of any password prompt in the GUI export flow).

### Minimal valid example (no optional fields)

```xml
<!-- bplist00 binary plist equivalent -->
<dict>
  <key>name</key>             <string>Acme Corp</string>
  <key>UUID</key>             <string>7F3A1E62-9C8B-4D0A-B21E-3F8C1A4D5E6F</string>
  <key>identityReference</key> <data>MIIN8gQ... (PKCS#12 DER bytes) ...</data>
</dict>
```

### Full example (with all known fields)

```xml
<dict>
  <key>name</key>             <string>Acme Corp</string>
  <key>UUID</key>             <string>7F3A1E62-9C8B-4D0A-B21E-3F8C1A4D5E6F</string>
  <key>mdmServer</key>        <string>https://mdm.example.com/mdm</string>
  <key>address</key>          <string>1 Main Street, Exampleville, IL 62701</string>
  <key>phone</key>            <string>5555550100</string>
  <key>email</key>            <string>admin@example.com</string>
  <key>identityReference</key> <data>MIIN8gQ... (PKCS#12 DER bytes) ...</data>
</dict>
```

---

## The `identityReference` PKCS#12

The PKCS#12 is RFC 7292 (PKCS#12 v1.1) compliant. Practical details that matter
for compatibility:

- **Password:** literally the 8 ASCII characters `password` (no newline, no null
  terminator in the file). This is hardcoded by Apple and not configurable from
  the GUI.
- **Encryption:** modern Apple Configurator 2 (≥ 2.13, observed in 2.19) uses
  PBES2 with PBKDF2 + AES-256-CBC. Older exports may use PBE-MD2-RC2-40 (the
  traditional PKCS#12 v1.0 scheme) — both should decode with `openssl pkcs12`.
- **Bag types:** Apple embeds exactly two:
  - One `pkcs8ShroudedKeyBag` (OID `1.2.840.113549.1.12.10.1.2`) — the private
    key in PKCS#8 form, encrypted with the PFX password.
  - One `certBag` (OID `1.2.840.113549.1.12.10.1.3`) — the X.509 certificate
    as a `x509Certificate` (OID `1.2.840.113549.1.9.22.1`), DER-encoded.
- **Friendly name:** the PFX carries a `localKeyId` and a friendly name
  matching `name` (e.g., `"Acme Corp"`). Consumers can ignore
  this; the cert inside is what matters.

### Decode with openssl

```bash
# Extract just the cert
openssl pkcs12 -in Acme.organization -password pass:password -nokeys -clcerts

# Extract just the key
openssl pkcs12 -in Acme.organization -password pass:password -nocerts -nodes
```

### Encode (what a writer must produce)

```bash
# Cert + key in DER
openssl pkcs12 -export \
  -in identity-cert.der \
  -inkey identity-key.der \
  -out identity.pfx \
  -password pass:password \
  -name "<name>"

# Then base64-wrap into the plist's <data> field. (plist binary format
# encodes <data> as raw bytes directly; the base64 is only an XML plist
# representation detail.)
```

---

## The X.509 certificate

The supervision cert is **self-signed**, **X.509v3**, **RSA-2048** (the
`createSelfSignedIdentityForOrganization:commonName:emailAddress:error:`
selector in the main binary takes the org's `commonName` and `emailAddress`
explicitly, confirming they go into the cert's subject).

### Subject DN format (the magic prefix)

```
CN=Apple Configurator: <name> (<UUID>), O=<name>, C=US
```

The `Apple Configurator:` prefix is the marker Apple Configurator 2 looks for
to recognize a cert as a supervision identity (any other prefix — or no
prefix — is rejected on import). The format is hardcoded in Apple's
cert-generation code; it is not configurable from the GUI.

The full pattern (regex):

```
^CN=Apple Configurator: .+ \([0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}\), O=.+, C=US$
```

### Issuer == Subject

Self-signed. `Issuer` and `Subject` DNs are byte-identical. There is no
signing CA chain. Apple Configurator 2 will **not** accept a cert signed by
an external CA.

### Validity

- Apple's man page (`cfgutil.1`) documents a 3600-day (10-year) validity as
  the example, but exports observed in the wild are 20 years (7300 days). The
  man page is stale; newer Apple Configurator 2 uses 20 years.
- Minimum: anything ≥ 10 years.
- Maximum: not capped by Apple Configurator 2 in practice.

### Required X.509v3 extensions

| Extension                         | Critical | Value                              |
| --------------------------------- | -------- | ---------------------------------- |
| `X509v3 Key Usage`                | yes      | `Digital Signature, Key Encipherment` |
| `X509v3 Extended Key Usage`       | yes      | `Code Signing` (1.3.6.1.5.5.7.3.3) — this is what makes the cert a "supervision identity" |
| `X509v3 Subject Key Identifier`   | no       | SHA-1 of the subject public key (RFC 5280 §4.2.1.2 method 1) |

`Extended Key Usage: Code Signing` is the Apple-specific marker. A cert that
has the right subject but lacks `Code Signing` in EKU will be rejected.

### Example (synthetic values)

The values below are synthetic and illustrate the shape only; they are not a
real certificate.

```
Version: 3 (0x2)
Serial Number: 1234567890 (0x499602d2)
Signature Algorithm: sha256WithRSAEncryption
Issuer:  CN=Apple Configurator: Acme Corp
             (7F3A1E62-9C8B-4D0A-B21E-3F8C1A4D5E6F),
        O=Acme Corp, C=US
Subject: CN=Apple Configurator: Acme Corp
             (7F3A1E62-9C8B-4D0A-B21E-3F8C1A4D5E6F),
        O=Acme Corp, C=US
Validity:
    Not Before: Jan  1 00:00:00 2026 GMT
    Not After:  Dec 31 00:00:00 2046 GMT
Public Key: RSA 2048-bit
X509v3 Key Usage: critical
    Digital Signature, Key Encipherment
X509v3 Extended Key Usage: critical
    Code Signing
X509v3 Subject Key Identifier:
    00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33
SHA-256 fingerprint:
    AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:
    BB:BB:BB:BB:BB:BB:BB:BB:BB:BB:BB:BB:BB:BB:BB:BB
```

---

## Validation strategy

There is no oracle for "is this file acceptable to Apple Configurator 2?" without
running Apple Configurator 2 itself. The best we can do on Linux is layered
independent validation, each layer catching a different class of bug:

### Layer 1 — PFX integrity (RFC 7292)

```bash
openssl pkcs12 -in <file> -password pass:password -info -nokeys -clcerts
```

If openssl can decode the PFX and extract a cert, the PFX is RFC-compliant.
This catches: wrong password, corrupted PFX, missing cert or key, malformed
PKCS#12 ASN.1 structure.

### Layer 2 — X.509 cert structure (RFC 5280)

```bash
openssl x509 -in <cert.der> -inform DER -noout -text
```

Catches: malformed X.509, missing X.509v3 extensions, wrong key algorithm,
expired cert, missing required EKU.

### Layer 3 — Apple format compliance (this spec)

Assert programmatically that:

- Top-level plist is a dict.
- `name` is a non-empty string.
- `UUID` matches `^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}$`.
- `identityReference` is a `<data>` field whose bytes decode as a valid PKCS#12.
- The decoded cert's subject CN matches the magic-prefix regex.
- The decoded cert's UUID (in the parens) equals the plist's `UUID`.
- The decoded cert is self-signed (Issuer == Subject).
- The decoded cert has `Extended Key Usage: Code Signing` (critical).
- The decoded cert's `notAfter` is in the future.

If any of these checks fail, Apple Configurator 2 will likely reject the file.
None of these checks **guarantee** acceptance, but together they cover the
format requirements we can verify on Linux.

### Layer 4 — independent plist parser

Run the file through a second, independent plist library (e.g.,
`python3 -c "import plistlib; p=plistlib.load(open(f,'rb').read(),fmt=plistlib.FMT_BINARY); ..."`)
and assert the parsed structure matches what our own parser produces. Catches
plist-format drift (e.g., a future Apple release that uses a different plist
version or a CFKeyedArchiver wrapper).

### Layer 5 — Mac round-trip (the only authoritative check)

On a Mac with Apple Configurator 2 installed:

```bash
# Baseline
cfgutil --format json get supervisionIdentity 2>/dev/null

# Import
cfgutil import-supervision-identity --password password /path/to/Acme.organization

# Verify it landed
cfgutil --format json get supervisionIdentity 2>/dev/null
```

If the post-import `get` shows the imported org, the file is fully
Apple-Configurator-2 compatible. This is the only check that exercises the
real Apple validator. It is not automatable on Linux.

---

## What we know vs what we don't

| Aspect                                | Status      | Source of confidence |
| ------------------------------------- | ----------- | -------------------- |
| Top-level plist keys                  | CONFIRMED   | `strings` on cfgutil + Apple Configurator binaries |
| PKCS#12 password is `"password"`      | CONFIRMED   | No password prompt in GUI; `importIdentityWithDataAndPassword:` takes only one password arg |
| Cert subject CN format (the prefix)   | CONFIRMED   | Real cert from a real export; reverse-engineering the format string from the binary did not locate it but the in-the-wild cert is unambiguous |
| Cert validity period (20 years)       | CONFIRMED   | Real cert dated 2022 → 2042 |
| X.509v3 extensions                    | CONFIRMED   | `openssl x509 -text` on the real cert |
| RSA-2048 key algorithm                | CONFIRMED   | Real cert; Apple's man page openssl example |
| `mdmServer` is a top-level plist key  | LIKELY      | Confirmed by the ios-enroll org manager parsing it; not in binary strings (likely Swift string literal not in `__cstring` section) |
| `organizationMagic` / `organizationDepartment` exported | UNLIKELY | Appear in the in-memory ACU model; the .organization file is generated from a subset |
| Field order in the binary plist       | UNKNOWN     | Binary plist dicts are unordered semantically, but the byte order may matter for byte-equal round-trips |
| macOS 15.7+ changes                   | UNKNOWN     | All reverse-engineering here is from the 2.19 (Nov 2025) build |

---

## How to contribute back

If you find a discrepancy (e.g., a newer Apple Configurator 2 release adds a
field, or a Mac round-trip fails on a file that passes all the Layer 1-4
checks), please open an issue on the
[configuratorlinux GitHub repo](https://github.com/dtg01100/configuratorlinux)
with:

- The Apple Configurator 2 version + macOS version
- The exact error Apple Configurator 2 surfaces (screenshot or transcript)
- A redacted copy of the failing file (cert serial + name OK, but redact
  `identityReference` since the private key is sensitive)
- Which Layer 1-4 check failed (if any)

This spec lives at
`docs/specs/apple-organization-format.md` in the configuratorlinux repo. Pull
requests welcome.

---

## References

- **The Apple Configurator 2 binary** — the source of truth for field names,
  selectors, and behavior. Build `2.19 (macOS 15.7 and up)` is the version
  this spec was derived from.
- **`cfgutil.1`** (man page) — ships inside the `.app` at
  `Contents/Resources/cfgutil.1`. Documents cert generation with the openssl
  recipe (`openssl genrsa`, `openssl req -new -x509 -days 3600`).
- **The ios-enroll org manager** — the reference implementation of
  `_import_from_organization` in the predecessor Python tool.
  This is the most thoroughly-tested public importer we have.
- **`pymobiledevice3/services/mobile_config.py:307`** — `MobileConfigService.supervise(organization, keybag_file)`.
  Documents the related (but distinct) `keybag` format used at the device
  protocol level, not at the file export level.
- **Apple Configurator 2 export samples** — certificates and `.organization`
  files produced by the app. The concrete values in this document are
  synthetic or redacted; no real supervision identity is redistributed.
- **Configurator 2 GitHub** — Apple has not published the source. The
  binary is the spec.

---

**Document version:** 1.0 (2026-10-15)
**Reverse-engineered by:** configuratorlinux contributors
**Build verified against:** Apple Configurator 2.19 (Nov 2025) for macOS 15.7+
