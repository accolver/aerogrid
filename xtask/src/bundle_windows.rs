//! Windows `.msi` installer (per-user & per-machine `UIAccess`), Authenticode signing,
//! and `--portable-zip` staging (`cargo xtask bundle-windows`).
//!
//! Pipeline order:
//! 1. Audit the selected Win32 assembly manifest (`PerMonitorV2` always; `uiAccess="true"` ONLY
//!    for `--ui-access`, `uiAccess="false"` otherwise) and `WiX` source (`perUser` vs `perMachine`
//!    in `ProgramFiles64Folder` + `EmbedCab="yes"`).
//! 2. Build `aerogrid-daemon` (with `--features ui_access` when `--ui-access` is set) and
//!    `aerogrid` (unless `--skip-build`, `--msi-only`, or `--dry-run`).
//! 3. Generate a 32x32 32bpp RGBA Windows `.ico` file (`aerogrid.ico`) in pure Rust.
//! 4. Stage `aerogrid-daemon.exe`, `aerogrid.exe`, `aerogrid.ico`, and the audited manifest into
//!    a clean staging directory under `<out_dir>`.
//! 5. If `--sign-thumbprint` or `--sign-pfx` is configured, Authenticode-sign the staged `.exe`
//!    binaries with `signtool.exe` (`/fd SHA256 /tr <timestamp_url> /td SHA256`).
//! 6. Either archive a clean `--portable-zip` (`AeroGrid-<ver>-x64-portable.zip`) OR invoke
//!    `wix.exe build` to create `AeroGrid-<ver>-x64.msi` / `AeroGrid-<ver>-x64-uiaccess.msi`
//!    (signing the final `.msi` when signing is configured).
//! 7. Write `<artifact>.sha256` using [`crate::sha256::sha256_file_hex`].

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::sha256::sha256_file_hex;
use crate::{load_cargo_metadata, run_cmd, run_cmd_capture};

/// Default RFC 3161 timestamp authority URL used by `signtool.exe`.
pub const DEFAULT_TIMESTAMP_URL: &str = "http://timestamp.digicert.com";

/// Environment variable providing the optional PFX password for `--sign-pfx`.
/// Never passed as a CLI flag and never printed to logs or error messages.
pub const SIGN_PFX_PASSWORD_ENV: &str = "AEROGRID_SIGN_PFX_PASSWORD";

const WIX_CANDIDATE_PATHS: &[&str] = &[
    r"C:\Program Files\WiX Toolset v7.0\bin\wix.exe",
    r"C:\Program Files\WiX Toolset v6.0\bin\wix.exe",
    r"C:\Program Files\WiX Toolset v5.0\bin\wix.exe",
    r"C:\Program Files (x86)\WiX Toolset v7.0\bin\wix.exe",
    r"C:\Program Files (x86)\WiX Toolset v6.0\bin\wix.exe",
    r"C:\Program Files (x86)\WiX Toolset v5.0\bin\wix.exe",
];

const WINDOWS_KITS_BIN_ROOTS: &[&str] = &[
    r"C:\Program Files (x86)\Windows Kits\10\bin",
    r"C:\Program Files\Windows Kits\10\bin",
];

/// Execution mode for `cargo xtask bundle-windows`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleWindowsMode {
    BuildAndPackage,
    SkipBuild,
    DryRun,
}

/// Authenticode certificate source for `signtool.exe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SigningMode {
    /// Windows certificate store SHA-1 thumbprint (`/sha1`).
    Thumbprint(String),
    /// PKCS#12 `.pfx` file (`/f`); password is read exclusively from `AEROGRID_SIGN_PFX_PASSWORD`.
    Pfx(PathBuf),
}

/// CLI options parsed from `cargo xtask bundle-windows [...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct BundleWindowsOptions {
    pub release: bool,
    pub mode: BundleWindowsMode,
    pub msi_only: bool,
    pub ui_access: bool,
    pub portable_zip: bool,
    pub allow_unsigned_dev: bool,
    pub signing: Option<SigningMode>,
    pub timestamp_url: String,
    pub out_dir: Option<PathBuf>,
    pub version: Option<String>,
}

impl Default for BundleWindowsOptions {
    fn default() -> Self {
        Self {
            release: false,
            mode: BundleWindowsMode::BuildAndPackage,
            msi_only: false,
            ui_access: false,
            portable_zip: false,
            allow_unsigned_dev: false,
            signing: None,
            timestamp_url: DEFAULT_TIMESTAMP_URL.to_owned(),
            out_dir: None,
            version: None,
        }
    }
}

/// Parses and validates CLI flags after `bundle-windows`.
pub fn parse_bundle_windows_args(args: &[String]) -> Result<BundleWindowsOptions, String> {
    let mut opts = BundleWindowsOptions::default();
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--release" => opts.release = true,
            "--skip-build" => {
                if opts.mode != BundleWindowsMode::DryRun {
                    opts.mode = BundleWindowsMode::SkipBuild;
                }
            }
            "--msi-only" => {
                opts.msi_only = true;
                if opts.mode != BundleWindowsMode::DryRun {
                    opts.mode = BundleWindowsMode::SkipBuild;
                }
            }
            "--dry-run" => opts.mode = BundleWindowsMode::DryRun,
            "--ui-access" => opts.ui_access = true,
            "--portable-zip" => opts.portable_zip = true,
            "--allow-unsigned-dev" => opts.allow_unsigned_dev = true,
            "--sign-thumbprint" => {
                idx += 1;
                let sha1 = args.get(idx).ok_or_else(|| {
                    "--sign-thumbprint requires a SHA-1 hex thumbprint".to_owned()
                })?;
                validate_thumbprint(sha1)?;
                if opts.signing.is_some() {
                    return Err(
                        "cannot specify both --sign-thumbprint and --sign-pfx (or repeat signing flags)"
                            .to_owned(),
                    );
                }
                opts.signing = Some(SigningMode::Thumbprint(sha1.clone()));
            }
            "--sign-pfx" => {
                idx += 1;
                let pfx = args
                    .get(idx)
                    .ok_or_else(|| "--sign-pfx requires a .pfx file path".to_owned())?;
                if pfx.is_empty() || pfx.starts_with('-') {
                    return Err(format!("invalid --sign-pfx value '{pfx}'"));
                }
                if opts.signing.is_some() {
                    return Err(
                        "cannot specify both --sign-thumbprint and --sign-pfx (or repeat signing flags)"
                            .to_owned(),
                    );
                }
                opts.signing = Some(SigningMode::Pfx(PathBuf::from(pfx)));
            }
            "--timestamp-url" => {
                idx += 1;
                let url = args
                    .get(idx)
                    .ok_or_else(|| "--timestamp-url requires an HTTP(S) URL".to_owned())?;
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err(format!(
                        "invalid --timestamp-url '{url}': expected http:// or https:// URL"
                    ));
                }
                opts.timestamp_url.clone_from(url);
            }
            "--out-dir" => {
                idx += 1;
                let dir = args
                    .get(idx)
                    .ok_or_else(|| "--out-dir requires a directory path".to_owned())?;
                if dir.is_empty() || dir.starts_with('-') {
                    return Err(format!("invalid --out-dir value '{dir}'"));
                }
                opts.out_dir = Some(PathBuf::from(dir));
            }
            "--version" => {
                idx += 1;
                let ver = args.get(idx).ok_or_else(|| {
                    "--version requires a version string (e.g. '0.3.1')".to_owned()
                })?;
                validate_msi_version(ver)?;
                opts.version = Some(ver.clone());
            }
            other => {
                return Err(format!("unknown bundle-windows argument '{other}'"));
            }
        }
        idx += 1;
    }

    validate_bundle_windows_options(&opts)?;
    Ok(opts)
}

