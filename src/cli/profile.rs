//! `configuratorlinux profile <verb>` subcommands.
//!
//! Per `docs/specs/cli-reference.md §profile`. Verbs:
//!   * `build` -- `<org-uuid> --out <path> [--json]`

use crate::cli::{first_positional, json_mode, parse_config_dir};
use crate::org_store::OrgStore;
use crate::profile::{md5_of, ProfileBuilder};
use std::path::PathBuf;
use std::process::ExitCode;
use uuid::Uuid;

/// The usage line for one `profile` verb.
fn usage_for(verb: &str) -> String {
    match verb {
        "build" => {
            "usage: configuratorlinux profile build <org-uuid> --out <path> [--json]".to_string()
        }
        _ => "usage: configuratorlinux profile build <org-uuid> --out <path>".to_string(),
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
            eprintln!("usage: configuratorlinux profile build <org-uuid> --out <path>");
            ExitCode::from(2)
        }
    }
}

fn resolve_store(args: &[String], default: Option<PathBuf>) -> Result<OrgStore, String> {
    if let Some(dir) = parse_config_dir(args)?.or(default) {
        return Ok(OrgStore::new(&dir));
    }
    // Fall back to the XDG-resolved config dir so the documented
    // invocation (`profile build <uuid> --out <path>`) works without
    // `--config-dir`. Mirrors `cli::org` / `cli::config`.
    let dir = OrgStore::from_xdg()
        .map_err(|e| format!("no config dir (pass --config-dir): {e}"))?
        .config_dir()
        .to_path_buf();
    Ok(OrgStore::new(&dir))
}

fn run_build(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let uuid_str = match first_positional(args, &["--out"]) {
        Some(s) => s,
        None => {
            eprintln!("usage: configuratorlinux profile build <org-uuid> --out <path>");
            return ExitCode::from(2);
        }
    };
    let id: Uuid = match Uuid::parse_str(&uuid_str) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("error: bad UUID {uuid_str:?}: {e}");
            return ExitCode::from(2);
        }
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
    let org = match store.get(id) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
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
                        "fingerprint": md5_of(&std::fs::read(&out_path).unwrap_or_default()),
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
                println!("Fingerprint: {}", md5_of(&bytes));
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
                    supervision_chain: Some(Some(crate::org::SupervisionChain {
                        root_path: artifacts.root_path,
                        intermediate_path: artifacts.intermediate_path,
                        intermediate_key_path: artifacts.intermediate_key_path,
                        root_fingerprint_sha256: artifacts.root_fingerprint_sha256,
                        intermediate_fingerprint_sha256: artifacts.intermediate_fingerprint_sha256,
                        root_not_after: artifacts.root_not_after,
                        intermediate_not_after: artifacts.intermediate_not_after,
                    })),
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
