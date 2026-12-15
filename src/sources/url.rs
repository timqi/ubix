//! The `url` source (§5.2, M6): download an archive/binary, extract, select the
//! wanted executable(s), atomically install into `install_dir`.
//!
//! A `url:` locator may be a FIXED URL or a URL TEMPLATE with
//! `{version}`/`{os}`/`{arch}` placeholders — a plain URL is just the degenerate
//! template. [`install`] auto-detects which via [`crate::sources::template::is_templated`]:
//! * templated → resolve version (pin / `version_source`) + render the URL via
//!   [`crate::sources::template::resolve_and_render`], then download.
//! * fixed → download the URL as-is. No `latest` concept; we record the content
//!   sha256 so a later change to the URL's bytes is detectable, and probe for a
//!   sidecar checksum.
//!
//! By default only the selected executables are copied into `install_dir`. With
//! `keep_tree` set, the named archive directory is kept intact under the tool's
//! tree dir (`<data_dir>/trees/<name>/<version>-<id>`) and the executables are
//! exposed as symlinks into it — for tools such as the AWS CLI whose binary
//! loads bundled runtime files (`libpython…so`) from beside itself. With
//! `keep_tree_auto` (aqua imports) the extracted archive decides: see
//! [`detect_tree`].

use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::archive;
use crate::config::ToolConfig;
use crate::engine::atomic_install;
use crate::http::HttpClient;
use crate::runner::CommandRunner;
use crate::sources::{parse_spec, template, InstallOutcome, SourceKind};

/// Select which extracted files to install and under what final names.
///
/// * `exes` (multi-entry) → pick each named file from the extracted set.
/// * else `exe`/default → pick the single named file (or the sole file).
///
/// Returns pairs of (source_path, final_name).
pub fn select_exes<'a>(
    extracted: &'a [PathBuf],
    exe: Option<&str>,
    exes: Option<&[String]>,
    default_name: &str,
) -> Result<Vec<(&'a PathBuf, String)>> {
    if let Some(names) = exes {
        if !names.is_empty() {
            let mut out = Vec::new();
            for want in names {
                let found = extracted
                    .iter()
                    .find(|p| p.file_name().map(|f| f == want.as_str()).unwrap_or(false))
                    .with_context(|| {
                        format!("`exes` entry `{want}` not found in extracted archive")
                    })?;
                out.push((found, want.clone()));
            }
            return Ok(out);
        }
    }

    // Single-exe path.
    let wanted = exe.unwrap_or(default_name);
    if let Some(found) = extracted
        .iter()
        .find(|p| p.file_name().map(|f| f == wanted).unwrap_or(false))
    {
        return Ok(vec![(found, wanted.to_string())]);
    }
    // Fall back to the sole extracted file, installed under the default name.
    match extracted.len() {
        1 => Ok(vec![(&extracted[0], default_name.to_string())]),
        0 => bail!("archive produced no files"),
        _ => bail!(
            "could not find `{wanted}` among {} extracted files; \
             set `exe` or `exes` to disambiguate",
            extracted.len()
        ),
    }
}

/// Install a `url` tool. This is the general (template-capable) flow — a fixed
/// URL is just the degenerate template with no placeholders: version resolution
/// and rendering are skipped, and the URL is fetched as-is. A templated locator
/// (placeholders / `version_source` / libc split) resolves a version and renders
/// the download URL via the `template` helpers first. `http` fetches the bytes;
/// extraction and atomic install happen locally. `default_name` is the tool key;
/// `trees_root` holds each tool's `keep_tree` dir (`<data_dir>/trees`).
pub fn install(
    tool: &ToolConfig,
    http: &dyn HttpClient,
    runner: &dyn CommandRunner,
    install_dir: &Path,
    trees_root: &Path,
    default_name: &str,
) -> Result<InstallOutcome> {
    let parsed = parse_spec(&tool.spec, SourceKind::Url)?;
    if parsed.source != SourceKind::Url {
        bail!("url source received non-url spec `{}`", tool.spec);
    }
    let templated = template::is_templated(&parsed.locator, tool);
    // `keep_tree` / `keep_tree_auto`: (layout, the tool's tree dir, links),
    // validated before any download. An explicit `keep_tree` wins. The tree dir
    // is named by the raw tool key, so a key that is not one plain path
    // component (`..`, `a/b`) is refused — or, for auto, just copied.
    let single_component = {
        let mut parts = Path::new(default_name).components();
        matches!((parts.next(), parts.next()), (Some(Component::Normal(_)), None))
    };
    let tree = match (tool.keep_tree.as_deref(), tool.keep_tree_auto) {
        (Some(keep), _) => {
            if !single_component {
                bail!("`keep_tree` needs a tool name that is a single path component (got `{default_name}`)");
            }
            Some((Some(keep), trees_root.join(default_name), tree_links(tool, default_name)?))
        }
        (None, Some(true)) if single_component => {
            Some((None, trees_root.join(default_name), tree_links(tool, default_name)?))
        }
        _ => None,
    };

    // Resolve the version + effective URL. Fixed URL → "url" sentinel, no render;
    // templated → delegate the resolve+render spine to the `template` helpers.
    let (installed_version, url) = if templated {
        template::resolve_and_render(tool, http, runner, &parsed.locator)?
    } else {
        ("url".to_string(), parsed.locator.clone())
    };

    crate::step!("downloading {url}");
    let bytes = http.get_bytes(&url).with_context(|| format!("downloading {url}"))?;
    let content_sha = sha256_hex(&bytes);

    // Checksum sidecar discovery (§8.8) for fixed URLs: a mismatch is fatal,
    // absence is non-fatal. A templated URL points at a generated path that
    // doesn't ship sidecars, so it's skipped there (matches prior behavior).
    if !templated {
        discover_and_verify(http, &url, &content_sha)?;
    }

    // Auto only applies to a tar/zip; a bare binary has no tree to keep.
    let tree = tree.filter(|(keep, ..)| {
        keep.is_some() || archive::ArchiveFormat::detect(&url).holds_tree()
    });
    let (install_paths, install_root) = if let Some((keep, tree_dir, wanted)) = tree {
        match keep {
            Some(keep) => {
                let paths = install_tree_from_bytes(
                    &url, &bytes, keep, &wanted, install_dir, &tree_dir, &installed_version,
                )?;
                (paths, Some(tree_dir))
            }
            None => install_auto_from_bytes(
                &url, &bytes, tool, &wanted, install_dir, &tree_dir, &installed_version, default_name,
            )?,
        }
    } else {
        let paths = install_from_bytes(
            &url,
            &bytes,
            install_dir,
            tool.exe.as_deref(),
            tool.exes.as_deref(),
            tool.rename.as_deref(),
            default_name,
        )?;
        // A tree left by a dropped `keep_tree` is retired by the caller once
        // state no longer names it (`sources::retire_replaced_tree`).
        (paths, None)
    };

    // resolved_asset: fixed → the full URL; templated → the rendered filename.
    let resolved_asset = if templated {
        let asset = url.split(['?', '#']).next().unwrap_or(&url);
        Some(asset.rsplit('/').next().unwrap_or(asset).to_string())
    } else {
        Some(url.clone())
    };

    Ok(InstallOutcome {
        installed_version,
        resolved_asset,
        install_paths,
        install_root,
        // Record the content sha256 so a change to the URL's bytes is detectable.
        sha256: Some(content_sha),
    })
}