fn validate_bundle_windows_options(opts: &BundleWindowsOptions) -> Result<(), String> {
    if opts.ui_access && opts.portable_zip {
        return Err(
            "--ui-access cannot be combined with --portable-zip: NEVER ship uiAccess=\"true\" inside Scoop/portable ZIPs (AGENTS.md §4)"
                .to_owned(),
        );
    }
    if opts.msi_only && opts.portable_zip {
        return Err("--msi-only cannot be combined with --portable-zip".to_owned());
    }
    if opts.ui_access && opts.signing.is_none() && !opts.allow_unsigned_dev {
        return Err(
            "--ui-access requires --sign-thumbprint <sha1> or --sign-pfx <path> (Windows refuses unsigned uiAccess=\"true\" binaries; pass --allow-unsigned-dev for local/CI packaging validation)"
                .to_owned(),
        );
    }
    Ok(())
}

fn validate_thumbprint(sha1: &str) -> Result<(), String> {
    if sha1.is_empty() || sha1.starts_with('-') || !sha1.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid --sign-thumbprint '{sha1}': expected ASCII hex SHA-1 thumbprint"
        ));
    }
    Ok(())
}

fn validate_msi_version(version: &str) -> Result<(), String> {
    let parts: Vec<&str> = version.split('.').collect();
    if !(2..=4).contains(&parts.len()) {
        return Err(format!(
            "invalid --version '{version}': expected dotted numeric version (e.g. '0.3.1')"
        ));
    }
    for part in parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "invalid --version '{version}': MSI version segments must be ASCII digits"
            ));
        }
    }
    Ok(())
}

