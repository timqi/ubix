//! Archive extraction for the `url` source and the go toolchain tarball.
//!
//! ubi handles release-asset extraction internally; this module covers the two
//! places ubix must extract on its own: a user-supplied `url:` archive and the
//! official go tarball from go.dev/dl. Format is detected by filename suffix.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::runner::CommandRunner;

/// Detected archive format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    TarGz,
    TarXz,
    TarBz2,
    Tar,
    Zip,
    Gz,
    /// macOS flat installer package, expanded by `pkgutil` ([`extract_with`]).
    Pkg,
    /// Not an archive — a bare (possibly executable) file.
    Raw,
}

impl ArchiveFormat {
    /// Detect the archive format from a filename/URL suffix (§5.1 step 4).
    pub fn detect(name: &str) -> ArchiveFormat {
        let lower = name.to_ascii_lowercase();
        // Strip a query string for URLs.
        let lower = lower.split(['?', '#']).next().unwrap_or(&lower);
        if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
            ArchiveFormat::TarGz
        } else if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
            ArchiveFormat::TarXz
        } else if lower.ends_with(".tar.bz2") || lower.ends_with(".tbz") || lower.ends_with(".tbz2")
        {
            ArchiveFormat::TarBz2
        } else if lower.ends_with(".tar") {
            ArchiveFormat::Tar
        } else if lower.ends_with(".zip") {
            ArchiveFormat::Zip
        } else if lower.ends_with(".gz") {
            ArchiveFormat::Gz
        } else if lower.ends_with(".pkg") {
            ArchiveFormat::Pkg
        } else {
            ArchiveFormat::Raw
        }
    }

    /// Whether this format unpacks to a directory tree (tar/zip/pkg), as opposed
    /// to a single file (`Gz`/`Raw`).
    pub fn holds_tree(self) -> bool {
        !matches!(self, ArchiveFormat::Gz | ArchiveFormat::Raw)
    }
}

/// Extract `bytes` (an archive named `name`) fully into `dest_dir`, returning
/// the list of regular files produced (absolute paths). For `Raw`, writes the
/// bytes as a single file named after `name`'s basename.
///
/// `dest_dir` MUST be a dedicated (typically empty) directory: the returned list
/// is the full recursive contents of `dest_dir` after extraction. Callers that
/// extract into an already-populated directory should use [`extract_into`].
/// A `.pkg` is expanded as in [`extract_with`].
pub fn extract_all(
    runner: &dyn CommandRunner,
    goos: &str,
    name: &str,
    bytes: &[u8],
    dest_dir: &Path,
) -> Result<Vec<PathBuf>> {
    extract_with(runner, goos, name, bytes, dest_dir)?;
    collect_files(dest_dir)
}

/// Extract `bytes` into `dest_dir` without enumerating the result. Safe to use
/// when `dest_dir` already contains unrelated files (e.g. the go bootstrap
/// unpacks into `$GOROOT`'s parent).
pub fn extract_into(name: &str, bytes: &[u8], dest_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dest_dir)
        .with_context(|| format!("creating {}", dest_dir.display()))?;
    match ArchiveFormat::detect(name) {
        ArchiveFormat::TarGz => untar(&mut flate2::read::GzDecoder::new(bytes), dest_dir),
        ArchiveFormat::TarXz => untar(&mut xz2::read::XzDecoder::new(bytes), dest_dir),
        ArchiveFormat::TarBz2 => {
            // bzip2 decoder is not a declared dep; surface a clear error rather
            // than mis-extracting. .tar.gz/.tar.xz/.zip cover the vast majority.
            bail!("bzip2 archives are not supported; please use a .tar.gz/.tar.xz/.zip asset")
        }
        ArchiveFormat::Tar => untar(&mut &bytes[..], dest_dir),
        ArchiveFormat::Zip => unzip(bytes, dest_dir),
        ArchiveFormat::Pkg => bail!("`{}`: a `.pkg` can only be expanded through `pkgutil`", basename(name)),
        ArchiveFormat::Gz => {
            // Single gzip-compressed file → the decompressed payload named after
            // the archive with `.gz` stripped.
            let mut dec = flate2::read::GzDecoder::new(bytes);
            let mut out = Vec::new();
            dec.read_to_end(&mut out).context("gunzip")?;
            let base = basename(name);
            // `.gz` detection is case-insensitive, so strip it case-insensitively too.
            let base = base
                .get(..base.len().saturating_sub(3))
                .filter(|_| base.to_ascii_lowercase().ends_with(".gz"))
                .unwrap_or(&base);
            let path = dest_dir.join(base);
            std::fs::write(&path, out).with_context(|| format!("writing {}", path.display()))?;
            make_executable(&path)
        }
        ArchiveFormat::Raw => {
            let path = dest_dir.join(basename(name));
            std::fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?;
            make_executable(&path)
        }
    }
}

