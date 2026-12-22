//! CLI subcommands grouped by domain.
//!
//! Per `docs/specs/cli-reference.md`. Each subcommand's module owns its
//! flag parsing, its text/JSON rendering, and its exit-code mapping. The
//! `run` functions are called from `main.rs`'s top-level dispatch.

pub mod config;
pub mod enroll;
pub mod org;
pub mod profile;

use std::path::PathBuf;

/// Parse `--config-dir <path>` from a positional slice.
///
/// Both `--config-dir <path>` and `--config-dir=<path>` work. `Ok(None)` means
/// the flag is absent (the caller falls back to the platform default); a flag
/// that is present without a value, or with a flag-like/empty one, is a usage
/// error — silently falling back to the real config dir would write to the
/// wrong store.
pub fn parse_config_dir(args: &[String]) -> Result<Option<PathBuf>, String> {
    let Some(value) = find_value(args, "--config-dir")? else {
        return Ok(None);
    };
    if value.is_empty() {
        return Err("--config-dir requires a non-empty path".to_string());
    }
    Ok(Some(PathBuf::from(value)))
}

/// Resolve the org store for a verb: `--config-dir` flag, then the
/// caller-supplied default (the GUI/test harness), then the XDG
/// platform dir. One implementation for every verb — the four copies
/// that lived in `config`/`enroll`/`org`/`profile` drifted in their
/// error wrapping, and the precedence is exactly the kind of thing
/// that must not vary by verb.
pub fn resolve_store(
    args: &[String],
    default: Option<PathBuf>,
) -> Result<crate::org_store::OrgStore, String> {
    if let Some(dir) = parse_config_dir(args)?.or(default) {
        return Ok(crate::org_store::OrgStore::new(&dir));
    }
    // Fall back to the XDG-resolved config dir so the documented
    // invocations work without `--config-dir`.
    let dir = crate::org_store::OrgStore::from_xdg()
        .map_err(|e| format!("no config dir (pass --config-dir): {e}"))?
        .config_dir()
        .to_path_buf();
    Ok(crate::org_store::OrgStore::new(&dir))
}

/// Parse a required UUID positional argument.
///
/// Prints the verb's usage line when the positional is missing and
/// `error: bad UUID …` when it does not parse; both are exit 2
/// (user input). `value_flags` names flags whose space-form values
/// must be skipped while scanning for the positional.
pub fn parse_uuid_positional(
    args: &[String],
    value_flags: &[&str],
    usage: &str,
) -> Result<uuid::Uuid, std::process::ExitCode> {
    let Some(raw) = first_positional(args, value_flags) else {
        eprintln!("{usage}");
        return Err(std::process::ExitCode::from(2));
    };
    uuid::Uuid::parse_str(&raw).map_err(|error| {
        eprintln!("error: bad UUID {raw:?}: {error}");
        std::process::ExitCode::from(2)
    })
}

/// Parse an optional UUID flag (`--org <uuid>` / `--org=<uuid>`).
///
/// `Ok(None)` when the flag is absent. A malformed value is an error
/// naming the flag — the enroll verbs required an org id from a flag
/// rather than a positional, so this shapes as `Result`, not exit-code
/// printing, matching its callers.
pub fn parse_uuid_flag(args: &[String], flag: &str) -> Result<Option<uuid::Uuid>, String> {
    let Some(raw) = find_value(args, flag)? else {
        return Ok(None);
    };
    uuid::Uuid::parse_str(&raw)
        .map(Some)
        .map_err(|e| format!("invalid {flag} {raw:?}: {e}"))
}

/// Map a store load error to the CLI exit-code matrix: a missing or
/// malformed org JSON is a request error (2), a broken chain or I/O
/// failure is an environment/state error (5).
pub fn org_load_exit_code(e: &crate::org::OrgError) -> u8 {
    use crate::org::OrgError;
    match e {
        OrgError::Serde(_)
        | OrgError::EmptyName
        | OrgError::InvalidMdmUrlScheme(_)
        | OrgError::NonUuidV4(_)
        | OrgError::OverwriteRefused(_)
        | OrgError::InvalidMdmProfile(_)
        | OrgError::InvalidWifi(_)
        | OrgError::Invalid(_) => 2,
        OrgError::SourceNotFound(_)
        | OrgError::FingerprintMismatch { .. }
        | OrgError::CertFileUnreadable { .. }
        | OrgError::InvalidPem { .. }
        | OrgError::Io(_) => 5,
    }
}