/// Strips `<!-- ... -->` XML comments so manifest audits cannot be fooled by commented tags.
fn strip_xml_comments(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 4..];
        if let Some(end) = after_open.find("-->") {
            rest = &after_open[end + 3..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

/// Audits a Windows Win32 assembly manifest for `PerMonitorV2` DPI awareness and strict
/// `uiAccess` separation (`AGENTS.md §2.3 & §4`).
pub fn audit_windows_manifest(manifest_xml: &str, expect_ui_access: bool) -> Result<(), String> {
    let cleaned = strip_xml_comments(manifest_xml);
    if !cleaned.contains("PerMonitorV2") {
        return Err(
            "Windows manifest must declare PerMonitorV2 DPI awareness (AGENTS.md §2.3)".to_owned(),
        );
    }
    if !cleaned.contains("<dpiAware>true/pm</dpiAware>") {
        return Err("Windows manifest must declare <dpiAware>true/pm</dpiAware>".to_owned());
    }
    if !cleaned.contains("level=\"asInvoker\"") {
        return Err("Windows manifest must declare level=\"asInvoker\"".to_owned());
    }
    if expect_ui_access {
        if !cleaned.contains("uiAccess=\"true\"") {
            return Err(
                "UIAccess Windows manifest must declare uiAccess=\"true\" for signed per-machine builds"
                    .to_owned(),
            );
        }
        if cleaned.contains("uiAccess=\"false\"") {
            return Err("UIAccess Windows manifest must NOT declare uiAccess=\"false\"".to_owned());
        }
    } else {
        if !cleaned.contains("uiAccess=\"false\"") {
            return Err(
                "Windows manifest must declare uiAccess=\"false\" for per-user/portable builds"
                    .to_owned(),
            );
        }
        if cleaned.contains("uiAccess=\"true\"") {
            return Err(
                "Windows manifest must NOT set uiAccess=\"true\" on per-user/portable builds (AGENTS.md §4)"
                    .to_owned(),
            );
        }
    }
    Ok(())
}

/// Validates `packaging/windows/aerogrid.wxs` per-user packaging invariants.
pub fn validate_wix_source(wxs_xml: &str) -> Result<(), String> {
    if !wxs_xml.contains("Scope=\"perUser\"") {
        return Err(
            "WiX source must declare Scope=\"perUser\" for zero-UAC installation".to_owned(),
        );
    }
    if !wxs_xml.contains("EmbedCab=\"yes\"") {
        return Err(
            "WiX source must declare EmbedCab=\"yes\" for a single self-contained MSI".to_owned(),
        );
    }
    if wxs_xml.contains("uiAccess=\"true\"") {
        return Err("WiX source must NOT reference uiAccess=\"true\"".to_owned());
    }
    Ok(())
}

/// Validates `packaging/windows/aerogrid-uiaccess.wxs` per-machine `UIAccess` packaging invariants.
pub fn validate_uiaccess_wix_source(wxs_xml: &str) -> Result<(), String> {
    if !wxs_xml.contains("Scope=\"perMachine\"") {
        return Err(
            "UIAccess WiX source must declare Scope=\"perMachine\" for %ProgramFiles% installation"
                .to_owned(),
        );
    }
    if wxs_xml.contains("Scope=\"perUser\"") {
        return Err("UIAccess WiX source must NOT declare Scope=\"perUser\"".to_owned());
    }
    if !wxs_xml.contains("ProgramFiles64Folder") {
        return Err(
            "UIAccess WiX source must install into ProgramFiles64Folder (Windows requires %ProgramFiles% for TokenUIAccess)"
                .to_owned(),
        );
    }
    if !wxs_xml.contains("EmbedCab=\"yes\"") {
        return Err(
            "UIAccess WiX source must declare EmbedCab=\"yes\" for a single self-contained MSI"
                .to_owned(),
        );
    }
    if !wxs_xml.contains("<MajorUpgrade") {
        return Err("UIAccess WiX source must declare <MajorUpgrade>".to_owned());
    }
    if !wxs_xml.contains("System=\"yes\"") {
        return Err(
            "UIAccess WiX source must register System=\"yes\" PATH entry for per-machine installs"
                .to_owned(),
        );
    }
    Ok(())
}

/// Returns the per-user `.msi` installer filename for `version`.
#[must_use]
pub fn msi_filename(version: &str) -> String {
    format!("AeroGrid-{version}-x64.msi")
}

/// Returns the per-machine `UIAccess` `.msi` installer filename for `version`.
#[must_use]
pub fn uiaccess_msi_filename(version: &str) -> String {
    format!("AeroGrid-{version}-x64-uiaccess.msi")
}

/// Returns the portable `.zip` archive filename for `version`.
#[must_use]
pub fn portable_zip_filename(version: &str) -> String {
    format!("AeroGrid-{version}-x64-portable.zip")
}

/// Builds `signtool.exe` arguments for Authenticode SHA-256 signing with an RFC 3161 timestamp.
///
/// The caller must NEVER log the returned vector verbatim when `pfx_password` is `Some(_)`.
pub fn build_signtool_args(
    mode: &SigningMode,
    timestamp_url: &str,
    artifact: &Path,
    pfx_password: Option<&str>,
) -> Result<Vec<String>, String> {
    if !(timestamp_url.starts_with("http://") || timestamp_url.starts_with("https://")) {
        return Err(format!(
            "invalid signtool timestamp URL '{timestamp_url}': expected http:// or https://"
        ));
    }
    let artifact_str = artifact
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 artifact path: {}", artifact.display()))?;

    let mut args = vec![
        "sign".to_owned(),
        "/fd".to_owned(),
        "SHA256".to_owned(),
        "/tr".to_owned(),
        timestamp_url.to_owned(),
        "/td".to_owned(),
        "SHA256".to_owned(),
    ];

    match mode {
        SigningMode::Thumbprint(sha1) => {
            validate_thumbprint(sha1)?;
            args.push("/sha1".to_owned());
            args.push(sha1.clone());
        }
        SigningMode::Pfx(pfx_path) => {
            let pfx_str = pfx_path
                .to_str()
                .ok_or_else(|| format!("non-UTF-8 PFX path: {}", pfx_path.display()))?;
            args.push("/f".to_owned());
            args.push(pfx_str.to_owned());
            if let Some(pw) = pfx_password
                && !pw.is_empty()
            {
                args.push("/p".to_owned());
                args.push(pw.to_owned());
            }
        }
    }

    args.push(artifact_str.to_owned());
    Ok(args)
}

fn redact_signtool_args_for_log(args: &[String]) -> String {
    let mut out = Vec::with_capacity(args.len());
    let mut redact_next = false;
    for arg in args {
        if redact_next {
            out.push("***".to_owned());
            redact_next = false;
        } else {
            if arg == "/p" {
                redact_next = true;
            }
            out.push(arg.clone());
        }
    }
    out.join(" ")
}

/// Locates Windows SDK `mt.exe` on `PATH` or under `Windows Kits\10\bin\*\x64\mt.exe`.
pub fn find_mt_exe() -> Result<PathBuf, String> {
    find_windows_sdk_tool("mt.exe")
}

/// Locates Windows SDK `signtool.exe` on `PATH` or under `Windows Kits\10\bin\*\x64\signtool.exe`.
pub fn find_signtool_exe() -> Result<PathBuf, String> {
    find_windows_sdk_tool("signtool.exe")
}

fn find_windows_sdk_tool(tool_name: &str) -> Result<PathBuf, String> {
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(tool_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    let mut sdk_candidates: Vec<PathBuf> = Vec::new();
    for root in WINDOWS_KITS_BIN_ROOTS {
        let root_path = Path::new(root);
        let Ok(entries) = fs::read_dir(root_path) else {
            continue;
        };
        for entry in entries.flatten() {
            let candidate = entry.path().join("x64").join(tool_name);
            if candidate.is_file() {
                sdk_candidates.push(candidate);
            }
        }
    }
    sdk_candidates.sort();
    if let Some(latest) = sdk_candidates.pop() {
        return Ok(latest);
    }

    Err(format!(
        "could not locate {tool_name} on PATH or under C:\\Program Files (x86)\\Windows Kits\\10\\bin\\*\\x64\\{tool_name}"
    ))
}

/// Embeds `manifest_path` as the PE `RT_MANIFEST` resource (`#1`) inside `exe_path` using `mt.exe`.
///
/// Windows AppInfo/UAC requires `uiAccess="true"` manifests to be embedded inside the Authenticode-
/// signed binary (NOT shipped as an unsigned external side-by-side `.exe.manifest` file).
pub fn embed_windows_manifest_with_mt(manifest_path: &Path, exe_path: &Path) -> Result<(), String> {
    let mt_exe = find_mt_exe()?;
    let mt_str = mt_exe
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 mt.exe path: {}", mt_exe.display()))?;
    let manifest_str = manifest_path
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 manifest path: {}", manifest_path.display()))?;
    let exe_str = exe_path
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 exe path: {}", exe_path.display()))?;
    let output_resource = format!("-outputresource:{exe_str};#1");
    run_cmd(
        mt_str,
        &["-nologo", "-manifest", manifest_str, &output_resource],
    )
}

/// Signs `artifact` in place using Windows SDK `signtool.exe`.
///
/// For `SigningMode::Pfx`, reads the optional password strictly from `AEROGRID_SIGN_PFX_PASSWORD`
/// and redacts it from all log and error output.
pub fn sign_artifact_with_signtool(
    mode: &SigningMode,
    timestamp_url: &str,
    artifact: &Path,
) -> Result<(), String> {
    let signtool_exe = find_signtool_exe()?;
    let pfx_password = match mode {
        SigningMode::Pfx(_) => env::var(SIGN_PFX_PASSWORD_ENV).ok(),
        SigningMode::Thumbprint(_) => None,
    };
    let args = build_signtool_args(mode, timestamp_url, artifact, pfx_password.as_deref())?;
    let redacted = redact_signtool_args_for_log(&args);

    eprintln!("==> {} {redacted}", signtool_exe.display());
    let status = Command::new(&signtool_exe)
        .args(&args)
        .status()
        .map_err(|err| format!("failed to spawn `{}`: {err}", signtool_exe.display()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "command `{} {redacted}` exited with {status}",
            signtool_exe.display()
        ))
    }
}

/// Generates a 32x32 32bpp RGBA Windows `.ico` file (BMP-in-ICO with dark-blue rounded-square
/// `AeroGrid` badge and crisp white/cyan `"A"` glyph) in pure Rust.
pub fn write_aerogrid_ico(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create parent dir '{}': {err}", parent.display()))?;
    }
    let bytes = build_aerogrid_ico_bytes();
    fs::write(path, bytes)
        .map_err(|err| format!("failed to write icon '{}': {err}", path.display()))
}

/// Renders the raw bytes of the 32x32 32bpp BMP-in-ICO `AeroGrid` icon.
#[must_use]
pub fn build_aerogrid_ico_bytes() -> Vec<u8> {
    const WIDTH: usize = 32;
    const HEIGHT: usize = 32;
    const WIDTH_U8: u8 = 32;
    const HEIGHT_U8: u8 = 32;
    const WIDTH_I32: i32 = 32;
    const DOUBLE_HEIGHT_I32: i32 = 64;
    const DIB_HEADER_SIZE: u32 = 40;
    const PIXEL_DATA_SIZE: u32 = 32 * 32 * 4;
    const AND_MASK_SIZE: u32 = 32 * 4;
    const IMAGE_SIZE: u32 = DIB_HEADER_SIZE + PIXEL_DATA_SIZE + AND_MASK_SIZE;
    const IMAGE_OFFSET: u32 = 6 + 16;

    let mut out = Vec::with_capacity((IMAGE_OFFSET + IMAGE_SIZE) as usize);

    // ICONDIR (6 bytes)
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (ICO)
    out.extend_from_slice(&1u16.to_le_bytes()); // count = 1

    // ICONDIRENTRY (16 bytes)
    out.push(WIDTH_U8); // bWidth
    out.push(HEIGHT_U8); // bHeight
    out.push(0); // bColorCount
    out.push(0); // bReserved
    out.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
    out.extend_from_slice(&IMAGE_SIZE.to_le_bytes()); // dwBytesInRes
    out.extend_from_slice(&IMAGE_OFFSET.to_le_bytes()); // dwImageOffset

    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&DIB_HEADER_SIZE.to_le_bytes()); // biSize
    out.extend_from_slice(&WIDTH_I32.to_le_bytes()); // biWidth
    out.extend_from_slice(&DOUBLE_HEIGHT_I32.to_le_bytes()); // biHeight (XOR + AND)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&(PIXEL_DATA_SIZE + AND_MASK_SIZE).to_le_bytes()); // biSizeImage
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    // Render top-down 32x32 RGBA grid first, then emit bottom-up BGRA + AND mask.
    let mut grid = [[(0u8, 0u8, 0u8, 0u8); WIDTH]; HEIGHT];
    for (row_idx, row) in grid.iter_mut().enumerate() {
        let py = u8::try_from(row_idx).unwrap_or(0);
        for (col_idx, pixel) in row.iter_mut().enumerate() {
            let px = u8::try_from(col_idx).unwrap_or(0);
            *pixel = aerogrid_icon_pixel(px, py);
        }
    }

    // XOR bitmap: bottom-up BGRA
    for row in grid.iter().rev() {
        for &(red, green, blue, alpha) in row {
            out.push(blue);
            out.push(green);
            out.push(red);
            out.push(alpha);
        }
    }

    // AND mask: bottom-up, 1 bit per pixel (1 = transparent, 0 = opaque), 4 bytes per 32px row
    for row in grid.iter().rev() {
        for chunk in row.as_chunks::<8>().0 {
            let mut mask_byte = 0u8;
            for (bit, &pixel) in chunk.iter().enumerate() {
                if pixel.3 == 0 {
                    mask_byte |= 1u8 << (7 - bit);
                }
            }
            out.push(mask_byte);
        }
    }

    out
}