/// Shared download-payload installer used by the `url` and `http` sources:
/// extract `bytes` (named by `name_hint`, e.g. the URL, for format detection),
/// select the wanted exe/exes, chmod +x, and atomically install into
/// `install_dir`. Returns the installed paths.
pub fn install_from_bytes(
    name_hint: &str,
    bytes: &[u8],
    install_dir: &Path,
    exe: Option<&str>,
    exes: Option<&[String]>,
    rename: Option<&str>,
    default_name: &str,
) -> Result<Vec<PathBuf>> {
    reject_rename_with_exes(rename, exes)?;

    let staging = tempfile::Builder::new()
        .prefix("ubix-dl-")
        .tempdir()
        .context("creating staging tempdir")?;
    let extracted = archive::extract_all(name_hint, bytes, staging.path())?;
    copy_selected(&extracted, install_dir, exe, exes, rename, default_name)
}

/// Copy the wanted exe/exes out of `extracted` (chmod +x, atomic install) into
/// `install_dir`. Returns the installed paths.
fn copy_selected(
    extracted: &[PathBuf],
    install_dir: &Path,
    exe: Option<&str>,
    exes: Option<&[String]>,
    rename: Option<&str>,
    default_name: &str,
) -> Result<Vec<PathBuf>> {
    // Select by `exe`/default name (NOT by `rename`), then apply `rename` to the
    // single-exe destination. Selecting by `rename` would look for an archive
    // entry that does not exist and, worse, install `exe`-selected files under
    // their original name (ignoring `rename` entirely).
    let mut selections = select_exes(extracted, exe, exes, default_name)?;
    if let Some(new_name) = rename {
        if let Some(first) = selections.first_mut() {
            first.1 = new_name.to_string();
        }
    }

    std::fs::create_dir_all(install_dir)
        .with_context(|| format!("creating {}", install_dir.display()))?;
    let mut install_paths = Vec::new();
    for (src, name) in selections {
        archive::make_executable(src)?;
        let dst = install_dir.join(&name);
        atomic_install(src, &dst)?;
        install_paths.push(dst);
    }
    Ok(install_paths)
}

/// `rename` renames the single installed exe; it is meaningless with the
/// multi-entry `exes` (which entry would it rename?), so reject that combo.
fn reject_rename_with_exes(rename: Option<&str>, exes: Option<&[String]>) -> Result<()> {
    if rename.is_some() && exes.is_some_and(|e| !e.is_empty()) {
        bail!("`rename` and `exes` cannot be combined (rename applies to a single exe only)");
    }
    Ok(())
}

/// `(path relative to the kept dir, link name in install_dir)` per `exe`/`exes`
/// entry of a `keep_tree` tool. Link names must be distinct: `bin/a` + `lib/a`
/// would silently collapse into one link.
fn tree_links(tool: &ToolConfig, default_name: &str) -> Result<Vec<(PathBuf, String)>> {
    let exes = tool.exes.as_deref().filter(|e| !e.is_empty());
    reject_rename_with_exes(tool.rename.as_deref(), exes)?;
    let wanted: Vec<(PathBuf, String)> = match exes {
        Some(names) => names
            .iter()
            .map(|n| link_entry(n, None))
            .collect::<Result<_>>()?,
        None => vec![link_entry(
            tool.exe.as_deref().unwrap_or(default_name),
            tool.rename.as_deref(),
        )?],
    };
    for (i, (_, link)) in wanted.iter().enumerate() {
        if wanted[..i].iter().any(|(_, l)| l == link) {
            bail!("two `exes` entries would both be linked as `{link}`");
        }
    }
    Ok(wanted)
}

/// `keep_tree` installer: extract `bytes` into a staging dir inside `tree_dir`,
/// check the kept directory `keep` exists, then [`publish_tree`] it. Returns
/// the links.
fn install_tree_from_bytes(
    name_hint: &str,
    bytes: &[u8],
    keep: &str,
    wanted: &[(PathBuf, String)],
    install_dir: &Path,
    tree_dir: &Path,
    version: &str,
) -> Result<Vec<PathBuf>> {
    let keep_rel = safe_relative(keep, "keep_tree")?;
    let (staging, unpacked) = stage_archive(name_hint, bytes, tree_dir)?;
    let kept = unpacked.join(&keep_rel);
    if !kept.is_dir() {
        bail!("`keep_tree` directory `{keep}` not found in the downloaded archive");
    }
    let what = format!("`keep_tree` directory `{keep}`");
    publish_tree(staging, &kept, wanted, &what, install_dir, tree_dir, version)
}

/// `keep_tree_auto` installer: extract into a staging dir inside `tree_dir`
/// and let [`detect_tree`] decide. A bundled runtime → publish the detected
/// root like `keep_tree` (returns the tree dir as `install_root`); otherwise
/// copy the exes exactly as a plain install would and drop the staging.
#[allow(clippy::too_many_arguments)]
fn install_auto_from_bytes(
    name_hint: &str,
    bytes: &[u8],
    tool: &ToolConfig,
    wanted: &[(PathBuf, String)],
    install_dir: &Path,
    tree_dir: &Path,
    version: &str,
    default_name: &str,
) -> Result<(Vec<PathBuf>, Option<PathBuf>)> {
    let (staging, unpacked) = stage_archive(name_hint, bytes, tree_dir)?;
    match detect_tree(&unpacked, wanted)? {
        Some(found) => {
            let shown = if found.root.as_os_str().is_empty() {
                ".".to_string()
            } else {
                found.root.display().to_string()
            };
            crate::step!("keeping archive dir `{shown}` ({})", found.reasons.join(", "));
            let kept = unpacked.join(&found.root);
            let what = format!("archive dir `{shown}`");
            let paths =
                publish_tree(staging, &kept, &found.links, &what, install_dir, tree_dir, version)?;
            Ok((paths, Some(tree_dir.to_path_buf())))
        }
        None => {
            let extracted = archive::collect_files(&unpacked)?;
            let paths = copy_selected(
                &extracted,
                install_dir,
                tool.exe.as_deref(),
                tool.exes.as_deref(),
                tool.rename.as_deref(),
                default_name,
            );
            drop(staging);
            // Only if nothing else (an earlier tree) lives there.
            let _ = std::fs::remove_dir(tree_dir).and_then(|()| match tree_dir.parent() {
                Some(trees_root) => std::fs::remove_dir(trees_root),
                None => Ok(()),
            });
            Ok((paths?, None))
        }
    }
}

/// Extract `bytes` into a fresh staging dir inside `tree_dir` (same
/// filesystem as the final tree, so publishing it is a rename). Returns the
/// staging guard and the unpack dir within it.
fn stage_archive(
    name_hint: &str,
    bytes: &[u8],
    tree_dir: &Path,
) -> Result<(tempfile::TempDir, PathBuf)> {
    std::fs::create_dir_all(tree_dir)
        .with_context(|| format!("creating {}", tree_dir.display()))?;
    let staging = tempfile::Builder::new()
        .prefix(STAGE_PREFIX)
        .tempdir_in(tree_dir)
        .with_context(|| format!("creating staging dir in {}", tree_dir.display()))?;
    let unpacked = staging.path().join("unpack");
    archive::extract_into(name_hint, bytes, &unpacked)?;
    Ok((staging, unpacked))
}

