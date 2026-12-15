//! `SMAppService` registration of the helper's launchd daemon (macOS 13+).
//!
//! The daemon's plist ([`PLIST_NAME`]) must be in the calling app bundle's
//! `Contents/Library/LaunchDaemons/`; a process outside a bundle sees [`Status::NotFound`].
//! Registering asks the user for approval in System Settings › Login Items; until then the
//! status is [`Status::RequiresApproval`] and the helper does not run.

use objc2_foundation::NSString;
use objc2_service_management::{SMAppService, SMAppServiceStatus};

/// File name of the launchd plist in `Contents/Library/LaunchDaemons/`.
pub const PLIST_NAME: &str = "dev.hafen.helper.plist";

/// Registration state of the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    NotRegistered,
    Enabled,
    RequiresApproval,
    NotFound,
    Unknown(isize),
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRegistered => f.write_str("not registered"),
            Self::Enabled => f.write_str("enabled"),
            Self::RequiresApproval => {
                f.write_str("requires approval in System Settings › General › Login Items")
            }
            Self::NotFound => f.write_str("not found (not running from the app bundle)"),
            Self::Unknown(n) => write!(f, "unknown ({n})"),
        }
    }
}

fn service() -> objc2::rc::Retained<SMAppService> {
    // SAFETY: a plain class constructor taking an NSString.
    unsafe { SMAppService::daemonServiceWithPlistName(&NSString::from_str(PLIST_NAME)) }
}

/// The daemon's registration state. Read-only.
#[must_use]
pub fn status() -> Status {
    // SAFETY: reads a property of a live SMAppService.
    match unsafe { service().status() } {
        SMAppServiceStatus::NotRegistered => Status::NotRegistered,
        SMAppServiceStatus::Enabled => Status::Enabled,
        SMAppServiceStatus::RequiresApproval => Status::RequiresApproval,
        SMAppServiceStatus::NotFound => Status::NotFound,
        other => Status::Unknown(other.0),
    }
}

/// Registers the daemon (the user still has to approve it).
///
/// # Errors
///
/// The framework's error description.
pub fn register() -> Result<(), String> {
    // SAFETY: a method call on a live SMAppService.
    unsafe { service().registerAndReturnError() }.map_err(|e| e.localizedDescription().to_string())
}

/// Unregisters the daemon; launchd stops it.
///
/// # Errors
///
/// The framework's error description.
pub fn unregister() -> Result<(), String> {
    // SAFETY: a method call on a live SMAppService.
    unsafe { service().unregisterAndReturnError() }
        .map_err(|e| e.localizedDescription().to_string())
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::PLIST_NAME;

    /// A test binary is not in an app bundle: the plist is not found. Only reads state.
    #[test]
    fn outside_a_bundle_the_daemon_is_not_found() {
        assert_eq!(super::status(), super::Status::NotFound);
    }

    /// The shipped plist names the same Mach service the code uses and runs `serve`.
    #[test]
    fn the_launchd_plist_matches_the_code() {
        let path = format!("{}/launchd/{PLIST_NAME}", env!("CARGO_MANIFEST_DIR"));
        let read = |key: &str| {
            let output = Command::new("plutil")
                .args(["-extract", key, "raw", "-o", "-", &path])
                .output()
                .expect("plutil");
            assert!(output.status.success(), "{key}: {output:?}");
            String::from_utf8(output.stdout)
                .expect("utf-8")
                .trim()
                .to_owned()
        };
        assert_eq!(read("Label"), crate::SERVICE_NAME);
        assert_eq!(
            read(&format!(
                "MachServices.{}",
                crate::SERVICE_NAME.replace('.', "\\.")
            )),
            "true"
        );
        assert_eq!(read("ProgramArguments.1"), "serve");
        assert_eq!(read("BundleProgram"), "Contents/MacOS/hafen-helper");
        assert_eq!(format!("{}.plist", crate::SERVICE_NAME), PLIST_NAME);
    }
}