fn aerogrid_icon_pixel(px: u8, py: u8) -> (u8, u8, u8, u8) {
    let xi = i32::from(px);
    let yi = i32::from(py);

    // Rounded square spanning [1..=30] with corner radius 6.
    if !(1..=30).contains(&xi) || !(1..=30).contains(&yi) {
        return (0, 0, 0, 0);
    }
    let dx = if xi < 7 {
        7 - xi
    } else if xi > 24 {
        xi - 24
    } else {
        0
    };
    let dy = if yi < 7 {
        7 - yi
    } else if yi > 24 {
        yi - 24
    } else {
        0
    };
    let dist_sq = dx * dx + dy * dy;
    if dist_sq > 36 {
        return (0, 0, 0, 0);
    }

    // Subtle crisp cyan-blue border along the outer rim of the rounded square.
    let on_border = xi == 1 || xi == 30 || yi == 1 || yi == 30 || dist_sq >= 27;
    if on_border {
        return (56, 189, 248, 255);
    }

    // Bold geometric "A" glyph centered in the badge.
    if is_in_letter_a(xi, yi) {
        return (248, 250, 252, 255);
    }

    // Deep slate-blue vertical gradient fill (#0F2942 -> #1A3F66).
    let py_u16 = u16::from(py);
    let red = u8::try_from(15 + (py_u16 * 11) / 31).unwrap_or(15);
    let green = u8::try_from(41 + (py_u16 * 22) / 31).unwrap_or(41);
    let blue = u8::try_from(66 + (py_u16 * 36) / 31).unwrap_or(66);
    (red, green, blue, 255)
}

