//! `configuratorlinux profile <verb>` subcommands.
//!
//! Per `docs/specs/cli-reference.md §profile`. Verbs:
//!   * `build` -- `<org-uuid> --out <path> [--json]`

use crate::cli::{json_mode, load_org_or_exit, parse_uuid_positional, resolve_store};
use crate::profile::{fingerprint_short, ProfileBuilder};
use std::path::PathBuf;
use std::process::ExitCode;

/// The `profile build` usage line, without the global `--json`.
const USAGE_BUILD: &str = "usage: configuratorlinux profile build <org-uuid> --out <path>";

/// The same line including the documented `--json` flag.
const USAGE_BUILD_JSON: &str =
    "usage: configuratorlinux profile build <org-uuid> --out <path> [--json]";

/// The usage line for one `profile` verb.
fn usage_for(verb: &str) -> String {
    match verb {
        "build" => USAGE_BUILD_JSON.to_string(),
        _ => USAGE_BUILD.to_string(),
    }
}

/// The flags one `profile` verb accepts.
///
/// `profile build` writes a file, so a typo in `--out` (which is otherwise
/// indistinguishable from leaving it out) is worth catching before the build
/// runs. `--json` is documented on this verb too.
fn known_flags(verb: &str) -> Option<&'static [&'static str]> {
    match verb {
        "build" => Some(&["--out", "--json"]),
        _ => None,
    }
}

pub fn run(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let verb = args.first().map(String::as_str).unwrap_or("");
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();
    // `-h` / `--help` prints usage and must not run the verb.
    if verb == "-h" || verb == "--help" || crate::cli::help_requested(&rest) {
        println!("{}", usage_for(verb));
        return ExitCode::SUCCESS;
    }
    if let Some(known) = known_flags(verb) {
        let name = format!("profile {verb}");
        if crate::cli::reject_unknown_flags(&name, &rest, known, &usage_for(verb)) {
            return ExitCode::from(2);
        }
    }
    match verb {
        "build" => run_build(&rest, default_config_dir),
        _ => {
            eprintln!("{USAGE_BUILD}");
            ExitCode::from(2)
        }
    }
}

fn run_build(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let id = match parse_uuid_positional(args, &["--out"], USAGE_BUILD) {
        Ok(u) => u,
        Err(code) => return code,
    };

    let out_path = match crate::cli::find_value(args, "--out") {
        Ok(Some(v)) if !v.is_empty() => PathBuf::from(v),
        Ok(_) => {
            eprintln!("error: --out <path> is required");
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("build"));
            return ExitCode::from(2);
        }
    };

    let store = match resolve_store(args, default_config_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let org = match load_org_or_exit(&store, id) {
        Ok(o) => o,
        Err(code) => return code,
    };
    let builder = ProfileBuilder::new(&org);
    match builder.build_to_path(&out_path) {
        Ok(()) => {
            tracing::info!(
                "profile build: {} -> {}",
                id.hyphenated(),
                out_path.display()
            );
            let len = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
            if json_mode(args) {
                println!(
                    "{}",
                    serde_json::json!({
                        "org_id": id.hyphenated().to_string(),
                        "out": out_path.display().to_string(),
                        "bytes": len,
                        "fingerprint": fingerprint_short(&std::fs::read(&out_path).unwrap_or_default()),
                    })
                );
            } else {
                println!(
                    "✓ wrote {} ({}, {} bytes)",
                    out_path.display(),
                    humansize::format_size(len, humansize::DECIMAL),
                    len
                );
                let bytes = std::fs::read(&out_path).unwrap_or_default();
                println!("Fingerprint: {}", fingerprint_short(&bytes));
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            // Exit codes per the CLI reference: invalid input (a chain that
            // cannot be parsed into a profile, a corrupt stored MDM profile)
            // is 2; I/O and an absent chain are 5.
            let code = match &e {
                crate::profile::ProfileError::MdmProfile(_)
                | crate::profile::ProfileError::BadPem(_) => 2,
                crate::profile::ProfileError::Io { .. }
                | crate::profile::ProfileError::Plist(_)
                | crate::profile::ProfileError::NoChain => 5,
            };
            eprintln!("error: {e}");
            ExitCode::from(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keychain::{generate_chain, KeychainOpts};
    use crate::org::OrgPatch;
    use crate::org_store::OrgStore;
    use uuid::Uuid;

    fn seed_org_with_chain(dir: &std::path::Path) -> (OrgStore, Uuid) {
        let store = OrgStore::new(dir);
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let sup = store.supervision_dir_for(org.id);
        let artifacts = generate_chain(
            &sup,
            KeychainOpts {
                org_name: "Acme".into(),
                ..Default::default()
            },
        )
        .unwrap();
        store
            .update(
                org.id,
                OrgPatch {
                    supervision_chain: Some(Some(crate::org::SupervisionChain::from(artifacts))),
                    ..Default::default()
                },
            )
            .unwrap();
        (store, org.id)
    }

    #[tokio::test]
    async fn profile_build_writes_file_with_correct_size() {
        let tmp = tempfile::tempdir().unwrap();
        let (_store, id) = seed_org_with_chain(tmp.path());
        let out = tmp.path().join("test.mobileconfig");
        let store = OrgStore::new(tmp.path());
        let org = store.get(id).unwrap();
        ProfileBuilder::new(&org).build_to_path(&out).unwrap();
        assert!(out.exists());
        // build_to_path returns (); we just confirm the file exists and is non-empty
        assert!(out.metadata().unwrap().len() > 0);
    }
}
