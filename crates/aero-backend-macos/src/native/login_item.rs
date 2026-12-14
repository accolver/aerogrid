#![allow(unsafe_code)]

//! macOS `SMAppService` (`start-at-login`) login-item manager (`TDD.md §7.3.4`, `H4`).
//!
//! Hard invariants enforced here:
//! - Executes strictly off-Brain and off-Main on a dedicated serial `Utility` GCD queue
//!   (`io.aerospace-rs.login-item`).
//! - Checks bundle state (`NSBundle::mainBundle()`) before calling `SMAppService`:
//!   - Unbundled binaries (`cargo run`, bare Homebrew binary): `enabled == false` returns `Ok(false)`;
//!     `enabled == true` returns an actionable `PlatformError::OsError`.
//!   - Bundled `.app` outside `/Applications` and `~/Applications`: logs a warning.
//! - Status-diff idempotent (`SMAppService::status()`): skips redundant `register`/`unregister`
//!   calls and NEVER loops on `SMAppServiceStatus::RequiresApproval`.

use aero_platform::PlatformError;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2_foundation::NSBundle;
use objc2_service_management::{SMAppService, SMAppServiceStatus};

/// Dedicated serial `SMAppService` login-item manager (`TDD.md §7.3.4`, `H4`).
pub(crate) struct LoginItemManager {
    queue: DispatchRetained<DispatchQueue>,
}

impl std::fmt::Debug for LoginItemManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginItemManager").finish_non_exhaustive()
    }
}

impl LoginItemManager {
    #[must_use]
    pub(crate) fn new() -> Self {
        let attr =
            DispatchQueueAttr::with_qos_class(DispatchQueueAttr::SERIAL, DispatchQoS::Utility, 0);
        let queue = DispatchQueue::new("io.aerospace-rs.login-item", Some(&*attr));
        Self { queue }
    }

    /// Reconciles `start-at-login` off-Brain and off-Main (`H4`).
    pub(crate) fn set_enabled_async(
        &self,
        enabled: bool,
        on_done: Box<dyn FnOnce(Result<bool, PlatformError>) + Send>,
    ) {
        self.queue.exec_async(move || {
            on_done(set_login_item_sync(enabled));
        });
    }
}

fn inspect_main_app_bundle() -> Option<(String, String)> {
    let bundle = NSBundle::mainBundle();
    let path = bundle.bundlePath().to_string();
    if !std::path::Path::new(&path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    {
        return None;
    }
    let id = bundle.bundleIdentifier()?.to_string();
    if id.is_empty() {
        return None;
    }
    Some((id, path))
}

fn is_standard_applications_path(bundle_path: &str) -> bool {
    if bundle_path.starts_with("/Applications/") {
        return true;
    }
    if let Ok(home) = std::env::var("HOME") {
        let user_apps = format!("{}/Applications/", home.trim_end_matches('/'));
        if bundle_path.starts_with(&user_apps) {
            return true;
        }
    }
    false
}

/// Synchronously reconciles `SMAppService::mainAppService()` against `enabled` (`H4`).
pub(crate) fn set_login_item_sync(enabled: bool) -> Result<bool, PlatformError> {
    let Some((_bundle_id, bundle_path)) = inspect_main_app_bundle() else {
        if !enabled {
            return Ok(false);
        }
        return Err(PlatformError::OsError(
            "start-at-login requires running AeroGrid from an installed signed AeroSpaceRS.app bundle"
                .to_owned(),
        ));
    };

    if enabled && !is_standard_applications_path(&bundle_path) {
        eprintln!(
            "WARN: start-at-login bundle '{bundle_path}' is outside /Applications or ~/Applications; macOS Login Items approval may fail if moved or on a transient volume"
        );
    }

    // SAFETY: `SMAppService::mainAppService()` and its status/register/unregister methods are
    // thread-safe Foundation/ServiceManagement calls targeting the current signed `.app` bundle.
    unsafe {
        let service = SMAppService::mainAppService();
        let status = service.status();
        if enabled {
            if status == SMAppServiceStatus::Enabled {
                return Ok(true);
            }
            if status == SMAppServiceStatus::RequiresApproval {
                return Err(PlatformError::OsError(
                    "AeroGrid Login Item requires approval in System Settings -> General -> Login Items"
                        .to_owned(),
                ));
            }
            match service.registerAndReturnError() {
                Ok(()) => {
                    if service.status() == SMAppServiceStatus::RequiresApproval {
                        Err(PlatformError::OsError(
                            "AeroGrid Login Item registered but awaits user approval in System Settings -> General -> Login Items"
                                .to_owned(),
                        ))
                    } else {
                        Ok(true)
                    }
                }
                Err(err) => {
                    let post_status = service.status();
                    if post_status == SMAppServiceStatus::RequiresApproval {
                        Err(PlatformError::OsError(
                            "AeroGrid Login Item registered but awaits user approval in System Settings -> General -> Login Items"
                                .to_owned(),
                        ))
                    } else {
                        Err(PlatformError::OsError(format!(
                            "SMAppService register failed: {}",
                            err.localizedDescription()
                        )))
                    }
                }
            }
        } else {
            if status == SMAppServiceStatus::NotRegistered || status == SMAppServiceStatus::NotFound
            {
                return Ok(false);
            }
            match service.unregisterAndReturnError() {
                Ok(()) => Ok(false),
                Err(err) => Err(PlatformError::OsError(format!(
                    "SMAppService unregister failed: {}",
                    err.localizedDescription()
                ))),
            }
        }
    }
}