fn is_in_letter_a(x: i32, y: i32) -> bool {
    if !(7..=24).contains(&y) {
        return false;
    }
    // Apex at x = 15.5, y = 7; legs expand symmetrically toward y = 24.
    let dy = y - 7;
    // Left leg center moves from 15 to 9; right leg center moves from 16 to 22.
    let left_center_2x = 30 - (dy * 12) / 17;
    let right_center_2x = 32 + (dy * 12) / 17;
    let x2 = x * 2;
    let on_left_leg = (x2 - left_center_2x).abs() <= 3;
    let on_right_leg = (x2 - right_center_2x).abs() <= 3;
    let on_crossbar = (17..=19).contains(&y) && x2 >= left_center_2x && x2 <= right_center_2x;
    on_left_leg || on_right_leg || on_crossbar
}

fn find_wix_exe() -> Result<PathBuf, String> {
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("wix.exe");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    for candidate in WIX_CANDIDATE_PATHS {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Ok(path);
        }
    }
    Err(
        "could not locate wix.exe on PATH or in standard WiX Toolset v5/v6/v7 directories"
            .to_owned(),
    )
}

fn detect_wix_major_version(wix_exe: &Path) -> Option<u32> {
    let wix_str = wix_exe.to_str()?;
    let version_out = run_cmd_capture(wix_str, &["--version"]).ok()?;
    let first = version_out.trim().split('.').next()?;
    first.parse::<u32>().ok()
}

fn stage_windows_files(
    bin_dir: &Path,
    stage_dir: &Path,
    manifest_src: &Path,
    ui_access: bool,
    portable_zip: bool,
) -> Result<(), String> {
    if stage_dir.exists() {
        fs::remove_dir_all(stage_dir).map_err(|err| {
            format!(
                "failed to clean staging dir '{}': {err}",
                stage_dir.display()
            )
        })?;
    }
    fs::create_dir_all(stage_dir).map_err(|err| {
        format!(
            "failed to create staging dir '{}': {err}",
            stage_dir.display()
        )
    })?;

    for bin_name in ["aerogrid-daemon.exe", "aerogrid.exe"] {
        let src = bin_dir.join(bin_name);
        let dst = stage_dir.join(bin_name);
        if !src.is_file() {
            return Err(format!(
                "expected binary '{}' does not exist (run without --skip-build/--msi-only first)",
                src.display()
            ));
        }
        fs::copy(&src, &dst).map_err(|err| {
            format!(
                "failed to copy '{}' to '{}': {err}",
                src.display(),
                dst.display()
            )
        })?;
    }

    // Re-audit the source manifest right before embedding/staging to guarantee no cross-contamination.
    let manifest_xml = fs::read_to_string(manifest_src).map_err(|err| {
        format!(
            "failed to read manifest '{}': {err}",
            manifest_src.display()
        )
    })?;
    audit_windows_manifest(&manifest_xml, ui_access)?;

    if ui_access {
        // Embed the audited `uiAccess="true"` manifest directly as PE `RT_MANIFEST` (`#1`)
        // inside `aerogrid-daemon.exe` BEFORE Authenticode signing (never ship an external
        // side-by-side `.exe.manifest` for `uiAccess="true"`).
        embed_windows_manifest_with_mt(manifest_src, &stage_dir.join("aerogrid-daemon.exe"))?;
    } else {
        let staged_manifest_name = if portable_zip {
            "aerogrid-daemon.exe.manifest"
        } else {
            "aerogrid.exe.manifest"
        };
        let staged_manifest = stage_dir.join(staged_manifest_name);
        fs::copy(manifest_src, &staged_manifest).map_err(|err| {
            format!(
                "failed to copy '{}' to '{}': {err}",
                manifest_src.display(),
                staged_manifest.display()
            )
        })?;
    }

    write_aerogrid_ico(&stage_dir.join("aerogrid.ico"))
}

fn build_wix_msi(
    wxs_src: &Path,
    stage_dir: &Path,
    msi_path: &Path,
    version: &str,
) -> Result<(), String> {
    let wix_exe = find_wix_exe()?;
    let wix_str = wix_exe
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 wix.exe path: {}", wix_exe.display()))?;
    let wxs_str = wxs_src
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 wxs path: {}", wxs_src.display()))?;
    let stage_str = stage_dir
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 stage dir path: {}", stage_dir.display()))?;
    let msi_str = msi_path
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 msi output path: {}", msi_path.display()))?;

    let version_def = format!("Version={version}");
    let stage_def = format!("StageDir={stage_str}");

    let mut wix_args: Vec<&str> = Vec::new();
    if detect_wix_major_version(&wix_exe) == Some(7) {
        wix_args.push("--acceptEula");
        wix_args.push("wix7");
    }
    wix_args.extend_from_slice(&[
        "build",
        wxs_str,
        "-arch",
        "x64",
        "-d",
        &version_def,
        "-d",
        &stage_def,
        "-o",
        msi_str,
    ]);
    run_cmd(wix_str, &wix_args)
}

fn create_portable_zip(stage_dir: &Path, zip_path: &Path) -> Result<(), String> {
    if let Some(parent) = zip_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create output dir '{}': {err}", parent.display()))?;
    }
    if zip_path.exists() {
        fs::remove_file(zip_path).map_err(|err| {
            format!(
                "failed to remove existing archive '{}': {err}",
                zip_path.display()
            )
        })?;
    }

    let entries = [
        stage_dir.join("aerogrid-daemon.exe"),
        stage_dir.join("aerogrid.exe"),
        stage_dir.join("aerogrid-daemon.exe.manifest"),
        stage_dir.join("aerogrid.ico"),
    ];
    for entry in &entries {
        if !entry.is_file() {
            return Err(format!(
                "expected staged portable file '{}' is missing",
                entry.display()
            ));
        }
    }

    #[cfg(windows)]
    {
        let mut quoted_paths = Vec::with_capacity(entries.len());
        for entry in &entries {
            let s = entry
                .to_str()
                .ok_or_else(|| format!("non-UTF-8 staged path: {}", entry.display()))?;
            quoted_paths.push(format!("'{}'", s.replace('\'', "''")));
        }
        let zip_str = zip_path
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 zip output path: {}", zip_path.display()))?;
        let ps_script = format!(
            "Compress-Archive -LiteralPath @({}) -DestinationPath '{}' -Force",
            quoted_paths.join(", "),
            zip_str.replace('\'', "''")
        );
        run_cmd(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", &ps_script],
        )
    }

    #[cfg(not(windows))]
    {
        let zip_str = zip_path
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 zip output path: {}", zip_path.display()))?;
        let mut entry_strs = Vec::with_capacity(entries.len());
        for entry in &entries {
            entry_strs.push(
                entry
                    .to_str()
                    .ok_or_else(|| format!("non-UTF-8 staged path: {}", entry.display()))?,
            );
        }
        let mut args = vec!["-j", zip_str];
        args.extend(entry_strs);
        run_cmd("zip", &args)
    }
}