/// Publish `kept` (a dir inside `staging`, described by `what` in errors):
/// verify every `wanted` path exists under it, move it to
/// `tree_dir/<version>-<id>`, check each entry still resolves inside the moved
/// tree (an exe symlink pointing elsewhere is refused), then point a symlink
/// per executable in `install_dir` at it. A failure at any step leaves the
/// previous install working and removes the new tree. After success, trees
/// other than the new one and the one the links pointed at before (kept for
/// still-running processes) are pruned. Returns the links.
fn publish_tree(
    staging: tempfile::TempDir,
    kept: &Path,
    wanted: &[(PathBuf, String)],
    what: &str,
    install_dir: &Path,
    tree_dir: &Path,
    version: &str,
) -> Result<Vec<PathBuf>> {
    // Validate every executable before publishing anything.
    for (rel, _) in wanted {
        let path = kept.join(rel);
        if !path.is_file() {
            bail!("`{}` not found under {what}", rel.display());
        }
        archive::make_executable(&path)?;
    }

    let id = staging
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix(STAGE_PREFIX))
        .unwrap_or("0")
        .to_string();
    let final_dir = tree_dir.join(format!("{}-{id}", dir_safe(version)));
    if final_dir.exists() {
        bail!("tree directory {} already exists", final_dir.display());
    }
    std::fs::rename(kept, &final_dir).with_context(|| {
        format!("moving {} to {}", kept.display(), final_dir.display())
    })?;
    drop(staging); // the rest of the unpacked archive
    // Links must not depend on the cwd: make the target absolute.
    let final_dir = std::fs::canonicalize(&final_dir)
        .with_context(|| format!("resolving {}", final_dir.display()))?;
    // Only link what resolves inside the tree now that the rest is gone.
    for (rel, _) in wanted {
        let inside = std::fs::canonicalize(final_dir.join(rel))
            .is_ok_and(|p| p.starts_with(&final_dir) && p.is_file());
        if !inside {
            let _ = std::fs::remove_dir_all(&final_dir);
            bail!("`{}` does not resolve to a file inside {what}", rel.display());
        }
    }

    // The canonical tree dir, so link targets compare against it.
    let trees_root = final_dir.parent().unwrap_or(tree_dir).to_path_buf();
    // Trees the links use now: the previous generation, kept past this install.
    let previous: Vec<PathBuf> = wanted
        .iter()
        .filter_map(|(_, link)| tree_of_link(&install_dir.join(link), &trees_root))
        .collect();

    let published = std::fs::create_dir_all(install_dir)
        .with_context(|| format!("creating {}", install_dir.display()))
        .and_then(|()| publish_links(&final_dir, wanted, install_dir));
    match published {
        Ok(install_paths) => {
            let mut keep = previous;
            keep.push(final_dir);
            prune_trees(tree_dir, &keep);
            Ok(install_paths)
        }
        Err(e) => {
            // Every switched link was put back: the new tree is unused.
            let _ = std::fs::remove_dir_all(&final_dir);
            Err(e)
        }
    }
}

/// Directory names that hold a program's runtime rather than docs: native/JVM
/// libraries, helper executables, a PyInstaller one-dir bundle.
const RUNTIME_DIRS: &[&str] = &["lib", "lib64", "libexec", "_internal"];

/// A shared library by name: `*.so`, `*.so.<digits>…`, `*.dylib`, `*.dll`.
fn is_shared_lib(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".dylib") || lower.ends_with(".dll") {
        return true;
    }
    let mut parts = lower.split('.').skip(1); // skip the stem
    parts.by_ref().any(|p| p == "so")
        && parts.all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// What [`detect_tree`] decided to keep.
#[derive(Debug, PartialEq)]
struct DetectedTree {
    /// Archive-relative dir to keep (`""` = the whole archive).
    root: PathBuf,
    /// `(path relative to root, link name)` per wanted exe.
    links: Vec<(PathBuf, String)>,
    /// The signals that triggered keeping, for the progress line.
    reasons: Vec<String>,
}

/// Decide statically (nothing is executed, no `ldd`) whether an extracted
/// archive bundles a runtime its executables need. Each `wanted` entry
/// (`exe`/`exes`, matched as a path suffix — a bare name matches by basename,
/// shallowest then first in path order) must be found as a file or symlink,
/// else `None` (the plain copy then reports the miss or picks the sole file).
///
/// Signals, any one of which keeps a tree:
/// * a wanted exe is a symlink (it must resolve inside the archive);
/// * a shared library anywhere ([`is_shared_lib`]);
/// * a [`RUNTIME_DIRS`] directory anywhere.
///
/// No signal (a standalone binary plus README/LICENSE/completions/man) →
/// `None`: copy. Otherwise the root is the deepest directory containing each
/// exe's dir, each symlink target's dir, each library's dir and each runtime
/// dir's parent — so `pkg/bin/tool` + `pkg/lib/` keeps `pkg`, and aws-cli's
/// `aws/dist/{aws,libpython…so}` keeps `aws/dist` (not the `aws/install`
/// beside it).
fn detect_tree(unpacked: &Path, wanted: &[(PathBuf, String)]) -> Result<Option<DetectedTree>> {
    let entries = walk_tree(unpacked)?;
    let base = std::fs::canonicalize(unpacked)
        .with_context(|| format!("resolving {}", unpacked.display()))?;
    let parent = |p: &Path| p.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut anchors: Vec<PathBuf> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    let mut found: Vec<(PathBuf, String)> = Vec::new();

    for (want, link) in wanted {
        let pick = entries
            .iter()
            .filter(|(rel, kind)| *kind != EntryKind::Dir && rel.ends_with(want))
            .min_by_key(|(rel, _)| (rel.components().count(), rel.clone()));
        let Some((rel, kind)) = pick else {
            return Ok(None);
        };
        anchors.push(parent(rel));
        if *kind == EntryKind::Link {
            let target = std::fs::canonicalize(unpacked.join(rel))
                .ok()
                .and_then(|t| t.strip_prefix(&base).ok().map(Path::to_path_buf))
                .with_context(|| {
                    format!("`{}` is a symlink that does not resolve inside the archive", rel.display())
                })?;
            anchors.push(parent(&target));
            reasons.push(format!("`{}` is a symlink", rel.display()));
        }
        found.push((rel.clone(), link.clone()));
    }

    let (mut libs, mut dirs) = (Vec::new(), Vec::new());
    for (rel, kind) in &entries {
        let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        match kind {
            EntryKind::Dir if RUNTIME_DIRS.contains(&name) => {
                anchors.push(parent(rel));
                dirs.push(rel);
            }
            EntryKind::File | EntryKind::Link if is_shared_lib(name) => {
                anchors.push(parent(rel));
                libs.push(rel);
            }
            _ => {}
        }
    }
    for (label, hits) in [("shared library", &libs), ("runtime dir", &dirs)] {
        if let Some(first) = hits.first() {
            let more = match hits.len() - 1 {
                0 => String::new(),
                n => format!(" +{n} more"),
            };
            reasons.push(format!("{label} `{}`{more}", first.display()));
        }
    }
    if reasons.is_empty() {
        return Ok(None);
    }

    let mut root: Vec<Component> = anchors[0].components().collect();
    for a in &anchors[1..] {
        let n = root.iter().zip(a.components()).take_while(|(x, y)| **x == *y).count();
        root.truncate(n);
    }
    let root: PathBuf = root.into_iter().collect();
    let links = found
        .into_iter()
        .map(|(rel, link)| (rel.strip_prefix(&root).unwrap_or(&rel).to_path_buf(), link))
        .collect();
    Ok(Some(DetectedTree { root, links, reasons }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File,
    Link,
    Dir,
}

/// Every entry under `dir` (relative paths, sorted), symlinks reported as
/// such and never followed.
fn walk_tree(dir: &Path) -> Result<Vec<(PathBuf, EntryKind)>> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let abs = dir.join(&rel);
        for entry in std::fs::read_dir(&abs).with_context(|| format!("reading dir {}", abs.display()))? {
            let entry = entry?;
            let ft = entry.file_type()?;
            let child = rel.join(entry.file_name());
            let kind = if ft.is_symlink() {
                EntryKind::Link
            } else if ft.is_dir() {
                stack.push(child.clone());
                EntryKind::Dir
            } else {
                EntryKind::File
            };
            out.push((child, kind));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// The `trees_root/<entry>` dir a symlink at `link` points into, if any.
fn tree_of_link(link: &Path, trees_root: &Path) -> Option<PathBuf> {
    let target = std::fs::read_link(link).ok()?;
    let first = target.strip_prefix(trees_root).ok()?.components().next()?;
    Some(trees_root.join(first))
}

/// What a published link replaced, put back on rollback.
#[cfg(unix)]
enum Replaced {
    Nothing,
    Link(PathBuf),
    /// A regular file (a previously copied exe), saved as this hard link.
    File(PathBuf),
}

/// Point a symlink per `wanted` entry in `install_dir` into `tree`. Every link
/// is created under a temp name first (a failure there touches nothing), then
/// renamed into place, a replaced regular file first saved as a hard link. If
/// any step fails, the links already switched get back what they replaced.
#[cfg(unix)]
fn publish_links(
    tree: &Path,
    wanted: &[(PathBuf, String)],
    install_dir: &Path,
) -> Result<Vec<PathBuf>> {
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new(); // (temp link, dst)
    let drop_temps = |staged: &[(PathBuf, PathBuf)]| {
        for (tmp, _) in staged {
            let _ = std::fs::remove_file(tmp);
        }
    };
    for (rel, link) in wanted {
        let dst = install_dir.join(link);
        let tmp = temp_sibling(&dst, "ubix-link");
        let _ = std::fs::remove_file(&tmp);
        let target = tree.join(rel);
        if let Err(e) = std::os::unix::fs::symlink(&target, &tmp) {
            drop_temps(&staged);
            bail!("linking {} -> {}: {e}", tmp.display(), target.display());
        }
        staged.push((tmp, dst));
    }

    let mut switched: Vec<(&Path, Replaced)> = Vec::new();
    let rollback = |switched: &[(&Path, Replaced)]| {
        for (dst, replaced) in switched.iter().rev() {
            let _ = match replaced {
                Replaced::Nothing => std::fs::remove_file(dst).map_err(Into::into),
                Replaced::Link(target) => replace_with_symlink(target, dst),
                Replaced::File(saved) => std::fs::rename(saved, dst).map_err(Into::into),
            };
        }
    };
    for (i, (tmp, dst)) in staged.iter().enumerate() {
        let replaced = match dst.symlink_metadata() {
            Err(_) => Ok(Replaced::Nothing),
            Ok(m) if m.file_type().is_symlink() => {
                std::fs::read_link(dst).map(Replaced::Link)
            }
            Ok(_) => {
                let saved = temp_sibling(dst, "ubix-old");
                let _ = std::fs::remove_file(&saved);
                std::fs::hard_link(dst, &saved).map(|()| Replaced::File(saved))
            }
        };
        let switch = replaced.and_then(|r| match std::fs::rename(tmp, dst) {
            Ok(()) => Ok(r),
            Err(e) => {
                if let Replaced::File(saved) = &r {
                    let _ = std::fs::remove_file(saved);
                }
                Err(e)
            }
        });
        match switch {
            Ok(r) => switched.push((dst, r)),
            Err(e) => {
                drop_temps(&staged[i..]);
                rollback(&switched);
                bail!("installing link {}: {e}", dst.display());
            }
        }
    }
    for (_, replaced) in &switched {
        if let Replaced::File(saved) = replaced {
            let _ = std::fs::remove_file(saved);
        }
    }
    Ok(staged.into_iter().map(|(_, dst)| dst).collect())
}

#[cfg(not(unix))]
fn publish_links(
    _tree: &Path,
    _wanted: &[(PathBuf, String)],
    install_dir: &Path,
) -> Result<Vec<PathBuf>> {
    bail!("`keep_tree` needs symlinks, unsupported on this platform ({})", install_dir.display())
}

/// A hidden per-process sibling of `dst` (`.<name>.<tag>-<pid>`) for staging.
fn temp_sibling(dst: &Path, tag: &str) -> PathBuf {
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("link");
    dst.with_file_name(format!(".{name}.{tag}-{}", std::process::id()))
}

/// Roll a link back: atomically re-point `dst` at `target` via a temp sibling.
#[cfg(unix)]
fn replace_with_symlink(target: &Path, dst: &Path) -> Result<()> {
    let tmp = temp_sibling(dst, "ubix-link");
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp)
        .with_context(|| format!("linking {} -> {}", tmp.display(), target.display()))?;
    std::fs::rename(&tmp, dst).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        anyhow::anyhow!("installing link {}: {e}", dst.display())
    })
}

