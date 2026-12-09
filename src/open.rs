//! "Open this file with the user's default application".
//!
//! An earlier revision shelled out: `xdg-open` on Linux, `open` on
//! macOS, `start` on Windows. Spawning a helper to launch another
//! helper is both fragile (the helper may not be installed) and
//! pointless (the OS is right there). This module asks the OS
//! directly:
//!
//! * **Linux** — the XDG Desktop Portal
//!   (`org.freedesktop.portal.OpenURI`) over the session bus, via
//!   `ashpd`. This is the same call a Flatpak app makes, and the
//!   portal hands the file to the user's default handler.
//! * **Windows** — `ShellExecuteW`, the platform's "open" verb.
//!
//! Both are pure Rust: nothing is spawned by us.

use std::path::Path;

/// Hand `path` to the desktop's default handler.
///
/// Works for both files and directories. Returns an error if the
/// platform has no way to do it, if the desktop portal isn't
/// running, or if no application is registered for the file type.
///
/// Security: this is the GUI's "open" / "reveal" action. On Linux the
/// portal takes an fd, so the handler gets exactly the file we opened.
/// On Windows `ShellExecuteW` resolves the path itself — an operator
/// who swapped the profile file for an `.exe`/`.bat` would execute
/// it. Callers must therefore only pass paths the app itself wrote
/// (built `.mobileconfig` profiles and their directory); the profiles
/// screen does exactly that. Do not wire this to arbitrary
/// user-picked paths without an extension check.
pub async fn open_path(path: &Path) -> Result<(), String> {
    platform::open(path).await
}

#[cfg(target_os = "linux")]
mod platform {
    use super::Path;
    use ashpd::desktop::open_uri::{OpenDirectoryRequest, OpenFileRequest};

    pub(super) async fn open(path: &Path) -> Result<(), String> {
        // The portal takes an open file descriptor, not a path — it
        // hands the fd to the target application, which is what makes
        // the "open" survive a rename and keeps the portal from
        // having to resolve the path itself.
        let file =
            std::fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;

        if path.is_dir() {
            OpenDirectoryRequest::default()
                .send(&file)
                .await
                .map_err(|e| format!("desktop portal: {e}"))?;
        } else {
            OpenFileRequest::default()
                // `ask: false` — use the registered default handler
                // rather than putting a chooser in front of the user.
                .ask(false)
                .send_file(&file)
                .await
                .map_err(|e| format!("desktop portal: {e}"))?;
        }
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::Path;
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    // `ShellExecuteW` is the Win32 "open with the default handler" call and
    // has no safe wrapper. The crate denies unsafe code everywhere else; this
    // is the single scoped exception (see `main.rs`).
    #[allow(unsafe_code)]
    pub(super) async fn open(path: &Path) -> Result<(), String> {
        // `ShellExecuteW` wants NUL-terminated UTF-16.
        let wide = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>();
        // SAFETY: `wide` is NUL-terminated and outlives the call.
        // `ShellExecuteW` copies its arguments, so no aliasing
        // outlives the borrow.
        let result = unsafe {
            ShellExecuteW(
                None,
                PCWSTR::null(),
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecuteW returns a value <= 32 on failure.
        if result.0 as isize <= 32 {
            return Err(format!("ShellExecuteW failed for {}", path.display()));
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::Path;

    pub(super) async fn open(path: &Path) -> Result<(), String> {
        // macOS is not a release target for this project (see the
        // README: Linux is supported, Windows is best-effort), and the
        // AppKit route to
        // `NSWorkspace` wants the main thread, which the GUI's
        // background task doesn't have. Rather than reach for
        // `/usr/bin/open` — the very thing this module exists to stop
        // doing — say so plainly.
        Err(format!(
            "opening {} is not supported on macOS in this build",
            path.display()
        ))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    use super::Path;

    pub(super) async fn open(path: &Path) -> Result<(), String> {
        Err(format!(
            "opening {} is not implemented on this platform",
            path.display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_file_is_an_error_not_a_panic() {
        let res = open_path(Path::new("/nonexistent/configuratorlinux-test-file")).await;
        assert!(res.is_err());
    }
}