fn build_windows_binaries(cargo: &str, opts: &BundleWindowsOptions) -> Result<(), String> {
    if opts.ui_access {
        let mut daemon_args = vec![
            "build",
            "--locked",
            "-p",
            "aero-daemon",
            "--bin",
            "aerogrid-daemon",
            "--features",
            "ui_access",
        ];
        if opts.release {
            daemon_args.push("--release");
        }
        run_cmd(cargo, &daemon_args)?;

        let mut cli_args = vec!["build", "--locked", "-p", "aero-cli", "--bin", "aerogrid"];
        if opts.release {
            cli_args.push("--release");
        }
        run_cmd(cargo, &cli_args)
    } else {
        let mut build_args = vec![
            "build",
            "--locked",
            "--bin",
            "aerogrid-daemon",
            "--bin",
            "aerogrid",
        ];
        if opts.release {
            build_args.push("--release");
        }
        run_cmd(cargo, &build_args)
    }
}

fn write_artifact_sha256(artifact_path: &Path, artifact_name: &str) -> Result<String, String> {
    let digest = sha256_file_hex(artifact_path)?;
    let sha_path = artifact_path.with_file_name(format!("{artifact_name}.sha256"));
    fs::write(&sha_path, format!("{digest}  {artifact_name}\n")).map_err(|err| {
        format!(
            "failed to write SHA-256 checksum '{}': {err}",
            sha_path.display()
        )
    })?;
    Ok(digest)
}

fn resolve_and_validate_wix_source(
    workspace_root: &Path,
    opts: &BundleWindowsOptions,
) -> Result<Option<PathBuf>, String> {
    if opts.portable_zip {
        return Ok(None);
    }
    let path = if opts.ui_access {
        workspace_root.join("packaging/windows/aerogrid-uiaccess.wxs")
    } else {
        workspace_root.join("packaging/windows/aerogrid.wxs")
    };
    let xml = fs::read_to_string(&path)
        .map_err(|err| format!("failed to read WiX source '{}': {err}", path.display()))?;
    if opts.ui_access {
        validate_uiaccess_wix_source(&xml)?;
    } else {
        validate_wix_source(&xml)?;
    }
    Ok(Some(path))
}