/// [`extract_into`], except that a `.pkg` is expanded by macOS's
/// `pkgutil --expand-full` through the `runner` seam — the layout aqua's
/// `files[].src` assume (`<component>.pkg/Payload/…`). That only unpacks the
/// archive: no installer script runs, nothing is written outside `dest_dir`,
/// no elevation. On any other `goos` a `.pkg` fails clearly. `dest_dir` must
/// be absent or empty (pkgutil creates it).
pub fn extract_with(
    runner: &dyn CommandRunner,
    goos: &str,
    name: &str,
    bytes: &[u8],
    dest_dir: &Path,
) -> Result<()> {
    if ArchiveFormat::detect(name) != ArchiveFormat::Pkg {
        return extract_into(name, bytes, dest_dir);
    }
    let file = basename(name);
    if goos != "darwin" {
        bail!("`{file}` is a macOS installer package; it can only be expanded on macOS (pkgutil)");
    }
    if dest_dir.exists() {
        std::fs::remove_dir(dest_dir)
            .with_context(|| format!("clearing {} for pkgutil", dest_dir.display()))?;
    }
    let mut pkg = tempfile::Builder::new()
        .prefix("ubix-pkg-")
        .suffix(".pkg")
        .tempfile()
        .context("creating temp .pkg")?;
    pkg.write_all(bytes)
        .and_then(|_| pkg.flush())
        .with_context(|| format!("writing {}", pkg.path().display()))?;
    let (src, dest) = (pkg.path().to_string_lossy(), dest_dir.to_string_lossy());
    let out = runner.run("pkgutil", &["--expand-full", &src, &dest], &[])?;
    if !out.success() {
        bail!("pkgutil --expand-full failed for `{file}`: {}", out.stderr.trim());
    }
    Ok(())
}

fn basename(name: &str) -> String {
    let no_query = name.split(['?', '#']).next().unwrap_or(name);
    no_query
        .rsplit('/')
        .next()
        .unwrap_or(no_query)
        .to_string()
}

fn untar<R: Read>(reader: &mut R, dest_dir: &Path) -> Result<()> {
    let mut ar = tar::Archive::new(reader);
    ar.unpack(dest_dir)
        .with_context(|| format!("unpacking tar into {}", dest_dir.display()))
}