/// Load an org from `store`, printing `error: …` and exiting with the
/// matrix code for the error (see [`org_load_exit_code`]) on failure.
/// The `store.get(id)` + match boilerplate repeated at every verb entry
/// point; callers keep their own exit-code mapping for errors that are
/// not a store load.
pub fn load_org_or_exit(
    store: &crate::org_store::OrgStore,
    id: uuid::Uuid,
) -> Result<crate::org::Org, std::process::ExitCode> {
    store.get(id).map_err(|e| {
        eprintln!("error: {e}");
        std::process::ExitCode::from(org_load_exit_code(&e))
    })
}

/// Check for the `--json` global flag.
pub fn json_mode(args: &[String]) -> bool {
    args.iter().any(|a| a == "--json")
}

/// True when the operator asked for help for this subcommand (`-h` /
/// `--help` as a standalone argument).
///
/// Checked *before* dispatch, because there is no clap parser to do it: with
/// no gate, `device list --help` ran the enumeration and `org create --help`
/// would go on to create an org. Both printed nothing resembling usage.
pub fn help_requested(args: &[String]) -> bool {
    args.iter().any(|a| a == "-h" || a == "--help")
}

/// Flags every verb accepts, on top of the verb's own table: the global
/// flags from `docs/specs/cli-reference.md §Conventions`.
///
/// `main` consumes these before the subcommand, but the verb parsers read
/// `--config-dir` / `--json` themselves, so both positions are documented as
/// working. The typo check below must not reject a legitimate global — that
/// would be a worse bug than the one it fixes.
pub const GLOBAL_FLAGS: &[&str] = &[
    "--config-dir",
    "--json",
    "--no-color",
    "-v",
    "--verbose",
    "-h",
    "--help",
    "-V",
    "--version",
];

/// The first flag-shaped token in `args` that `known` does not list.
///
/// Every token beginning with `-` is treated as a flag, including one in a
/// value position (`--name --bogus`): passing a flag where a value belongs is
/// itself the error, so naming it is right either way. `--flag=value` is
/// reduced to `--flag` so the tables list each flag once.
///
/// A parameter-free function rather than a `clap` parser because the verbs
/// predate any parser and their positional handling (`first_positional`,
/// `--from-ios-enroll`'s optional value) does not map onto clap's model
/// without changing behaviour the tests pin.
pub fn unknown_flag(args: &[String], known: &[&str]) -> Option<String> {
    for a in args {
        if !a.starts_with('-') || a == "-" {
            continue;
        }
        let name = a.split('=').next().unwrap_or(a);
        if !known.contains(&name) && !GLOBAL_FLAGS.contains(&name) {
            return Some(name.to_string());
        }
    }
    None
}

/// Report an unknown flag before the verb runs, which is what keeps a typo
/// from having a side effect: `org list --bogus` exited 0 having ignored the
/// flag, and `org create --name Acme --mdm-url … --adress "1 Main St"`
/// created the org with the address silently dropped.
///
/// Prints the error and the verb's usage line, then returns `true` — the
/// caller owns the exit (2, user input error) because the two dispatch styles
/// in this CLI differ: the `org`/`enroll`/`profile`/`config` verbs return an
/// `ExitCode`, while `device::run_cli` exits the process directly.
pub fn reject_unknown_flags(verb: &str, args: &[String], known: &[&str], usage: &str) -> bool {
    let Some(flag) = unknown_flag(args, known) else {
        return false;
    };
    eprintln!("error: unknown flag {flag} for {verb}");
    eprintln!("{usage}");
    true
}

/// The name of a flag token: `--flag=value` is reduced to `--flag`;
/// positionals and bare flags are returned unchanged.
pub fn flag_name(token: &str) -> &str {
    if token.starts_with('-') {
        token.split_once('=').map_or(token, |(name, _)| name)
    } else {
        token
    }
}