/// Entrypoint for `cargo xtask bundle-windows`.
pub fn run_bundle_windows(args: &[String]) -> Result<(), String> {
    let opts = parse_bundle_windows_args(args)?;
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let metadata = load_cargo_metadata(&cargo)?;
    let workspace_root = metadata.workspace_root;
    let profile_dir = if opts.release { "release" } else { "debug" };
    let target_root = if metadata.target_directory.as_os_str().is_empty() {
        workspace_root.join("target")
    } else {
        metadata.target_directory
    };
    let bin_dir = target_root.join(profile_dir);
    let out_dir = opts.out_dir.clone().unwrap_or_else(|| bin_dir.clone());
    let stage_dir = if opts.ui_access {
        out_dir.join("windows-stage-uiaccess")
    } else if opts.portable_zip {
        out_dir.join("windows-stage-portable")
    } else {
        out_dir.join("windows-stage")
    };
    let version = opts.version.as_deref().unwrap_or(env!("CARGO_PKG_VERSION"));
    validate_msi_version(version)?;

    let manifest_src = if opts.ui_access {
        workspace_root.join("packaging/windows/aerogrid-uiaccess.exe.manifest")
    } else {
        workspace_root.join("packaging/windows/aerogrid.exe.manifest")
    };
    let manifest_xml = fs::read_to_string(&manifest_src).map_err(|err| {
        format!(
            "failed to read Windows manifest '{}': {err}",
            manifest_src.display()
        )
    })?;
    audit_windows_manifest(&manifest_xml, opts.ui_access)?;

    let wxs_src = resolve_and_validate_wix_source(&workspace_root, &opts)?;

    let artifact_name = if opts.portable_zip {
        portable_zip_filename(version)
    } else if opts.ui_access {
        uiaccess_msi_filename(version)
    } else {
        msi_filename(version)
    };
    let artifact_path = out_dir.join(&artifact_name);
    let sha_path = out_dir.join(format!("{artifact_name}.sha256"));

    if opts.mode == BundleWindowsMode::DryRun {
        println!("bundle-windows (--dry-run): AeroGrid v{version}");
        println!("  ui_access:          {}", opts.ui_access);
        println!("  portable_zip:       {}", opts.portable_zip);
        println!("  manifest validated: {}", manifest_src.display());
        if let Some(ref wxs) = wxs_src {
            println!("  wxs validated:      {}", wxs.display());
        }
        println!("  stage dir:          {}", stage_dir.display());
        println!("  artifact output:    {}", artifact_path.display());
        println!("  sha256 output:      {}", sha_path.display());
        return Ok(());
    }

    if opts.mode == BundleWindowsMode::BuildAndPackage {
        build_windows_binaries(&cargo, &opts)?;
    }

    stage_windows_files(
        &bin_dir,
        &stage_dir,
        &manifest_src,
        opts.ui_access,
        opts.portable_zip,
    )?;

    if let Some(ref signing) = opts.signing {
        for bin_name in ["aerogrid-daemon.exe", "aerogrid.exe"] {
            sign_artifact_with_signtool(signing, &opts.timestamp_url, &stage_dir.join(bin_name))?;
        }
    }

    if opts.portable_zip {
        create_portable_zip(&stage_dir, &artifact_path)?;
    } else if let Some(ref wxs) = wxs_src {
        build_wix_msi(wxs, &stage_dir, &artifact_path, version)?;
        if let Some(ref signing) = opts.signing {
            sign_artifact_with_signtool(signing, &opts.timestamp_url, &artifact_path)?;
        }
    }

    let digest = write_artifact_sha256(&artifact_path, &artifact_name)?;
    let artifact_size = fs::metadata(&artifact_path)
        .map_err(|err| format!("failed to stat '{}': {err}", artifact_path.display()))?
        .len();
    println!(
        "bundle-windows: OK ({}, {} bytes, sha256={digest})",
        artifact_path.display(),
        artifact_size
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_windows_manifest_enforces_per_monitor_v2_and_strict_ui_access_split() {
        let base_false = r#"<?xml version="1.0" encoding="UTF-8"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false" />
      </requestedPrivileges>
    </security>
  </trustInfo>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">
      <dpiAware>true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>"#;
        let base_true = base_false.replace("uiAccess=\"false\"", "uiAccess=\"true\"");

        assert!(audit_windows_manifest(base_false, false).is_ok());
        assert!(audit_windows_manifest(base_false, true).is_err());
        assert!(audit_windows_manifest(&base_true, true).is_ok());
        assert!(audit_windows_manifest(&base_true, false).is_err());

        let missing_pmv2_false = base_false.replace("PerMonitorV2", "System");
        assert!(audit_windows_manifest(&missing_pmv2_false, false).is_err());
        let missing_pmv2_true = base_true.replace("PerMonitorV2", "System");
        assert!(audit_windows_manifest(&missing_pmv2_true, true).is_err());

        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let std_manifest =
            fs::read_to_string(repo_root.join("packaging/windows/aerogrid.exe.manifest"))
                .unwrap_or_else(|err| panic!("failed to read standard manifest: {err}"));
        assert!(audit_windows_manifest(&std_manifest, false).is_ok());
        assert!(audit_windows_manifest(&std_manifest, true).is_err());

        let uia_manifest =
            fs::read_to_string(repo_root.join("packaging/windows/aerogrid-uiaccess.exe.manifest"))
                .unwrap_or_else(|err| panic!("failed to read uiaccess manifest: {err}"));
        assert!(audit_windows_manifest(&uia_manifest, true).is_ok());
        assert!(audit_windows_manifest(&uia_manifest, false).is_err());
    }

    #[test]
    fn validate_wix_source_enforces_per_user_and_embed_cab() {
        let valid = r#"<Wix xmlns="http://wixtoolset.org/schemas/v4/wxs">
  <Package Name="AeroGrid" Scope="perUser">
    <MediaTemplate EmbedCab="yes" />
  </Package>
</Wix>"#;
        assert!(validate_wix_source(valid).is_ok());

        let per_machine = valid.replace("Scope=\"perUser\"", "Scope=\"perMachine\"");
        assert!(validate_wix_source(&per_machine).is_err());

        let external_cab = valid.replace("EmbedCab=\"yes\"", "EmbedCab=\"no\"");
        assert!(validate_wix_source(&external_cab).is_err());

        let with_ui_access = format!("{valid}\n<!-- uiAccess=\"true\" -->");
        assert!(validate_wix_source(&with_ui_access).is_err());

        let repo_wxs = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("packaging/windows/aerogrid.wxs");
        let on_disk = fs::read_to_string(&repo_wxs)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", repo_wxs.display()));
        assert!(validate_wix_source(&on_disk).is_ok());
    }

    #[test]
    fn validate_uiaccess_wix_source_enforces_per_machine_program_files_and_embed_cab() {
        let valid = r#"<Wix xmlns="http://wixtoolset.org/schemas/v4/wxs">
  <Package Name="AeroGrid (UIAccess)" Scope="perMachine">
    <MajorUpgrade DowngradeErrorMessage="Newer version installed." />
    <MediaTemplate EmbedCab="yes" />
    <StandardDirectory Id="ProgramFiles64Folder">
      <Environment Id="SystemPath" Name="PATH" Value="[INSTALLFOLDER]" System="yes" />
    </StandardDirectory>
  </Package>
</Wix>"#;
        assert!(validate_uiaccess_wix_source(valid).is_ok());

        assert!(
            validate_uiaccess_wix_source(
                &valid.replace("Scope=\"perMachine\"", "Scope=\"perUser\"")
            )
            .is_err()
        );
        assert!(
            validate_uiaccess_wix_source(
                &valid.replace("ProgramFiles64Folder", "LocalAppDataFolder")
            )
            .is_err()
        );
        assert!(
            validate_uiaccess_wix_source(&valid.replace("EmbedCab=\"yes\"", "EmbedCab=\"no\""))
                .is_err()
        );
        assert!(
            validate_uiaccess_wix_source(&valid.replace("System=\"yes\"", "System=\"no\""))
                .is_err()
        );

        let repo_wxs = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("packaging/windows/aerogrid-uiaccess.wxs");
        let on_disk = fs::read_to_string(&repo_wxs)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", repo_wxs.display()));
        assert!(validate_uiaccess_wix_source(&on_disk).is_ok());
    }

    #[test]
    fn write_aerogrid_ico_produces_valid_ico_header_and_payload() {
        let tmp = tempfile::tempdir().unwrap_or_else(|err| panic!("tempdir failed: {err}"));
        let ico_path = tmp.path().join("aerogrid.ico");
        assert!(write_aerogrid_ico(&ico_path).is_ok());

        let bytes = fs::read(&ico_path).unwrap_or_else(|err| panic!("read ico failed: {err}"));
        // 6 (ICONDIR) + 16 (ICONDIRENTRY) + 40 (BITMAPINFOHEADER) + 4096 (32x32 BGRA) + 128 (AND mask)
        assert_eq!(bytes.len(), 4286);
        // ICONDIR: reserved=0, type=1, count=1
        assert_eq!(&bytes[0..6], &[0, 0, 1, 0, 1, 0]);
        // ICONDIRENTRY: width=32, height=32, planes=1, bpp=32
        assert_eq!(bytes[6], 32);
        assert_eq!(bytes[7], 32);
        assert_eq!(u16::from_le_bytes([bytes[10], bytes[11]]), 1);
        assert_eq!(u16::from_le_bytes([bytes[12], bytes[13]]), 32);
        assert_eq!(
            u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]),
            4264
        );
        assert_eq!(
            u32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]),
            22
        );
        // BITMAPINFOHEADER: size=40, width=32, height=64, planes=1, bpp=32
        assert_eq!(
            u32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]),
            40
        );
        assert_eq!(
            i32::from_le_bytes([bytes[26], bytes[27], bytes[28], bytes[29]]),
            32
        );
        assert_eq!(
            i32::from_le_bytes([bytes[30], bytes[31], bytes[32], bytes[33]]),
            64
        );
    }

    #[test]
    fn parse_bundle_windows_args_handles_flags_and_rejects_unknown() {
        let args: Vec<String> = [
            "--release",
            "--skip-build",
            "--out-dir",
            "dist/win",
            "--version",
            "0.3.1",
            "--msi-only",
            "--dry-run",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let parsed = parse_bundle_windows_args(&args)
            .unwrap_or_else(|err| panic!("valid args should parse: {err}"));
        assert!(parsed.release);
        assert_eq!(parsed.mode, BundleWindowsMode::DryRun);
        assert!(parsed.msi_only);
        assert!(!parsed.ui_access);
        assert!(!parsed.portable_zip);
        assert_eq!(parsed.timestamp_url, DEFAULT_TIMESTAMP_URL);
        assert_eq!(parsed.out_dir, Some(PathBuf::from("dist/win")));
        assert_eq!(parsed.version.as_deref(), Some("0.3.1"));

        let bad_flag = vec!["--not-a-flag".to_owned()];
        assert!(parse_bundle_windows_args(&bad_flag).is_err());

        let bad_version = vec!["--version".to_owned(), "0.3.1-beta".to_owned()];
        assert!(parse_bundle_windows_args(&bad_version).is_err());

        let missing_out_dir = vec!["--out-dir".to_owned()];
        assert!(parse_bundle_windows_args(&missing_out_dir).is_err());
    }

    #[test]
    fn parse_bundle_windows_args_rejects_ui_access_with_portable_zip_and_requires_signing_unless_dev()
     {
        let to_vec = |slice: &[&str]| slice.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

        // --ui-access + --portable-zip MUST be rejected even with --allow-unsigned-dev.
        assert!(
            parse_bundle_windows_args(&to_vec(&[
                "--ui-access",
                "--portable-zip",
                "--allow-unsigned-dev"
            ]))
            .is_err()
        );

        // --ui-access without signing cert or --allow-unsigned-dev MUST be rejected.
        assert!(parse_bundle_windows_args(&to_vec(&["--ui-access"])).is_err());

        // --ui-access with --allow-unsigned-dev is accepted for local/CI validation.
        let dev_opts = parse_bundle_windows_args(&to_vec(&["--ui-access", "--allow-unsigned-dev"]))
            .unwrap_or_else(|err| panic!("dev ui-access should parse: {err}"));
        assert!(dev_opts.ui_access);
        assert!(dev_opts.allow_unsigned_dev);
        assert!(dev_opts.signing.is_none());

        // --ui-access with --sign-thumbprint is accepted.
        let thumb_opts = parse_bundle_windows_args(&to_vec(&[
            "--ui-access",
            "--sign-thumbprint",
            "0123456789abcdef0123456789abcdef01234567",
        ]))
        .unwrap_or_else(|err| panic!("thumbprint ui-access should parse: {err}"));
        assert_eq!(
            thumb_opts.signing,
            Some(SigningMode::Thumbprint(
                "0123456789abcdef0123456789abcdef01234567".to_owned()
            ))
        );

        // --ui-access with --sign-pfx + custom --timestamp-url is accepted.
        let pfx_opts = parse_bundle_windows_args(&to_vec(&[
            "--ui-access",
            "--sign-pfx",
            "certs/release.pfx",
            "--timestamp-url",
            "https://timestamp.sectigo.com",
        ]))
        .unwrap_or_else(|err| panic!("pfx ui-access should parse: {err}"));
        assert_eq!(
            pfx_opts.signing,
            Some(SigningMode::Pfx(PathBuf::from("certs/release.pfx")))
        );
        assert_eq!(pfx_opts.timestamp_url, "https://timestamp.sectigo.com");

        // Combining both signing flags is rejected.
        assert!(
            parse_bundle_windows_args(&to_vec(&[
                "--sign-thumbprint",
                "0123456789abcdef0123456789abcdef01234567",
                "--sign-pfx",
                "certs/release.pfx",
            ]))
            .is_err()
        );

        // --portable-zip standalone is accepted.
        let zip_opts = parse_bundle_windows_args(&to_vec(&["--portable-zip"]))
            .unwrap_or_else(|err| panic!("portable-zip should parse: {err}"));
        assert!(zip_opts.portable_zip);
        assert!(!zip_opts.ui_access);
    }

    #[test]
    fn build_signtool_args_supports_thumbprint_and_pfx_with_rfc3161_timestamp() {
        let artifact = Path::new("target/release/AeroGrid-0.3.1-x64-uiaccess.msi");

        let thumb_args = build_signtool_args(
            &SigningMode::Thumbprint("ABCDEF0123456789ABCDEF0123456789ABCDEF01".to_owned()),
            DEFAULT_TIMESTAMP_URL,
            artifact,
            None,
        )
        .unwrap_or_else(|err| panic!("thumbprint args failed: {err}"));
        assert_eq!(
            thumb_args,
            vec![
                "sign",
                "/fd",
                "SHA256",
                "/tr",
                DEFAULT_TIMESTAMP_URL,
                "/td",
                "SHA256",
                "/sha1",
                "ABCDEF0123456789ABCDEF0123456789ABCDEF01",
                "target/release/AeroGrid-0.3.1-x64-uiaccess.msi",
            ]
        );

        let pfx_args = build_signtool_args(
            &SigningMode::Pfx(PathBuf::from("certs/aerogrid.pfx")),
            "https://timestamp.sectigo.com",
            artifact,
            Some("super-secret-pass"),
        )
        .unwrap_or_else(|err| panic!("pfx args failed: {err}"));
        assert_eq!(
            pfx_args,
            vec![
                "sign",
                "/fd",
                "SHA256",
                "/tr",
                "https://timestamp.sectigo.com",
                "/td",
                "SHA256",
                "/f",
                "certs/aerogrid.pfx",
                "/p",
                "super-secret-pass",
                "target/release/AeroGrid-0.3.1-x64-uiaccess.msi",
            ]
        );

        let redacted = redact_signtool_args_for_log(&pfx_args);
        assert!(!redacted.contains("super-secret-pass"));
        assert!(redacted.contains("/p ***"));

        // Invalid timestamp URL is rejected.
        assert!(
            build_signtool_args(
                &SigningMode::Thumbprint("deadbeef".to_owned()),
                "ftp://invalid.example",
                artifact,
                None,
            )
            .is_err()
        );
    }
}