fn unzip(bytes: &[u8], dest_dir: &Path) -> Result<()> {
    let cursor = std::io::Cursor::new(bytes);
    let mut zip = zip::ZipArchive::new(cursor).context("opening zip archive")?;
    for i in 0..zip.len() {
        let mut file = zip.by_index(i).context("reading zip entry")?;
        let Some(rel) = file.enclosed_name() else {
            // Skip entries with unsafe (absolute / traversing) paths.
            continue;
        };
        let out_path = dest_dir.join(rel);
        if file.is_dir() {
            std::fs::create_dir_all(&out_path)
                .with_context(|| format!("creating {}", out_path.display()))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let mut out = std::fs::File::create(&out_path)
            .with_context(|| format!("creating {}", out_path.display()))?;
        std::io::copy(&mut file, &mut out)
            .with_context(|| format!("writing {}", out_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(mode) = file.unix_mode() {
                let _ = std::fs::set_permissions(
                    &out_path,
                    std::fs::Permissions::from_mode(mode),
                );
            }
        }
    }
    Ok(())
}

/// Recursively collect regular files under `dir`.
pub fn collect_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d)
            .with_context(|| format!("reading dir {}", d.display()))?
        {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                out.push(entry.path());
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Make a file executable on unix (no-op elsewhere).
pub fn make_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path)
            .with_context(|| format!("stat {}", path.display()))?
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms)
            .with_context(|| format!("chmod {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn detect_formats() {
        assert_eq!(ArchiveFormat::detect("x.tar.gz"), ArchiveFormat::TarGz);
        assert_eq!(ArchiveFormat::detect("x.tgz"), ArchiveFormat::TarGz);
        assert_eq!(ArchiveFormat::detect("x.tar.xz"), ArchiveFormat::TarXz);
        assert_eq!(ArchiveFormat::detect("x.zip"), ArchiveFormat::Zip);
        assert_eq!(ArchiveFormat::detect("x.gz"), ArchiveFormat::Gz);
        assert_eq!(ArchiveFormat::detect("x.tar"), ArchiveFormat::Tar);
        assert_eq!(
            ArchiveFormat::detect("https://h/x-linux.tar.gz?token=1"),
            ArchiveFormat::TarGz
        );
        assert_eq!(ArchiveFormat::detect("plainbinary"), ArchiveFormat::Raw);
        assert_eq!(ArchiveFormat::detect("https://h/AWSCLIV2-2.44.0.pkg"), ArchiveFormat::Pkg);
        assert!(ArchiveFormat::Pkg.holds_tree());
    }

    #[test]
    fn pkg_off_macos_fails_clearly_without_running_anything() {
        let runner = crate::runner::MockRunner::new();
        let dir = tempfile::tempdir().unwrap();
        let err = extract_with(&runner, "linux", "https://h/AWSCLIV2-2.44.0.pkg", b"xar!", &dir.path().join("u"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("AWSCLIV2-2.44.0.pkg") && err.contains("only be expanded on macOS"), "{err}");
        assert!(runner.calls.borrow().is_empty());
    }

    #[test]
    fn pkg_on_macos_runs_pkgutil_expand_full_into_dest() {
        let runner = crate::runner::MockRunner::new();
        let calls = runner.calls_handle();
        let dir = tempfile::tempdir().unwrap();
        // An empty dest (a staging tempdir) is cleared for pkgutil, which creates it.
        let dest = dir.path().join("u");
        std::fs::create_dir(&dest).unwrap();
        // MockRunner has no canned response → its error surfaces after the call.
        assert!(extract_with(&runner, "darwin", "AWSCLIV2-2.44.0.pkg", b"xar!", &dest).is_err());
        let call = calls.borrow()[0].clone();
        assert_eq!(call.program, "pkgutil");
        assert_eq!(call.args[0], "--expand-full");
        assert!(call.args[1].ends_with(".pkg"), "{:?}", call.args);
        assert_eq!(call.args[2], dest.to_string_lossy());
        assert!(!dest.exists());
    }

    #[test]
    fn pkgutil_failure_reports_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("u");
        // The temp .pkg path is random, so answer every call with a failure.
        struct Failing;
        impl CommandRunner for Failing {
            fn run(&self, _: &str, _: &[&str], _: &[(&str, &str)]) -> Result<crate::runner::CommandOutput> {
                Ok(crate::runner::CommandOutput { status: 1, stdout: String::new(), stderr: "Error: bad xar\n".into() })
            }
            fn run_in(
                &self,
                _: &str,
                _: &[&str],
                _: &[(&str, &str)],
                _: &Path,
                _: std::time::Duration,
            ) -> Result<crate::runner::CommandOutput> {
                unreachable!()
            }
            fn run_interactive(&self, _: &str, _: &[&str]) -> Result<i32> {
                unreachable!()
            }
            fn which(&self, _: &str) -> bool {
                true
            }
        }
        let err = extract_with(&Failing, "darwin", "a.pkg", b"x", &dest).unwrap_err().to_string();
        assert!(err.contains("pkgutil --expand-full failed for `a.pkg`: Error: bad xar"), "{err}");
    }

    #[test]
    fn extract_targz_roundtrip() {
        // Build a tar.gz containing a single file "tool".
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let data = b"#!/bin/sh\necho hi\n";
            let mut header = tar::Header::new_gnu();
            header.set_path("tool").unwrap();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append(&header, &data[..]).unwrap();
            builder.finish().unwrap();
        }
        let mut gz = Vec::new();
        {
            let mut enc =
                flate2::write::GzEncoder::new(&mut gz, flate2::Compression::default());
            enc.write_all(&tar_bytes).unwrap();
            enc.finish().unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let files = extract_all(&crate::runner::MockRunner::new(), "linux", "bundle.tar.gz", &gz, dir.path()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_name().unwrap(), "tool");
        assert_eq!(std::fs::read(&files[0]).unwrap(), b"#!/bin/sh\necho hi\n");
    }

    #[test]
    fn extract_raw_binary() {
        let dir = tempfile::tempdir().unwrap();
        let files = extract_all(&crate::runner::MockRunner::new(), "linux", "rustup-init", b"ELF...", dir.path()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_name().unwrap(), "rustup-init");
    }

    #[test]
    fn extract_gz_single_file() {
        let mut gz = Vec::new();
        {
            let mut enc =
                flate2::write::GzEncoder::new(&mut gz, flate2::Compression::default());
            enc.write_all(b"payload").unwrap();
            enc.finish().unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let files = extract_all(&crate::runner::MockRunner::new(), "linux", "thing.gz", &gz, dir.path()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_name().unwrap(), "thing");
        assert_eq!(std::fs::read(&files[0]).unwrap(), b"payload");
    }
}