const STAGE_PREFIX: &str = ".ubix-stage-";

/// `(path relative to the kept dir, link name)` for one `exe`/`exes` entry. The
/// link is named after the path's last component unless `rename` is given.
fn link_entry(exe: &str, rename: Option<&str>) -> Result<(PathBuf, String)> {
    let rel = safe_relative(exe, "exe")?;
    let link = match rename {
        Some(r) => r.to_string(),
        None => rel
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| format!("`exe` entry `{exe}` names no file"))?
            .to_string(),
    };
    if link.is_empty() || link.contains('/') || link == "." || link == ".." {
        bail!("invalid executable link name `{link}`");
    }
    Ok((rel, link))
}

/// Parse an archive-relative path, rejecting absolute paths and `..` so a
/// config value can never reach outside the extracted archive. `.`/empty → "".
fn safe_relative(value: &str, field: &str) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for c in Path::new(value).components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => bail!("`{field}` must be a relative path inside the archive (got `{value}`)"),
        }
    }
    Ok(out)
}

/// A version string made safe as one directory-name component.
fn dir_safe(version: &str) -> String {
    let s: String = version
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-+".contains(c) { c } else { '_' })
        .collect();
    let s = s.trim_start_matches('.');
    if s.is_empty() { "v".to_string() } else { s.to_string() }
}

