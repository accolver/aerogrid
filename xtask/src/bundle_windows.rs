//! Windows per-user `.msi` installer staging and `WiX` packaging (`cargo xtask bundle-windows`).
//!
//! Pipeline order:
//! 1. Validate `packaging/windows/aerogrid.exe.manifest` (`PerMonitorV2`, `uiAccess="false"`)
//!    and `packaging/windows/aerogrid.wxs` (`Scope="perUser"`, `EmbedCab="yes"`, no `uiAccess="true"`).
//! 2. Build `aerogrid-daemon` and `aerogrid` (unless `--skip-build`, `--msi-only`, or `--dry-run`).
//! 3. Generate a 32x32 32bpp RGBA Windows `.ico` file (`aerogrid.ico`) in pure Rust.
//! 4. Stage `aerogrid-daemon.exe`, `aerogrid.exe`, `aerogrid.ico`, and `aerogrid.exe.manifest`
//!    into `<out_dir>/windows-stage/`.
//! 5. Invoke `wix.exe build` to create `<out_dir>/AeroGrid-<ver>-x64.msi`.
//! 6. Write `<out_dir>/AeroGrid-<ver>-x64.msi.sha256` using [`crate::sha256::sha256_file_hex`].

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::sha256::sha256_file_hex;
use crate::{load_cargo_metadata, run_cmd, run_cmd_capture};

const WIX_CANDIDATE_PATHS: &[&str] = &[
    r"C:\Program Files\WiX Toolset v7.0\bin\wix.exe",
    r"C:\Program Files\WiX Toolset v6.0\bin\wix.exe",
    r"C:\Program Files\WiX Toolset v5.0\bin\wix.exe",
    r"C:\Program Files (x86)\WiX Toolset v7.0\bin\wix.exe",
    r"C:\Program Files (x86)\WiX Toolset v6.0\bin\wix.exe",
    r"C:\Program Files (x86)\WiX Toolset v5.0\bin\wix.exe",
];

/// Execution mode for `cargo xtask bundle-windows`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleWindowsMode {
    BuildAndPackage,
    SkipBuild,
    DryRun,
}

/// CLI options parsed from `cargo xtask bundle-windows [...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleWindowsOptions {
    pub release: bool,
    pub mode: BundleWindowsMode,
    pub msi_only: bool,
    pub out_dir: Option<PathBuf>,
    pub version: Option<String>,
}