/// Read the value of `flag` for a token the caller has already matched.
///
/// Supports both `--flag value` and `--flag=value`. A space-form value that
/// begins with `-` is rejected: it is almost always the next flag, and
/// silently storing it is how `org create --address --phone 555` kept
/// `"--phone"` and dropped `555`. Such values can still be passed as
/// `--flag=-value`.
pub fn take_value<'a, I>(token: &str, flag: &str, iter: &mut I) -> Result<String, String>
where
    I: Iterator<Item = &'a String>,
{
    if let Some(value) = token
        .strip_prefix(flag)
        .and_then(|rest| rest.strip_prefix('='))
    {
        return Ok(value.to_string());
    }
    match iter.next() {
        None => Err(format!("{flag} requires a value")),
        Some(value) if value.starts_with('-') => Err(format!(
            "{flag} expects a value, got {value:?} (use {flag}=<value> when the value begins with '-')"
        )),
        Some(value) => Ok(value.clone()),
    }
}

/// The value of `flag` anywhere in `args`, or `None` when it is absent.
///
/// Both spellings work, and a flag that is present without a value is an
/// error rather than an absent flag (`--name` at the end of the line must not
/// silently mean "leave the name alone").
pub fn find_value(args: &[String], flag: &str) -> Result<Option<String>, String> {
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if flag_name(a) == flag {
            return take_value(a, flag, &mut iter).map(Some);
        }
    }
    Ok(None)
}

/// Collect every value of a repeatable flag (`--filter a --filter b`).
/// Both spellings work; a dangling flag is an error, like [`find_value`].
pub fn find_values(args: &[String], flag: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if flag_name(a) == flag {
            out.push(take_value(a, flag, &mut iter)?);
        }
    }
    Ok(out)
}

