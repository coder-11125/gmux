//! `gmux update`: replace the running binary with a GitHub release asset.
//!
//! Security properties: the download must match the SHA-256 listed in the
//! release's `SHA256SUMS`, the archive entry is matched by name (no path from
//! the archive is ever used on disk), and the swap is a same-directory
//! `rename`, so the executable is never left half-written.

use crate::ui;
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

const REPO: &str = "coder11125/gmux";
const MAX_DOWNLOAD: u64 = 200 * 1024 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// Release-asset target name for this machine.
pub fn target_triple(os: &str, arch: &str) -> Result<&'static str> {
    Ok(match (os, arch) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        _ => bail!("no prebuilt gmux for {os}/{arch}; build from source with cargo"),
    })
}

/// `v1.2.3` / `1.2.3` / `1.2.3-rc1` → (1, 2, 3).
pub fn parse_semver(s: &str) -> Option<(u64, u64, u64)> {
    let core = s.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next()?;
    let mut it = core.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next().unwrap_or("0").parse().ok()?;
    let patch = it.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

/// Find the hash for `filename` in `sha256sum`-style text.
pub fn checksum_for(sums: &str, filename: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let hash = it.next()?;
        let name = it.next()?.trim_start_matches('*');
        (name == filename && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Pull the `gmux` executable out of a `.tar.gz` by file name.
pub fn extract_binary(targz: &[u8]) -> Result<Vec<u8>> {
    let gz = flate2::read::GzDecoder::new(targz);
    let mut archive = tar::Archive::new(gz);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let is_bin = entry
            .path()?
            .file_name()
            .map(|n| n == "gmux")
            .unwrap_or(false);
        if is_bin && entry.header().entry_type().is_file() {
            let mut buf = Vec::new();
            entry.by_ref().take(MAX_DOWNLOAD).read_to_end(&mut buf)?;
            return Ok(buf);
        }
    }
    bail!("the archive does not contain a `gmux` executable")
}

fn get(url: &str) -> Result<ureq::Response> {
    ureq::get(url)
        .set("User-Agent", "gmux-updater")
        .set("Accept", "application/vnd.github+json")
        .timeout(std::time::Duration::from_secs(60))
        .call()
        .map_err(|e| anyhow!("request to {url} failed: {e}"))
}

fn download(url: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    get(url)?
        .into_reader()
        .take(MAX_DOWNLOAD + 1)
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_DOWNLOAD {
        bail!("download from {url} is unreasonably large");
    }
    Ok(buf)
}

fn install(exe: &Path, new_bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = exe
        .parent()
        .ok_or_else(|| anyhow!("cannot find the install directory"))?;
    let tmp = dir.join(".gmux.update.tmp");
    std::fs::write(&tmp, new_bytes)
        .with_context(|| format!("cannot write to {} (do you need sudo?)", dir.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&tmp, exe).with_context(|| format!("cannot replace {}", exe.display()))?;
    Ok(())
}

pub fn run(check: bool, force: bool, version: Option<String>) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let url = match &version {
        Some(v) => {
            let tag = if v.starts_with('v') {
                v.clone()
            } else {
                format!("v{v}")
            };
            format!("https://api.github.com/repos/{REPO}/releases/tags/{tag}")
        }
        None => format!("https://api.github.com/repos/{REPO}/releases/latest"),
    };
    ui::tag("check", format!("current v{current}"));
    let release: Release = get(&url)?
        .into_json()
        .context("unexpected response from GitHub")?;
    let latest = release.tag_name.clone();

    let newer = match (parse_semver(&latest), parse_semver(current)) {
        (Some(l), Some(c)) => l > c,
        _ => latest.trim_start_matches('v') != current,
    };
    if check {
        if newer {
            ui::ok(format!("update available: {latest} (run `gmux update`)"));
        } else {
            ui::ok("up to date");
        }
        return Ok(());
    }
    if !newer && !force && version.is_none() {
        ui::ok(format!("already up to date ({latest})"));
        return Ok(());
    }

    let triple = target_triple(std::env::consts::OS, std::env::consts::ARCH)?;
    let archive_name = format!("gmux-{triple}.tar.gz");
    let asset = release
        .assets
        .iter()
        .find(|a| a.name == archive_name)
        .ok_or_else(|| anyhow!("release {latest} has no asset named {archive_name}"))?;
    let sums_asset = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS")
        .ok_or_else(|| {
            anyhow!("release {latest} has no SHA256SUMS; refusing to install unverified code")
        })?;

    ui::tag("download", &asset.name);
    let bytes = download(&asset.browser_download_url)?;
    let sums = String::from_utf8(download(&sums_asset.browser_download_url)?)
        .context("SHA256SUMS is not text")?;
    let expected = checksum_for(&sums, &archive_name)
        .ok_or_else(|| anyhow!("SHA256SUMS has no entry for {archive_name}"))?;
    let actual = sha256_hex(&bytes);
    if actual != expected {
        bail!("checksum mismatch for {archive_name}: expected {expected}, got {actual}; nothing was installed");
    }
    ui::tag("verify", "sha256 ok");

    let binary = extract_binary(&bytes)?;
    let exe = std::env::current_exe()?.canonicalize()?;
    install(&exe, &binary)?;
    ui::ok(format!("updated to {latest} ({})", exe.display()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver() {
        assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("0.10"), Some((0, 10, 0)));
        assert_eq!(parse_semver("v2.0.0-rc1"), Some((2, 0, 0)));
        assert_eq!(parse_semver("nightly"), None);
        assert!(parse_semver("v0.10.0") > parse_semver("v0.9.9"));
    }

    #[test]
    fn checksums() {
        let h = "a".repeat(64);
        let sums = format!("{h}  gmux-x.tar.gz\n{}  *other\nbadline\n", "b".repeat(64));
        assert_eq!(checksum_for(&sums, "gmux-x.tar.gz"), Some(h));
        assert_eq!(checksum_for(&sums, "other"), Some("b".repeat(64)));
        assert_eq!(checksum_for(&sums, "missing"), None);
        assert_eq!(
            checksum_for("short  file", "file"),
            None,
            "hash must be 64 hex chars"
        );
    }

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn targets() {
        assert_eq!(
            target_triple("macos", "aarch64").unwrap(),
            "aarch64-apple-darwin"
        );
        assert!(target_triple("windows", "x86_64").is_err());
    }

    #[test]
    fn extracts_binary_by_name_ignoring_directories() {
        let mut tar_bytes = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::fast());
            let mut b = tar::Builder::new(gz);
            for (name, data) in [
                ("pkg/README", &b"readme"[..]),
                ("pkg/bin/gmux", &b"BINARY"[..]),
            ] {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_mode(0o755);
                h.set_cksum();
                b.append_data(&mut h, name, data).unwrap();
            }
            b.into_inner().unwrap().finish().unwrap();
        }
        assert_eq!(extract_binary(&tar_bytes).unwrap(), b"BINARY");
        assert!(extract_binary(b"not gzip").is_err());
    }

    #[test]
    fn install_swaps_atomically() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("gmux");
        std::fs::write(&exe, "old").unwrap();
        install(&exe, b"new").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert!(!d.path().join(".gmux.update.tmp").exists());
    }
}