impl Default for BundleWindowsOptions {
    fn default() -> Self {
        Self {
            release: false,
            mode: BundleWindowsMode::BuildAndPackage,
            msi_only: false,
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
    Ok(opts)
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

/// Validates `packaging/windows/aerogrid.exe.manifest` against `AGENTS.md §2.3`.
pub fn validate_windows_manifest(manifest_xml: &str) -> Result<(), String> {
    if !manifest_xml.contains("PerMonitorV2") {
        return Err(
            "Windows manifest must declare PerMonitorV2 DPI awareness (AGENTS.md §2.3)".to_owned(),
        );
    }
    if !manifest_xml.contains("<dpiAware>true/pm</dpiAware>") {
        return Err("Windows manifest must declare <dpiAware>true/pm</dpiAware>".to_owned());
    }
    if !manifest_xml.contains("uiAccess=\"false\"") {
        return Err(
            "Windows manifest must declare uiAccess=\"false\" for per-user/unsigned builds"
                .to_owned(),
        );
    }
    if manifest_xml.contains("uiAccess=\"true\"") {
        return Err(
            "Windows manifest must NOT set uiAccess=\"true\" on per-user/unsigned builds"
                .to_owned(),
        );
    }
    if !manifest_xml.contains("level=\"asInvoker\"") {
        return Err("Windows manifest must declare level=\"asInvoker\"".to_owned());
    }
    Ok(())
}

/// Validates `packaging/windows/aerogrid.wxs` packaging invariants.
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

/// Returns the `.msi` installer filename for `version`.
#[must_use]
pub fn msi_filename(version: &str) -> String {
    format!("AeroGrid-{version}-x64.msi")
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
) -> Result<(), String> {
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

    let staged_manifest = stage_dir.join("aerogrid.exe.manifest");
    fs::copy(manifest_src, &staged_manifest).map_err(|err| {
        format!(
            "failed to copy '{}' to '{}': {err}",
            manifest_src.display(),
            staged_manifest.display()
        )
    })?;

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
    let stage_dir = out_dir.join("windows-stage");
    let version = opts.version.as_deref().unwrap_or(env!("CARGO_PKG_VERSION"));
    validate_msi_version(version)?;

    let manifest_src = workspace_root.join("packaging/windows/aerogrid.exe.manifest");
    let wxs_src = workspace_root.join("packaging/windows/aerogrid.wxs");

    let manifest_xml = fs::read_to_string(&manifest_src).map_err(|err| {
        format!(
            "failed to read Windows manifest '{}': {err}",
            manifest_src.display()
        )
    })?;
    validate_windows_manifest(&manifest_xml)?;

    let wxs_xml = fs::read_to_string(&wxs_src)
        .map_err(|err| format!("failed to read WiX source '{}': {err}", wxs_src.display()))?;
    validate_wix_source(&wxs_xml)?;

    let msi_name = msi_filename(version);
    let msi_path = out_dir.join(&msi_name);
    let sha_path = out_dir.join(format!("{msi_name}.sha256"));

    if opts.mode == BundleWindowsMode::DryRun {
        println!("bundle-windows (--dry-run): AeroGrid v{version}");
        println!("  manifest validated: {}", manifest_src.display());
        println!("  wxs validated:      {}", wxs_src.display());
        println!("  stage dir:          {}", stage_dir.display());
        println!("  msi output:         {}", msi_path.display());
        println!("  sha256 output:      {}", sha_path.display());
        return Ok(());
    }

    if opts.mode == BundleWindowsMode::BuildAndPackage {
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
        run_cmd(&cargo, &build_args)?;
    }

    stage_windows_files(&bin_dir, &stage_dir, &manifest_src)?;
    build_wix_msi(&wxs_src, &stage_dir, &msi_path, version)?;

    let digest = sha256_file_hex(&msi_path)?;
    fs::write(&sha_path, format!("{digest}  {msi_name}\n")).map_err(|err| {
        format!(
            "failed to write SHA-256 checksum '{}': {err}",
            sha_path.display()
        )
    })?;

    let msi_size = fs::metadata(&msi_path)
        .map_err(|err| format!("failed to stat '{}': {err}", msi_path.display()))?
        .len();
    println!(
        "bundle-windows: OK ({}, {} bytes, sha256={digest})",
        msi_path.display(),
        msi_size
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_windows_manifest_enforces_per_monitor_v2_and_ui_access_false() {
        let valid = r#"<?xml version="1.0" encoding="UTF-8"?>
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
        assert!(validate_windows_manifest(valid).is_ok());

        let missing_pmv2 = valid.replace("PerMonitorV2", "System");
        assert!(validate_windows_manifest(&missing_pmv2).is_err());

        let ui_access_true = valid.replace("uiAccess=\"false\"", "uiAccess=\"true\"");
        assert!(validate_windows_manifest(&ui_access_true).is_err());

        let repo_manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("packaging/windows/aerogrid.exe.manifest");
        let on_disk = fs::read_to_string(&repo_manifest)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", repo_manifest.display()));
        assert!(validate_windows_manifest(&on_disk).is_ok());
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
        assert_eq!(parsed.out_dir, Some(PathBuf::from("dist/win")));
        assert_eq!(parsed.version.as_deref(), Some("0.3.1"));

        let bad_flag = vec!["--not-a-flag".to_owned()];
        assert!(parse_bundle_windows_args(&bad_flag).is_err());

        let bad_version = vec!["--version".to_owned(), "0.3.1-beta".to_owned()];
        assert!(parse_bundle_windows_args(&bad_version).is_err());

        let missing_out_dir = vec!["--out-dir".to_owned()];
        assert!(parse_bundle_windows_args(&missing_out_dir).is_err());
    }
}