/// Pull the first positional argument out of a slice, skipping flags.
///
/// Every token beginning with `-` is a flag; when it is one of `value_flags`
/// in space form, its value is skipped too. `--flag=value` is
/// self-contained. This is what lets the positional appear before or after
/// flags: `org delete -v <uuid>` and `device info --json <udid>` both find
/// the argument, where a naive "first token" scan returned `-v` / `--json`.
pub fn first_positional(args: &[String], value_flags: &[&str]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if !a.starts_with('-') {
            return Some(a.clone());
        }
        let name = flag_name(a);
        if name != a {
            // `--flag=value`: the value is in the same token.
            continue;
        }
        // `--config-dir` takes a value in every verb (it is a global flag the
        // verb parsers also read), so its value must never be mistaken for
        // the positional, whatever the caller listed.
        if value_flags.contains(&name) || name == "--config-dir" {
            iter.next();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_typo_is_an_unknown_flag() {
        assert_eq!(
            unknown_flag(
                &args(&["--name", "Acme", "--adress", "1 Main"]),
                &["--name", "--address"]
            ),
            Some("--adress".to_string())
        );
    }

    #[test]
    fn the_flag_value_form_is_recognised() {
        // `--org=<uuid>` is parsed by the verbs, so the check must reduce it
        // to `--org` rather than report the whole token.
        assert_eq!(unknown_flag(&args(&["--org=7f3a1e62"]), &["--org"]), None);
        assert_eq!(
            unknown_flag(&args(&["--rog=7f3a1e62"]), &["--org"]),
            Some("--rog".to_string())
        );
    }

    #[test]
    fn global_flags_are_never_typos() {
        // `main` consumes these before the subcommand, but the verbs parse
        // `--config-dir` / `--json` themselves, so both positions work. A
        // verb-level check that rejected them would be a regression.
        for f in GLOBAL_FLAGS {
            assert_eq!(
                unknown_flag(&args(&[f]), &[]),
                None,
                "{f} must be accepted by every verb"
            );
        }
    }

    #[test]
    fn positionals_and_the_bare_dash_are_not_flags() {
        assert_eq!(
            unknown_flag(&args(&["7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f", "-"]), &[]),
            None
        );
    }

    #[test]
    fn a_flag_where_a_value_belongs_is_reported() {
        // `--name --mdm-url` leaves `--name` valueless: naming the token that
        // took its place is more useful than silently creating nothing.
        assert_eq!(
            unknown_flag(&args(&["--name", "--bogus"]), &["--name"]),
            Some("--bogus".to_string())
        );
    }

    #[test]
    fn the_first_unknown_flag_is_the_one_reported() {
        assert_eq!(
            unknown_flag(&args(&["--one", "--two"]), &[]),
            Some("--one".to_string())
        );
    }

    #[test]
    fn take_value_reads_both_spellings() {
        let a = args(&["--name", "Acme"]);
        let mut iter = a.iter();
        let token = iter.next().unwrap();
        assert_eq!(take_value(token, "--name", &mut iter), Ok("Acme".into()));

        let a = args(&["--name=Acme"]);
        let mut iter = a.iter();
        let token = iter.next().unwrap();
        assert_eq!(take_value(token, "--name", &mut iter), Ok("Acme".into()));
    }

    /// `org create --address --phone 555` stored "--phone" and dropped 555.
    /// A space-form value that looks like a flag is an error that names the
    /// `=` escape hatch; `--flag=value` still carries such a value.
    #[test]
    fn take_value_rejects_a_flag_as_a_space_form_value() {
        let a = args(&["--address", "--phone"]);
        let mut iter = a.iter();
        let token = iter.next().unwrap();
        let err = take_value(token, "--address", &mut iter).unwrap_err();
        assert!(
            err.contains("--address") && err.contains("--phone"),
            "{err}"
        );
        assert!(err.contains("--address=<value>"), "{err}");

        let a = args(&["--address=--phone"]);
        let mut iter = a.iter();
        let token = iter.next().unwrap();
        assert_eq!(
            take_value(token, "--address", &mut iter),
            Ok("--phone".into())
        );
    }

    #[test]
    fn take_value_rejects_a_dangling_flag() {
        let a = args(&["--name"]);
        let mut iter = a.iter();
        let token = iter.next().unwrap();
        let err = take_value(token, "--name", &mut iter).unwrap_err();
        assert!(err.contains("--name"), "{err}");
    }

    #[test]
    fn find_value_finds_both_spellings_and_reports_dangling() {
        assert_eq!(
            find_value(&args(&["--out", "/tmp/x"]), "--out"),
            Ok(Some("/tmp/x".into()))
        );
        assert_eq!(
            find_value(&args(&["--out=/tmp/x"]), "--out"),
            Ok(Some("/tmp/x".into()))
        );
        assert_eq!(find_value(&args(&["--json"]), "--out"), Ok(None));
        assert!(find_value(&args(&["--out"]), "--out").is_err());
    }

    #[test]
    fn first_positional_skips_flags_and_their_values() {
        let uuid = "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f";
        // Value flag in space form before the positional.
        assert_eq!(
            first_positional(&args(&["--to", "/tmp/x", uuid]), &["--to"]),
            Some(uuid.into())
        );
        // Self-contained form.
        assert_eq!(
            first_positional(&args(&["--to=/tmp/x", uuid]), &["--to"]),
            Some(uuid.into())
        );
        // Single-dash flags must not become the positional.
        assert_eq!(
            first_positional(&args(&["-v", "--json", uuid]), &[]),
            Some(uuid.into())
        );
        assert_eq!(first_positional(&args(&["--json"]), &[]), None);
    }

    /// `--config-dir` takes a value in every verb, so it must never be
    /// mistaken for the positional — even when the caller's `value_flags`
    /// list does not mention it.
    #[test]
    fn first_positional_always_skips_config_dir() {
        let uuid = "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f";
        assert_eq!(
            first_positional(&args(&["--config-dir", "/tmp/cfg", uuid]), &[]),
            Some(uuid.into())
        );
        assert_eq!(
            first_positional(&args(&["--config-dir=/tmp/cfg", uuid]), &[]),
            Some(uuid.into())
        );
        // A dangling `--config-dir` has no value to skip; it must not become
        // the positional either.
        assert_eq!(first_positional(&args(&["--config-dir"]), &[]), None);
    }

    #[test]
    fn parse_config_dir_reads_both_spellings_and_rejects_a_dangling_flag() {
        assert_eq!(
            parse_config_dir(&args(&["--json", "--config-dir", "/tmp/cfg"])),
            Ok(Some(std::path::PathBuf::from("/tmp/cfg")))
        );
        assert_eq!(
            parse_config_dir(&args(&["--config-dir=/tmp/cfg"])),
            Ok(Some(std::path::PathBuf::from("/tmp/cfg")))
        );
        assert_eq!(parse_config_dir(&args(&["--json"])), Ok(None));
        assert!(parse_config_dir(&args(&["--config-dir"])).is_err());
        assert!(parse_config_dir(&args(&["--config-dir", "--json"])).is_err());
        assert!(parse_config_dir(&args(&["--config-dir="])).is_err());
    }
}