/// Remove every entry of `tree_dir` except `keep` (older versions, stale
/// staging dirs). Best-effort: a leftover only costs disk space.
fn prune_trees(tree_dir: &Path, keep: &[PathBuf]) {
    let Ok(entries) = std::fs::read_dir(tree_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if std::fs::canonicalize(&path).is_ok_and(|p| keep.contains(&p)) {
            continue;
        }
        let res = if entry.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(e) = res {
            crate::step!("warning: could not remove old tree {}: {e}", path.display());
        }
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

/// Try the sidecar checksum files for `url` (§8.8). Returns `Ok(Some)` if a
/// sidecar was found and verified, `Ok(None)` if none was found, `Err` on a
/// mismatch. Only the per-asset sidecars are attempted for a raw URL (there is
/// no release "asset list" to scan for combined files).
fn discover_and_verify(
    http: &dyn HttpClient,
    url: &str,
    computed_sha: &str,
) -> Result<Option<()>> {
    let asset = url.split(['?', '#']).next().unwrap_or(url);
    let base = asset.rsplit('/').next().unwrap_or(asset);
    let dir = asset.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    // Try each candidate sidecar in §8.8 priority order. Per-asset sidecars live
    // next to the asset (`<asset>.sha256`); combined files live in the same dir.
    for candidate in crate::checksum::candidate_names(base) {
        let sidecar_url = if let Some(suffix) = candidate.strip_prefix(base) {
            // Per-asset sidecar (`<asset>.sha256`) — attach to the full URL.
            format!("{asset}{suffix}")
        } else if dir.is_empty() {
            candidate.clone()
        } else {
            format!("{dir}/{candidate}")
        };
        let Ok(body) = http.get_text(&sidecar_url) else {
            continue;
        };
        if let Some(expected) = crate::checksum::extract_for_asset(&body, base) {
            crate::checksum::verify(&expected, computed_sha)
                .with_context(|| format!("verifying {url} against {sidecar_url}"))?;
            return Ok(Some(()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_file(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, name.as_bytes()).unwrap();
        p
    }

    #[test]
    fn select_single_by_exe() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_file(dir.path(), "tool");
        let b = write_file(dir.path(), "readme");
        let files = vec![a.clone(), b];
        let sel = select_exes(&files, Some("tool"), None, "tool").unwrap();
        assert_eq!(sel.len(), 1);
        assert_eq!(*sel[0].0, a);
        assert_eq!(sel[0].1, "tool");
    }

    #[test]
    fn select_sole_file_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_file(dir.path(), "weird-name");
        let files = vec![a.clone()];
        let sel = select_exes(&files, None, None, "mytool").unwrap();
        assert_eq!(*sel[0].0, a);
        assert_eq!(sel[0].1, "mytool");
    }

    #[test]
    fn select_multi_exes() {
        let dir = tempfile::tempdir().unwrap();
        let uv = write_file(dir.path(), "uv");
        let uvx = write_file(dir.path(), "uvx");
        let other = write_file(dir.path(), "LICENSE");
        let files = vec![uv.clone(), uvx.clone(), other];
        let sel = select_exes(
            &files,
            None,
            Some(&["uv".to_string(), "uvx".to_string()]),
            "uv",
        )
        .unwrap();
        assert_eq!(sel.len(), 2);
        assert_eq!(sel[0].1, "uv");
        assert_eq!(sel[1].1, "uvx");
    }

    #[test]
    fn select_missing_exes_entry_errors() {
        let dir = tempfile::tempdir().unwrap();
        let uv = write_file(dir.path(), "uv");
        let files = vec![uv];
        let err = select_exes(&files, None, Some(&["uvx".to_string()]), "uv").unwrap_err();
        assert!(err.to_string().contains("uvx"), "{err}");
    }

    #[test]
    fn select_ambiguous_multi_errors() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_file(dir.path(), "a");
        let b = write_file(dir.path(), "b");
        let files = vec![a, b];
        let err = select_exes(&files, Some("missing"), None, "missing").unwrap_err();
        assert!(err.to_string().contains("disambiguate"), "{err}");
    }

    #[test]
    fn install_verifies_matching_sidecar_checksum() {
        use crate::http::MockHttp;
        let url = "https://example.com/rawtool";
        let payload = b"raw-binary-bytes";
        let sha = sha256_hex(payload);
        let http = MockHttp::new()
            .with_bytes(url, payload.to_vec())
            .with_text(&format!("{url}.sha256"), &format!("{sha}  rawtool\n"));
        let dir = tempfile::tempdir().unwrap();
        let tool = ToolConfig::from_spec(format!("url:{url}"));
        let out = install(&tool, &http, &crate::runner::MockRunner::new(), dir.path(), &dir.path().join("trees"), "rawtool").unwrap();
        assert_eq!(out.sha256.as_deref(), Some(sha.as_str()));
    }

    #[test]
    fn install_rejects_mismatched_sidecar_checksum() {
        use crate::http::MockHttp;
        let url = "https://example.com/rawtool";
        let payload = b"raw-binary-bytes";
        let bad = "0".repeat(64);
        let http = MockHttp::new()
            .with_bytes(url, payload.to_vec())
            .with_text(&format!("{url}.sha256"), &format!("{bad}  rawtool\n"));
        let dir = tempfile::tempdir().unwrap();
        let tool = ToolConfig::from_spec(format!("url:{url}"));
        let err = install(&tool, &http, &crate::runner::MockRunner::new(), dir.path(), &dir.path().join("trees"), "rawtool").unwrap_err();
        assert!(err.to_string().contains("verifying"), "{err}");
    }

    #[test]
    fn install_applies_rename_to_selected_exe() {
        use crate::http::MockHttp;
        // Archive contains a binary named "tool"; exe selects it, rename sets the
        // installed name to "mytool" (previously rename was ignored for exe).
        let mut tar_bytes = Vec::new();
        {
            let mut b = tar::Builder::new(&mut tar_bytes);
            let data = b"payload";
            let mut h = tar::Header::new_gnu();
            h.set_path("tool").unwrap();
            h.set_size(data.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            b.append(&h, &data[..]).unwrap();
            b.finish().unwrap();
        }
        let mut gz = Vec::new();
        {
            let mut e = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::default());
            e.write_all(&tar_bytes).unwrap();
            e.finish().unwrap();
        }
        let url = "https://example.com/pkg.tar.gz";
        let http = MockHttp::new().with_bytes(url, gz);
        let dir = tempfile::tempdir().unwrap();
        let mut tool = ToolConfig::from_spec(format!("url:{url}"));
        tool.exe = Some("tool".into());
        tool.rename = Some("mytool".into());
        let out = install(&tool, &http, &crate::runner::MockRunner::new(), dir.path(), &dir.path().join("trees"), "default").unwrap();
        assert_eq!(out.install_paths, vec![dir.path().join("mytool")]);
        assert!(dir.path().join("mytool").is_file());
    }

    #[test]
    fn install_from_bytes_rejects_rename_with_exes() {
        let dir = tempfile::tempdir().unwrap();
        let err = install_from_bytes(
            "x.tar.gz",
            b"not-used-before-guard",
            dir.path(),
            None,
            Some(&["a".to_string(), "b".to_string()]),
            Some("nope"),
            "default",
        )
        .unwrap_err();
        assert!(err.to_string().contains("cannot be combined"), "{err}");
    }

    #[test]
    fn install_downloads_extracts_and_records_sha() {
        use crate::http::MockHttp;
        // Build a tar.gz with a single "tool" binary.
        let mut tar_bytes = Vec::new();
        {
            let mut b = tar::Builder::new(&mut tar_bytes);
            let data = b"binary-payload";
            let mut h = tar::Header::new_gnu();
            h.set_path("tool").unwrap();
            h.set_size(data.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            b.append(&h, &data[..]).unwrap();
            b.finish().unwrap();
        }
        let mut gz = Vec::new();
        {
            let mut e = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::default());
            e.write_all(&tar_bytes).unwrap();
            e.finish().unwrap();
        }
        let url = "https://example.com/tool-linux.tar.gz";
        let http = MockHttp::new().with_bytes(url, gz.clone());
        let install_dir = tempfile::tempdir().unwrap();

        let tool = ToolConfig::from_spec(format!("url:{url}"));
        let out = install(&tool, &http, &crate::runner::MockRunner::new(), install_dir.path(), &install_dir.path().join("trees"), "tool").unwrap();
        assert_eq!(out.install_paths.len(), 1);
        assert!(out.install_paths[0].is_file());
        assert_eq!(out.installed_version, "url");
        // Content sha256 recorded = sha of the downloaded gz bytes.
        assert_eq!(out.sha256.as_deref(), Some(sha256_hex(&gz).as_str()));
    }

    // ---- keep_tree ----

    fn targz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar_bytes = Vec::new();
        {
            let mut b = tar::Builder::new(&mut tar_bytes);
            for (path, data) in entries {
                let mut h = tar::Header::new_gnu();
                h.set_path(path).unwrap();
                h.set_size(data.len() as u64);
                h.set_mode(0o644);
                h.set_cksum();
                b.append(&h, *data).unwrap();
            }
            b.finish().unwrap();
        }
        let mut gz = Vec::new();
        let mut e = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::default());
        e.write_all(&tar_bytes).unwrap();
        e.finish().unwrap();
        gz
    }

    /// The aws-cli layout: binaries next to the bundled runtime they load.
    fn aws_archive(version: &[u8]) -> Vec<u8> {
        targz(&[
            ("aws/install", b"installer"),
            ("aws/dist/aws", version),
            ("aws/dist/aws_completer", b"completer"),
            ("aws/dist/libpython3.14.so.1.0", b"runtime"),
            ("aws/dist/awscli/data/ac.index", b"index"),
        ])
    }

    fn aws_tool(version: &str) -> ToolConfig {
        let mut tool = ToolConfig::from_spec("url:https://example.com/awscli-{version}.tar.gz");
        tool.version = Some(version.into());
        tool.keep_tree = Some("aws/dist".into());
        tool.exes = Some(vec!["aws".into(), "aws_completer".into()]);
        tool
    }

    fn entries(dir: &Path) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        v.sort();
        v
    }

    struct Env {
        _root: tempfile::TempDir,
        bin: PathBuf,
        trees: PathBuf,
    }

    fn env() -> Env {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        let trees = root.path().join("data").join("trees").join("aws-cli");
        Env { _root: root, bin, trees }
    }

    fn install_aws(env: &Env, tool: &ToolConfig, http: &crate::http::MockHttp) -> Result<InstallOutcome> {
        let trees_root = env.trees.parent().unwrap();
        install(tool, http, &crate::runner::MockRunner::new(), &env.bin, trees_root, "aws-cli")
    }

    #[test]
    fn keep_tree_keeps_runtime_dir_and_links_exes() {
        use crate::http::MockHttp;
        let env = env();
        let http = MockHttp::new().with_bytes("https://example.com/awscli-2.44.0.tar.gz", aws_archive(b"v2.44.0"));
        let out = install_aws(&env, &aws_tool("2.44.0"), &http).unwrap();

        assert_eq!(out.install_paths, vec![env.bin.join("aws"), env.bin.join("aws_completer")]);
        assert_eq!(out.install_root.as_deref(), Some(env.trees.as_path()));
        assert_eq!(out.installed_version, "2.44.0");
        // Exactly one tree (staging cleaned up), holding the whole kept dir only.
        let trees = entries(&env.trees);
        assert_eq!(trees.len(), 1, "{trees:?}");
        let tree = std::fs::canonicalize(&trees[0]).unwrap();
        assert!(tree.file_name().unwrap().to_str().unwrap().starts_with("2.44.0-"));
        assert!(tree.join("libpython3.14.so.1.0").is_file());
        assert!(tree.join("awscli/data/ac.index").is_file());
        assert!(!tree.join("install").exists() && !tree.join("aws").join("install").exists());
        for (link, file) in [("aws", "aws"), ("aws_completer", "aws_completer")] {
            let p = env.bin.join(link);
            assert!(p.symlink_metadata().unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read_link(&p).unwrap(), tree.join(file));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(env.bin.join("aws")).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111);
        }
        assert_eq!(std::fs::read(env.bin.join("aws")).unwrap(), b"v2.44.0");
    }

    #[test]
    fn keep_tree_upgrade_swaps_links_and_keeps_one_previous_tree() {
        use crate::http::MockHttp;
        let env = env();
        let http = MockHttp::new()
            .with_bytes("https://example.com/awscli-2.43.6.tar.gz", aws_archive(b"oldest"))
            .with_bytes("https://example.com/awscli-2.43.7.tar.gz", aws_archive(b"old"))
            .with_bytes("https://example.com/awscli-2.44.0.tar.gz", aws_archive(b"new"));
        let names = |env: &Env| -> Vec<String> {
            entries(&env.trees)
                .iter()
                .map(|p| p.file_name().unwrap().to_str().unwrap().split('-').next().unwrap().to_string())
                .collect()
        };
        install_aws(&env, &aws_tool("2.43.6"), &http).unwrap();
        install_aws(&env, &aws_tool("2.43.7"), &http).unwrap();
        // The previous tree survives one upgrade (a running `aws` keeps its
        // runtime files); the links already point at the new one.
        assert_eq!(names(&env), ["2.43.6", "2.43.7"]);
        assert_eq!(std::fs::read(env.bin.join("aws")).unwrap(), b"old");
        install_aws(&env, &aws_tool("2.44.0"), &http).unwrap();
        assert_eq!(names(&env), ["2.43.7", "2.44.0"]);
        assert_eq!(std::fs::read(env.bin.join("aws")).unwrap(), b"new");
        // Reinstalling the same version lands in a fresh tree; 2.43.7 goes.
        install_aws(&env, &aws_tool("2.44.0"), &http).unwrap();
        assert_eq!(names(&env), ["2.44.0", "2.44.0"]);
        assert_eq!(std::fs::read(env.bin.join("aws_completer")).unwrap(), b"completer");
    }

    #[test]
    fn keep_tree_link_failure_rolls_back_and_drops_new_tree() {
        use crate::http::MockHttp;
        let env = env();
        let http = MockHttp::new()
            .with_bytes("https://example.com/awscli-2.43.7.tar.gz", aws_archive(b"old"))
            .with_bytes("https://example.com/awscli-2.44.0.tar.gz", aws_archive(b"new"));
        // First install: `aws` links, then `aws_completer` can't (a non-empty
        // dir is in the way) → the `aws` link and the new tree are removed.
        std::fs::create_dir_all(env.bin.join("aws_completer/x")).unwrap();
        let err = install_aws(&env, &aws_tool("2.43.7"), &http).unwrap_err();
        assert!(err.to_string().contains("installing link"), "{err}");
        assert!(env.bin.join("aws").symlink_metadata().is_err());
        assert_eq!(entries(&env.trees), Vec::<PathBuf>::new());
        assert_eq!(entries(&env.bin), vec![env.bin.join("aws_completer")], "no temp links");

        // Upgrade: the switched `aws` link goes back to the old tree.
        std::fs::remove_dir_all(env.bin.join("aws_completer")).unwrap();
        install_aws(&env, &aws_tool("2.43.7"), &http).unwrap();
        let before = entries(&env.trees);
        std::fs::remove_file(env.bin.join("aws_completer")).unwrap();
        std::fs::create_dir_all(env.bin.join("aws_completer/x")).unwrap();
        install_aws(&env, &aws_tool("2.44.0"), &http).unwrap_err();
        assert_eq!(std::fs::read(env.bin.join("aws")).unwrap(), b"old");
        assert_eq!(entries(&env.trees), before);
    }

    #[test]
    fn keep_tree_link_failure_restores_copied_files() {
        use crate::http::MockHttp;
        let env = env();
        let http = MockHttp::new().with_bytes("https://example.com/awscli-2.44.0.tar.gz", aws_archive(b"new"));
        // A plain install's copied `aws`, then `aws_completer` blocked: the
        // copied file comes back (no new tree left without a state record).
        std::fs::create_dir_all(env.bin.join("aws_completer/x")).unwrap();
        std::fs::write(env.bin.join("aws"), b"copied").unwrap();
        install_aws(&env, &aws_tool("2.44.0"), &http).unwrap_err();
        let meta = env.bin.join("aws").symlink_metadata().unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(std::fs::read(env.bin.join("aws")).unwrap(), b"copied");
        assert_eq!(entries(&env.trees), Vec::<PathBuf>::new());
        let mut bin = entries(&env.bin);
        bin.sort();
        assert_eq!(bin, vec![env.bin.join("aws"), env.bin.join("aws_completer")], "no temp files");
        // Unblocked, the copy is replaced by a link and its backup is gone.
        std::fs::remove_dir_all(env.bin.join("aws_completer")).unwrap();
        install_aws(&env, &aws_tool("2.44.0"), &http).unwrap();
        assert!(env.bin.join("aws").symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(entries(&env.bin).len(), 2, "no backups left");
    }

    #[test]
    fn keep_tree_rejects_duplicate_link_names() {
        use crate::http::MockHttp;
        let env = env();
        let http = MockHttp::new().with_bytes("https://example.com/awscli-1.tar.gz", aws_archive(b"x"));
        let mut tool = aws_tool("1");
        tool.exes = Some(vec!["aws".into(), "sub/aws".into()]);
        let err = install_aws(&env, &tool, &http).unwrap_err();
        assert!(err.to_string().contains("both be linked as `aws`"), "{err}");
    }

    #[test]
    fn keep_tree_rejects_tool_name_outside_tree_dir() {
        use crate::http::MockHttp;
        let root = tempfile::tempdir().unwrap();
        let trees = root.path().join("data").join("trees");
        let http = MockHttp::new().with_bytes("https://example.com/awscli-1.tar.gz", aws_archive(b"x"));
        let runner = crate::runner::MockRunner::new();
        let bin = root.path().join("bin");
        // `<data>/trees/..` would be the data dir itself.
        for name in ["..", "a/b", ""] {
            let err = install(&aws_tool("1"), &http, &runner, &bin, &trees, name).unwrap_err();
            assert!(err.to_string().contains("single path component"), "{name}: {err}");
        }
        assert!(!root.path().join("data").exists());
    }

    #[test]
    fn keep_tree_failure_leaves_previous_install_working() {
        use crate::http::MockHttp;
        let env = env();
        let broken = targz(&[("aws/dist/aws", b"broken")]); // no aws_completer
        let http = MockHttp::new()
            .with_bytes("https://example.com/awscli-2.43.7.tar.gz", aws_archive(b"old"))
            .with_bytes("https://example.com/awscli-2.44.0.tar.gz", broken)
            .with_bytes("https://example.com/awscli-2.45.0.tar.gz", targz(&[("other/aws", b"x")]));
        install_aws(&env, &aws_tool("2.43.7"), &http).unwrap();
        let before = entries(&env.trees);

        let err = install_aws(&env, &aws_tool("2.44.0"), &http).unwrap_err();
        assert!(err.to_string().contains("aws_completer"), "{err}");
        let err = install_aws(&env, &aws_tool("2.45.0"), &http).unwrap_err();
        assert!(err.to_string().contains("`keep_tree` directory `aws/dist` not found"), "{err}");

        // Old tree and links untouched; no staging dirs left behind.
        assert_eq!(entries(&env.trees), before);
        assert_eq!(std::fs::read(env.bin.join("aws")).unwrap(), b"old");
        assert_eq!(std::fs::read(env.bin.join("aws_completer")).unwrap(), b"completer");
    }

    #[test]
    fn keep_tree_rejects_paths_outside_archive() {
        use crate::http::MockHttp;
        let env = env();
        let http = MockHttp::new().with_bytes("https://example.com/awscli-1.tar.gz", aws_archive(b"x"));
        let mut tool = aws_tool("1");
        tool.keep_tree = Some("../escape".into());
        let err = install_aws(&env, &tool, &http).unwrap_err();
        assert!(err.to_string().contains("relative path inside the archive"), "{err}");
        let mut tool = aws_tool("1");
        tool.exes = Some(vec!["/etc/passwd".into()]);
        assert!(install_aws(&env, &tool, &http).is_err());
        assert!(!env.bin.exists(), "nothing published");
    }

    #[test]
    fn keep_tree_single_exe_rename_and_zip_archive() {
        use crate::http::MockHttp;
        // A zip (the real aws-cli format) with a nested exe path and rename.
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default().unix_permissions(0o644);
            z.start_file("pkg/bin/tool", opts).unwrap();
            z.write_all(b"tool").unwrap();
            z.start_file("pkg/lib/libx.so", opts).unwrap();
            z.write_all(b"lib").unwrap();
            z.finish().unwrap();
        }
        let url = "https://example.com/pkg.zip";
        let http = MockHttp::new().with_bytes(url, buf.into_inner());
        let env = env();
        let mut tool = ToolConfig::from_spec(format!("url:{url}"));
        tool.keep_tree = Some("pkg".into());
        tool.exe = Some("bin/tool".into());
        tool.rename = Some("mytool".into());
        let out = install_aws(&env, &tool, &http).unwrap();
        assert_eq!(out.install_paths, vec![env.bin.join("mytool")]);
        assert_eq!(out.installed_version, "url");
        let target = std::fs::read_link(env.bin.join("mytool")).unwrap();
        assert!(target.ends_with("bin/tool"), "{target:?}");
        assert!(target.parent().unwrap().parent().unwrap().join("lib/libx.so").is_file());
    }

    #[test]
    fn dropping_keep_tree_retires_tree_and_its_untracked_links() {
        use crate::http::MockHttp;
        let env = env();
        let http = MockHttp::new().with_bytes("https://example.com/awscli-2.44.0.tar.gz", aws_archive(b"v"));
        let record = |out: InstallOutcome| crate::state::ToolRecord {
            source: "url".into(),
            installed_version: out.installed_version,
            install_paths: out.install_paths,
            install_root: out.install_root,
            ..Default::default()
        };
        let old = record(install_aws(&env, &aws_tool("2.44.0"), &http).unwrap());
        // Plain install that also drops `aws_completer` from `exes`.
        let mut plain = aws_tool("2.44.0");
        plain.keep_tree = None;
        plain.exes = Some(vec!["aws".into()]);
        let new = record(install_aws(&env, &plain, &http).unwrap());
        assert_eq!(new.install_root, None);
        // Plain copies replace the links (not written through them).
        assert!(env.bin.join("aws").symlink_metadata().unwrap().file_type().is_file());
        // An unrelated link in install_dir is not ours to touch.
        let other = env.bin.join("other");
        std::os::unix::fs::symlink(env.bin.join("aws"), &other).unwrap();

        crate::sources::retire_replaced_tree(Some(&old), &new);
        assert!(!env.trees.exists(), "tree retired");
        assert!(env.bin.join("aws_completer").symlink_metadata().is_err(), "dangling link left");
        assert_eq!(std::fs::read(env.bin.join("aws")).unwrap(), b"v");
        assert!(other.symlink_metadata().is_ok());

        // Same root kept (keep_tree stays, `exes` shrinks): only the link goes.
        let old = record(install_aws(&env, &aws_tool("2.44.0"), &http).unwrap());
        let mut fewer = aws_tool("2.44.0");
        fewer.exes = Some(vec!["aws".into()]);
        let new = record(install_aws(&env, &fewer, &http).unwrap());
        crate::sources::retire_replaced_tree(Some(&old), &new);
        assert!(env.bin.join("aws_completer").symlink_metadata().is_err());
        assert_eq!(std::fs::read(env.bin.join("aws")).unwrap(), b"v");
        assert!(env.trees.is_dir());
    }

    // ---- keep_tree_auto ----

    /// A tar.gz of `(path, Some(data))` files and `(path, None)` → symlink to
    /// `link_target` entries.
    fn targz_with_links(files: &[(&str, &[u8])], links: &[(&str, &str)]) -> Vec<u8> {
        let mut tar_bytes = Vec::new();
        {
            let mut b = tar::Builder::new(&mut tar_bytes);
            for (path, data) in files {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_mode(0o755);
                h.set_cksum();
                b.append_data(&mut h, path, *data).unwrap();
            }
            for (path, target) in links {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_size(0);
                h.set_mode(0o777);
                b.append_link(&mut h, path, target).unwrap();
            }
            b.finish().unwrap();
        }
        let mut gz = Vec::new();
        let mut e = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::default());
        e.write_all(&tar_bytes).unwrap();
        e.finish().unwrap();
        gz
    }

    /// A templated tool with `keep_tree_auto` and these exes.
    fn auto_tool(url: &str, exes: &[&str]) -> ToolConfig {
        let mut tool = ToolConfig::from_spec(format!("url:{url}"));
        tool.keep_tree_auto = Some(true);
        match exes {
            [one] => tool.exe = Some(one.to_string()),
            many => tool.exes = Some(many.iter().map(|s| s.to_string()).collect()),
        }
        tool
    }

    fn only_tree(env: &Env) -> PathBuf {
        let trees = entries(&env.trees);
        assert_eq!(trees.len(), 1, "{trees:?}");
        std::fs::canonicalize(&trees[0]).unwrap()
    }

    #[test]
    fn auto_keeps_aws_dist_from_bundled_libpython() {
        use crate::http::MockHttp;
        // The aws-cli shape with basename exes (what the aqua import writes): no
        // `keep_tree`, the libpython beside `aws` selects `aws/dist`.
        let url = "https://example.com/awscli.tar.gz";
        let http = MockHttp::new().with_bytes(url, aws_archive(b"aws-v2"));
        let env = env();
        let out = install_aws(&env, &auto_tool(url, &["aws", "aws_completer"]), &http).unwrap();
        assert_eq!(out.install_root.as_deref(), Some(env.trees.as_path()));
        assert_eq!(out.install_paths, vec![env.bin.join("aws"), env.bin.join("aws_completer")]);
        let tree = only_tree(&env);
        assert!(tree.join("libpython3.14.so.1.0").is_file());
        assert!(tree.join("awscli/data/ac.index").is_file());
        assert!(!tree.join("install").exists(), "the installer beside dist is not kept");
        assert_eq!(std::fs::read_link(env.bin.join("aws")).unwrap(), tree.join("aws"));
        assert_eq!(std::fs::read(env.bin.join("aws")).unwrap(), b"aws-v2");
    }

    #[test]
    fn auto_keeps_common_root_for_sibling_resource_dirs() {
        use crate::http::MockHttp;
        let env = env();
        // pkg/bin/tool needs pkg/lib (no shared lib, just the runtime dir).
        let url = "https://example.com/pkg.tar.gz";
        let http = MockHttp::new().with_bytes(
            url,
            targz(&[("pkg/bin/tool", b"tool"), ("pkg/lib/tool.jar", b"jar"), ("pkg/README.md", b"r")]),
        );
        install_aws(&env, &auto_tool(url, &["tool"]), &http).unwrap();
        let tree = only_tree(&env);
        assert_eq!(std::fs::read_link(env.bin.join("tool")).unwrap(), tree.join("bin/tool"));
        assert!(tree.join("lib/tool.jar").is_file());

        // An exe symlinked into libexec/: the root covers link and target.
        let env = self::env(); // `env` is shadowed above
        let url = "https://example.com/linked.tar.gz";
        let http = MockHttp::new().with_bytes(
            url,
            targz_with_links(
                &[("pkg/libexec/real-tool", b"real"), ("pkg/share/data.txt", b"d")],
                &[("pkg/bin/tool", "../libexec/real-tool")],
            ),
        );
        install_aws(&env, &auto_tool(url, &["tool"]), &http).unwrap();
        let tree = only_tree(&env);
        assert_eq!(std::fs::read_link(env.bin.join("tool")).unwrap(), tree.join("bin/tool"));
        assert_eq!(std::fs::read(env.bin.join("tool")).unwrap(), b"real");
        assert!(tree.join("share/data.txt").is_file());
    }

    #[test]
    fn auto_copies_standalone_binary_with_docs() {
        use crate::http::MockHttp;
        let env = env();
        let url = "https://example.com/tool.tar.gz";
        let http = MockHttp::new().with_bytes(
            url,
            targz(&[
                ("tool-1.0/tool", b"tool"),
                ("tool-1.0/LICENSE", b"l"),
                ("tool-1.0/README.md", b"r"),
                ("tool-1.0/completions/tool.bash", b"c"),
                ("tool-1.0/doc/tool.1", b"m"),
            ]),
        );
        let out = install_aws(&env, &auto_tool(url, &["tool"]), &http).unwrap();
        assert_eq!(out.install_root, None);
        assert_eq!(out.install_paths, vec![env.bin.join("tool")]);
        assert!(env.bin.join("tool").symlink_metadata().unwrap().file_type().is_file());
        assert_eq!(std::fs::read(env.bin.join("tool")).unwrap(), b"tool");
        assert!(!env.trees.exists() && !env.trees.parent().unwrap().exists(), "no tree dir left");
    }

    #[test]
    fn explicit_keep_tree_wins_and_plain_url_still_copies() {
        use crate::http::MockHttp;
        let url = "https://example.com/pkg.tar.gz";
        let bytes = targz(&[("pkg/bin/tool", b"tool"), ("pkg/bin/libx.so", b"x"), ("pkg/etc/conf", b"c")]);
        let http = MockHttp::new().with_bytes(url, bytes);
        // Auto alone would keep `pkg/bin`; the explicit dir is used instead.
        let env = env();
        let mut tool = auto_tool(url, &["bin/tool"]);
        tool.keep_tree = Some("pkg".into());
        install_aws(&env, &tool, &http).unwrap();
        assert!(only_tree(&env).join("etc/conf").is_file());

        // A hand-written url config (no marker) copies, libraries or not.
        let env = self::env();
        let mut plain = auto_tool(url, &["tool"]);
        plain.keep_tree_auto = None;
        let out = install_aws(&env, &plain, &http).unwrap();
        assert_eq!(out.install_root, None);
        assert!(env.bin.join("tool").symlink_metadata().unwrap().file_type().is_file());
        assert!(!env.trees.exists());

        // A bare binary download is never a tree, marker or not.
        let env = self::env();
        let raw = "https://example.com/rawtool";
        let http = MockHttp::new().with_bytes(raw, b"raw".to_vec());
        let out = install_aws(&env, &auto_tool(raw, &["rawtool"]), &http).unwrap();
        assert_eq!(out.install_root, None);
        assert!(env.bin.join("rawtool").is_file());
    }

    #[test]
    fn auto_refuses_exe_symlink_leaving_the_archive() {
        use crate::http::MockHttp;
        let env = env();
        let url = "https://example.com/bad.tar.gz";
        let http = MockHttp::new().with_bytes(
            url,
            targz_with_links(&[("pkg/README", b"r")], &[("pkg/tool", "/bin/sh")]),
        );
        let err = install_aws(&env, &auto_tool(url, &["tool"]), &http).unwrap_err();
        assert!(err.to_string().contains("does not resolve inside the archive"), "{err}");
        assert!(!env.bin.exists(), "nothing published");
    }

    #[test]
    fn shared_library_names() {
        for yes in ["libpython3.14.so.1.0", "libx.so", "_awscrt.abi3.so", "x.dylib", "X.DLL"] {
            assert!(is_shared_lib(yes), "{yes}");
        }
        for no in ["tool", "so", "README.so.md", "a.sock", "libx.so.1.rc", "tool.solib"] {
            assert!(!is_shared_lib(no), "{no}");
        }
    }

    #[test]
    fn unlink_tracked_removes_links_and_tree() {
        use crate::http::MockHttp;
        let env = env();
        let http = MockHttp::new().with_bytes("https://example.com/awscli-2.44.0.tar.gz", aws_archive(b"v"));
        let out = install_aws(&env, &aws_tool("2.44.0"), &http).unwrap();
        let record = crate::state::ToolRecord {
            source: "url".into(),
            installed_version: out.installed_version,
            install_paths: out.install_paths.clone(),
            install_root: out.install_root,
            ..Default::default()
        };
        // Even a dangling link (tree already gone) is removed.
        std::fs::remove_file(std::fs::read_link(env.bin.join("aws_completer")).unwrap()).unwrap();
        crate::sources::unlink_tracked(&record).unwrap();
        for p in &out.install_paths {
            assert!(p.symlink_metadata().is_err(), "{} left behind", p.display());
        }
        assert!(!env.trees.exists());

        // A state-supplied root outside `<data>/trees/` is never deleted.
        let elsewhere = tempfile::tempdir().unwrap();
        let bad = crate::state::ToolRecord {
            install_root: Some(elsewhere.path().to_path_buf()),
            ..Default::default()
        };
        assert!(crate::sources::unlink_tracked(&bad).is_err());
        assert!(elsewhere.path().exists());
    }
}
