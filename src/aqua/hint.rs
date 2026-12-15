//! Best-effort `url:` hint for aqua packages ubix can't synthesize as a
//! `github:` config (currently `type: http`).
//!
//! ubix can't install a `type: http` aqua package through the github_release
//! path, but its `url:` source covers the exact same shape — a templated
//! download URL plus version discovery (the canonical case is claude-code). So
//! instead of a dead-end "add a github: entry manually", we translate the
//! registry.yaml into a ready-to-paste `ubix add 'url:…'` command.

use std::collections::BTreeMap;

use super::resolve::registry_url;
use super::schema::{FileEntry, Package, PlatformOverride};
use crate::config::ToolConfig;

/// Runtime GOARCH tokens, used to split aqua `replacements` into arch
/// (`--arch-replace`) vs os (`--os-replace`) buckets.
const ARCH_TOKENS: &[&str] = &[
    "amd64", "arm64", "386", "arm", "riscv64", "ppc64le", "s390x", "loong64", "mips64le",
];

/// Translate aqua Go-template tokens to ubix template tokens (`{version}`,
/// `{tag}`, `{os}`, `{arch}`). `trimV` collapses to `{version}` (ubix strips a
/// leading `v` itself). A bare `{{.Version}}` is the tag verbatim in aqua: under
/// `github_tag` (`raw_tag`) it maps to `{tag}` so a `v`-prefixed tag still
/// renders as-is; otherwise it stays `{version}` (unchanged releases behavior).
/// Unknown `{{…}}` are left untouched so the hint still shows the user what
/// needs hand-editing.
fn to_ubix_template(s: &str, raw_tag: bool, format: Option<&str>) -> String {
    let version = if raw_tag { "{tag}" } else { "{version}" };
    // `{{.Format}}` is fixed per platform branch, so it is substituted here
    // (aws-cli's darwin `AWSCLIV2-{{.Version}}.{{.Format}}` → `.pkg`).
    let s = match format {
        Some(f) => s.replace("{{.Format}}", f),
        None => s.to_string(),
    };
    s.replace("{{trimV .Version}}", "{version}")
        .replace("{{.Version}}", version)
        .replace("{{.OS}}", "{os}")
        .replace("{{.Arch}}", "{arch}")
}

/// Whether the package discovers versions from GitHub tags (aqua
/// `version_source: github_tag`) rather than Releases.
fn uses_github_tag(pkg: &Package) -> bool {
    pkg.version_source.as_deref() == Some("github_tag")
}

/// The http fields extracted (base ⊕ chosen branch) for the hint.
#[derive(Default)]
struct HttpFields {
    url: Option<String>,
    url_musl: Option<String>,
    /// The macOS URL when a darwin platform override replaces the base URL.
    url_darwin: Option<String>,
    /// A darwin override the `url:` source can't express ([`darwin_url`]):
    /// auto-synth bails to the hint rather than handing macOS a wrong URL.
    darwin_unsupported: bool,
    files: Vec<String>,
    /// True when some `files[].src` basename differs from its `name` — that needs
    /// a `rename` the `url:` synth can't express, so auto-synth bails to the hint.
    needs_rename: bool,
    arch_replace: BTreeMap<String, String>,
    os_replace: BTreeMap<String, String>,
    version_source: Option<String>,
}

/// A `files[]` entry needs a `rename` when the asset member (`src` basename)
/// differs from the produced command `name`. A bare `name` (no `src`, the
/// `format: raw` case) never renames.
fn file_needs_rename(f: &FileEntry) -> bool {
    match (&f.name, &f.src) {
        (Some(name), Some(src)) => super::synth::needs_rename(name, src),
        _ => false,
    }
}

/// Drop aqua ALIAS entries — several names pointing at the same member (e.g.
/// claude-squad's `cs` → `claude-squad`): extra links, not real files in the
/// asset. Delegates to `synth::dedup_aliases` on (name, effective src) pairs,
/// where an entry's effective src defaults to its own `name` (no `src` set).
fn drop_aliases(entries: Vec<FileEntry>) -> Vec<FileEntry> {
    let pairs: Vec<(String, String)> = entries
        .iter()
        .filter_map(|f| {
            let name = f.name.clone()?;
            let src = f.src.clone().unwrap_or_else(|| name.clone());
            Some((name, src))
        })
        .collect();
    let (kept, _dropped) = super::synth::dedup_aliases(pairs);
    entries
        .into_iter()
        .filter(|f| match &f.name {
            Some(n) => kept.iter().any(|(k, _)| k == n),
            None => true, // nameless entries are ignored downstream anyway
        })
        .collect()
}

/// Find a musl download URL among platform overrides (an override whose `url`
/// mentions `musl`). Returns the ubix-templated form.
fn musl_url(overrides: &[PlatformOverride], raw_tag: bool, format: Option<&str>) -> Option<String> {
    overrides
        .iter()
        .filter(|o| o.goos.as_deref() != Some("darwin"))
        .find_map(|o| {
            let u = o.url.as_deref().filter(|u| u.contains("musl"))?;
            Some(to_ubix_template(u, raw_tag, o.format.as_deref().or(format)))
        })
}

/// aqua `format`s the `url` source can unpack on macOS (`dmg`, `sit`, … can't).
const DARWIN_FORMATS: &[&str] = &["raw", "tar.gz", "tgz", "tar.xz", "txz", "tar", "zip", "gz", "pkg"];

/// Download suffixes of packages the `url` source can't unpack, which it would
/// otherwise take for a bare binary ([`crate::archive::ArchiveFormat::Raw`]) —
/// caught on the rendered URL when the override declares no `format`.
const UNPACKABLE_SUFFIXES: &[&str] = &[".dmg", ".sit", ".7z", ".rar", ".msi", ".exe", ".xz", ".bz2", ".zst", ".deb", ".rpm"];

/// Whether darwin's download is a package the `url` source can't unpack: an
/// unsupported declared `format`, or else an [`UNPACKABLE_SUFFIXES`] URL.
fn darwin_unpackable(url: &str, format: Option<&str>) -> bool {
    if let Some(f) = format {
        return !DARWIN_FORMATS.contains(&f);
    }
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    crate::archive::ArchiveFormat::detect(&path) == crate::archive::ArchiveFormat::Raw
        && UNPACKABLE_SUFFIXES.iter().any(|s| path.ends_with(s))
}

/// The `url_darwin` template for what aqua downloads on darwin: per arch, the
/// platform override aqua picks (specificity-first, as for `github:`
/// synthesis) applied over the base `url`/`format`/`replacements`, rendered
/// with literal os/arch tokens and compared to what the base URL renders there.
/// Only the darwin arches aqua serves count: one outside `supported_envs`, or
/// whose override is `no_asset`, says nothing about the macOS download (a
/// Linux-only package's `goarch: arm64` override isn't darwin's).
///
/// `Ok(None)`: darwin downloads exactly what the base renders (no override, or
/// one changing only `files[].src`), or aqua serves no darwin arch at all (the
/// base URL stays, as before). `Ok(Some(t))`: `t` renders the darwin URL for
/// the served arches — literal when they share it (aws-cli's universal `.pkg`),
/// else with `{arch}` under the shared `arch_replace`. `Err(())`: no single
/// template does (per-arch URLs/os tokens, e.g. cockroach), a command name
/// differs, the override switches to another package `type`, or the download
/// can't be unpacked here (blender's `dmg`, declared or by URL suffix) — the
/// caller then falls back to the manual hint instead of handing macOS a wrong
/// URL.
fn darwin_url(
    overrides: &[PlatformOverride],
    base: Option<&str>,
    base_format: Option<&str>,
    base_repl: &BTreeMap<String, String>,
    supported_envs: &[String],
    names: &[String],
    raw_tag: bool,
) -> Result<Option<String>, ()> {
    let Some(base) = base else {
        return Ok(None);
    };
    let token = |repl: &BTreeMap<String, String>, k: &str| repl.get(k).cloned().unwrap_or_else(|| k.to_string());
    let mut served = Vec::new(); // (arch, ubix template with `{os}` made literal, concrete URL)
    let mut differs = false;
    for arch in ["amd64", "arm64"] {
        if !super::resolve::env_supported(supported_envs, "darwin", arch) {
            continue;
        }
        let ov = super::resolve::pick_override(overrides, "darwin", arch);
        if ov.is_some_and(|o| o.no_asset) {
            continue;
        }
        if ov.and_then(|o| o.type_.as_deref()).is_some_and(|t| t != "http") {
            return Err(());
        }
        if let Some(files) = ov.and_then(|o| o.files.as_ref()) {
            let entries = drop_aliases(files.clone());
            let ov_names: Vec<&String> = entries.iter().filter_map(|f| f.name.as_ref()).collect();
            if entries.iter().any(file_needs_rename) || !ov_names.iter().copied().eq(names) {
                return Err(());
            }
        }
        let mut repl = base_repl.clone();
        repl.extend(ov.and_then(|o| o.replacements.clone()).unwrap_or_default());
        let url = ov.and_then(|o| o.url.as_deref()).unwrap_or(base);
        let format = ov.and_then(|o| o.format.as_deref()).or(base_format);
        let template = to_ubix_template(url, raw_tag, format).replace("{os}", &token(&repl, "darwin"));
        let concrete = template.replace("{arch}", &token(&repl, arch));
        let base_concrete = to_ubix_template(base, raw_tag, base_format)
            .replace("{os}", &token(base_repl, "darwin"))
            .replace("{arch}", &token(base_repl, arch));
        if concrete != base_concrete {
            differs = true;
            if darwin_unpackable(&concrete, format) {
                return Err(());
            }
        }
        served.push((arch, template, concrete));
    }
    if !differs {
        return Ok(None);
    }
    if served.len() > 1 && served.iter().all(|(_, _, concrete)| *concrete == served[0].2) {
        return Ok(Some(served[0].2.clone()));
    }
    // One `{arch}` template rendered by the shared arch_replace for every
    // served arch; a lone served arch with no such template gets its literal.
    let template = &served[0].1;
    let shared = served
        .iter()
        .all(|(arch, _, concrete)| template.replace("{arch}", &token(base_repl, arch)) == *concrete);
    match (shared, served.as_slice()) {
        (true, _) => Ok(Some(template.clone())),
        (false, [(_, _, concrete)]) => Ok(Some(concrete.clone())),
        _ => Err(()),
    }
}

/// Whether the download URL is a tar/zip archive, whose layout the `url`
/// source then inspects (`keep_tree_auto`): `files[].src` can't say whether a
/// binary needs its neighbours (aws-cli's `aws/dist/aws` loads libpython beside
/// it) and may itself be a template (helm's `{{.OS}}-{{.Arch}}/helm`).
fn is_tree_archive(url: &str) -> bool {
    crate::archive::ArchiveFormat::detect(url).holds_tree()
}

/// Extract the http fields, applying base then the winning branch. We pick the
/// `version_constraint: "true"` override (aqua's "general" branch, e.g.
/// claude-code), else the last override carrying a url, else the base.
fn extract(pkg: &Package) -> HttpFields {
    // Start from the base package.
    let mut url = pkg.url.clone();
    let mut format = pkg.format.clone();
    let mut files = pkg.files.clone();
    let mut replacements = pkg.replacements.clone().unwrap_or_default();
    let mut overrides = pkg.overrides.clone();
    let mut supported_envs = pkg.supported_envs.clone().unwrap_or_default();

    // Choose the branch that carries the templated URL.
    let branch = pkg
        .version_overrides
        .iter()
        .find(|v| v.version_constraint.as_deref() == Some("true"))
        .or_else(|| pkg.version_overrides.iter().rev().find(|v| v.url.is_some()));
    if let Some(vo) = branch {
        if vo.url.is_some() {
            url = vo.url.clone();
        }
        if vo.format.is_some() {
            format = vo.format.clone();
        }
        if vo.files.is_some() {
            files = vo.files.clone();
        }
        if let Some(r) = &vo.replacements {
            for (k, v) in r {
                replacements.insert(k.clone(), v.clone());
            }
        }
        if !vo.overrides.is_empty() {
            overrides = vo.overrides.clone();
        }
        if let Some(se) = &vo.supported_envs {
            supported_envs = se.clone();
        }
    }

    // Drop alias entries first so they aren't misread as renames (which would
    // needlessly degrade `synth_url_config` to the manual hint) and don't end
    // up in `--exes` (where install would fail to find them in the asset).
    let file_entries = drop_aliases(files.unwrap_or_default());
    let needs_rename = file_entries.iter().any(file_needs_rename);
    let raw_tag = uses_github_tag(pkg);
    let format = format.as_deref();
    let names: Vec<String> = file_entries.into_iter().filter_map(|f| f.name).collect();
    let darwin = darwin_url(&overrides, url.as_deref(), format, &replacements, &supported_envs, &names, raw_tag);
    let (url_darwin, darwin_unsupported) = match darwin {
        Ok(u) => (u, false),
        Err(()) => (None, true),
    };

    let mut arch_replace = BTreeMap::new();
    let mut os_replace = BTreeMap::new();
    for (k, v) in replacements {
        if ARCH_TOKENS.contains(&k.as_str()) {
            arch_replace.insert(k, v);
        } else {
            os_replace.insert(k, v);
        }
    }

    HttpFields {
        url: url.as_deref().map(|u| to_ubix_template(u, raw_tag, format)),
        url_musl: musl_url(&overrides, raw_tag, format),
        url_darwin,
        darwin_unsupported,
        files: names,
        needs_rename,
        arch_replace,
        os_replace,
        version_source: pkg.version_source.clone(),
    }
}

/// Synthesize a `url:` [`ToolConfig`] from a `type: http` aqua package — the same
/// fields [`http_hint`] would print as an `ubix add 'url:…'` command, returned as
/// a config so `search --add` / `add aqua:` install it directly (mirroring the
/// `github:` synth path). Returns `None` when the package shape can't be
/// auto-synthesized safely; the caller then falls back to [`http_hint`]:
///
/// * no templated URL is extractable;
/// * the URL is version-gated with no catch-all (`version_constraint: "true"`)
///   branch — [`extract`] doesn't evaluate constraints, so it might pick a stale
///   branch for the current latest version;
/// * an asset member needs a `rename` the `url:` source can't express here;
/// * a darwin platform override can't be expressed as `url_darwin`.
pub fn synth_url_config(
    pkg: &Package,
    owner: &str,
    repo: &str,
    name_override: Option<&str>,
) -> Option<(String, ToolConfig)> {
    // Ambiguity guard: a URL only in version-gated branches (no `"true"`
    // catch-all) means `extract`'s "last branch with a url" heuristic may not
    // apply to the latest version. Defer to the manual hint rather than guess.
    // NOTE: this mirrors `extract`'s assumption that the `"true"` branch is
    // authoritative (in every real registry.yaml it's the last-declared branch,
    // used as the fallback); if a package ever placed `"true"` before a later
    // gated url, both would pick the catch-all — consistent, just position-blind.
    let has_catch_all = pkg
        .version_overrides
        .iter()
        .any(|v| v.version_constraint.as_deref() == Some("true"));
    if !has_catch_all && pkg.version_overrides.iter().any(|v| v.url.is_some()) {
        return None;
    }

    let f = extract(pkg);
    let url = f.url?;
    if f.needs_rename || f.darwin_unsupported {
        return None;
    }

    let name = name_override.map(str::to_string).unwrap_or_else(|| match f.files.as_slice() {
        [one] => one.clone(),
        _ => repo.to_string(),
    });

    // Whether the URL needs rendering at all. A purely static URL (no
    // placeholders / musl variant / replacements) is a plain fixed-URL download:
    // leaving `version_source` UNSET keeps it on `url.rs`'s fixed-URL path (which
    // does sidecar-checksum discovery), instead of forcing the templated path
    // (which would make an unused version-discovery network call).
    let templated = url.contains('{')
        || f.url_musl.is_some()
        || f.url_darwin.is_some()
        || !f.arch_replace.is_empty()
        || !f.os_replace.is_empty();

    let mut tool = ToolConfig::from_spec(format!("url:{url}"));
    let tree = is_tree_archive(&url) || f.url_darwin.as_deref().is_some_and(is_tree_archive);
    tool.keep_tree_auto = tree.then_some(true);
    match f.files.as_slice() {
        [] => {}
        [one] => tool.exe = Some(one.clone()),
        many => tool.exes = Some(many.to_vec()),
    }
    if templated {
        tool.version_source = Some(version_source_arg(f.version_source.as_deref(), owner, repo));
    }
    if !f.arch_replace.is_empty() {
        tool.arch_replace = Some(f.arch_replace);
    }
    if !f.os_replace.is_empty() {
        tool.os_replace = Some(f.os_replace);
    }
    tool.url_musl = f.url_musl;
    tool.url_darwin = f.url_darwin;

    Some((name, tool))
}

/// Map aqua's `version_source` to a ubix `--version-source` value. aqua uses
/// `github_tag`/`github_release` (implicitly against repo_owner/repo_name):
/// `github_tag` → `github_tag:owner/repo` (latest tag — some repos, e.g.
/// aws/aws-cli, publish no Releases), anything else → `github:owner/repo`
/// (latest Release). Anything already namespaced (contains `:`) passes through.
fn version_source_arg(raw: Option<&str>, owner: &str, repo: &str) -> String {
    match raw {
        Some(v) if v.contains(':') => v.to_string(),
        Some("github_tag") => format!("{}{owner}/{repo}", crate::sources::template::GITHUB_TAG_PREFIX),
        _ => format!("github:{owner}/{repo}"),
    }
}

/// Build the multi-line `type: http` hint. Always names the registry.yaml; when
/// a URL is extractable, appends a ready-to-paste `ubix add 'url:…'`.
pub fn http_hint(pkg: &Package, owner: &str, repo: &str) -> String {
    let f = extract(pkg);
    let reg = registry_url(owner, repo);

    let Some(url) = f.url else {
        // No URL extractable — fall back to a pointer at the registry + source.
        return format!(
            "`{owner}/{repo}` is an aqua `type: http` package (binary on a templated URL, \
             not a GitHub release), which `search` can't synthesize as `github:`.\n\
             ubix's `url:` source handles this shape — inspect the URL/files in\n  {reg}\n\
             then run `ubix add 'url:<url with {{version}}/{{os}}/{{arch}}>' …` \
             (see `ubix sources`)."
        );
    };

    // The command name / exe: prefer the produced file name(s).
    let (name, exe_line, exes_line) = match f.files.as_slice() {
        [] => (repo.to_string(), None, None),
        [one] => (
            one.clone(),
            Some(format!("  --exe {one} \\\n")),
            None,
        ),
        many => (
            repo.to_string(),
            None,
            Some(format!("  --exes {} \\\n", many.join(","))),
        ),
    };

    let mut cmd = format!("ubix add 'url:{url}' \\\n  --name {name} \\\n");
    if let Some(l) = exe_line {
        cmd.push_str(&l);
    }
    if let Some(l) = exes_line {
        cmd.push_str(&l);
    }
    cmd.push_str(&format!(
        "  --version-source {} \\\n",
        version_source_arg(f.version_source.as_deref(), owner, repo)
    ));
    for (k, v) in &f.arch_replace {
        cmd.push_str(&format!("  --arch-replace {k}={v} \\\n"));
    }
    for (k, v) in &f.os_replace {
        cmd.push_str(&format!("  --os-replace {k}={v} \\\n"));
    }
    if let Some(m) = &f.url_musl {
        cmd.push_str(&format!("  --url-musl '{m}' \\\n"));
    }
    if let Some(d) = &f.url_darwin {
        cmd.push_str(&format!("  --url-darwin '{d}' \\\n"));
    }
    // Drop the trailing ` \` continuation on the last line.
    let mut cmd = cmd.trim_end().trim_end_matches('\\').trim_end().to_string();
    if is_tree_archive(&url) || f.url_darwin.as_deref().is_some_and(is_tree_archive) {
        cmd.push_str("\n# then `ubix edit`: set keep_tree_auto = true (keep a bundled runtime)");
    }
    if f.darwin_unsupported {
        cmd.push_str("\n# macOS needs a download this command can't express (see the registry's darwin overrides)");
    }

    format!(
        "`{owner}/{repo}` is an aqua `type: http` package (binary on a templated URL, \
         not a GitHub release), so `search` can't synthesize a `github:` config.\n\
         Use ubix's `url:` source instead — translated from the registry.yaml:\n\n\
         {cmd}\n\n\
         Verify/tweak against {reg}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLAUDE: &str = r#"
packages:
  - type: http
    repo_owner: anthropics
    repo_name: claude-code
    files:
      - name: claude
    version_source: github_tag
    version_constraint: "false"
    version_overrides:
      - version_constraint: Version == "v2.1.88"
        no_asset: true
      - version_constraint: "true"
        format: raw
        url: https://storage.googleapis.com/x/claude-code-releases/{{trimV .Version}}/{{.OS}}-{{.Arch}}/claude
        files:
          - name: claude
        replacements:
          amd64: x64
        overrides:
          - goos: linux
            url: https://storage.googleapis.com/x/claude-code-releases/{{trimV .Version}}/{{.OS}}-{{.Arch}}-musl/claude
        supported_envs:
          - darwin
          - linux
"#;

    fn parse(s: &str) -> Package {
        let reg: super::super::schema::Registry = serde_yml::from_str(s).unwrap();
        reg.packages.into_iter().next().unwrap()
    }

    #[test]
    fn claude_code_generates_url_command() {
        let pkg = parse(CLAUDE);
        let hint = http_hint(&pkg, "anthropics", "claude-code");
        // Ready-to-paste url add with the ubix-tokenized URL.
        assert!(hint.contains(
            "ubix add 'url:https://storage.googleapis.com/x/claude-code-releases/{version}/{os}-{arch}/claude'"
        ), "{hint}");
        assert!(hint.contains("--name claude"), "{hint}");
        assert!(hint.contains("--exe claude"), "{hint}");
        assert!(hint.contains("--version-source github_tag:anthropics/claude-code"), "{hint}");
        assert!(hint.contains("--arch-replace amd64=x64"), "{hint}");
        assert!(hint.contains(
            "--url-musl 'https://storage.googleapis.com/x/claude-code-releases/{version}/{os}-{arch}-musl/claude'"
        ), "{hint}");
        // No dangling line-continuation at the end of the command block.
        assert!(!hint.contains("\\\n\nVerify"), "{hint}");
    }

    #[test]
    fn no_url_falls_back_to_generic_pointer() {
        let pkg = parse(
            r#"
packages:
  - type: http
    repo_owner: x
    repo_name: y
"#,
        );
        let hint = http_hint(&pkg, "x", "y");
        assert!(hint.contains("url:"), "{hint}");
        assert!(hint.contains("registry.yaml") || hint.contains("aqua-registry"), "{hint}");
        // No concrete generated command (no resolved flags) — just guidance.
        assert!(!hint.contains("--version-source"), "{hint}");
    }

    #[test]
    fn claude_code_synthesizes_url_config() {
        let pkg = parse(CLAUDE);
        let (name, tool) = synth_url_config(&pkg, "anthropics", "claude-code", None).unwrap();
        assert_eq!(name, "claude");
        assert_eq!(
            tool.spec,
            "url:https://storage.googleapis.com/x/claude-code-releases/{version}/{os}-{arch}/claude"
        );
        assert_eq!(tool.exe.as_deref(), Some("claude"));
        assert_eq!(tool.version_source.as_deref(), Some("github_tag:anthropics/claude-code"));
        assert_eq!(tool.arch_replace.as_ref().unwrap()["amd64"], "x64");
        assert_eq!(
            tool.url_musl.as_deref(),
            Some("https://storage.googleapis.com/x/claude-code-releases/{version}/{os}-{arch}-musl/claude")
        );
    }

    #[test]
    fn name_override_wins_over_file_name() {
        let pkg = parse(CLAUDE);
        let (name, _) = synth_url_config(&pkg, "anthropics", "claude-code", Some("cc")).unwrap();
        assert_eq!(name, "cc");
    }

    #[test]
    fn synth_bails_when_no_url() {
        let pkg = parse(
            r#"
packages:
  - type: http
    repo_owner: x
    repo_name: y
"#,
        );
        assert!(synth_url_config(&pkg, "x", "y", None).is_none());
    }

    #[test]
    fn static_url_omits_version_source() {
        // A placeholder-free URL is a plain fixed-URL download: no version_source
        // (keeps url.rs on the fixed-URL/sidecar-checksum path, no version query).
        let pkg = parse(
            r#"
packages:
  - type: http
    repo_owner: o
    repo_name: r
    url: https://example.com/download/r
    files:
      - name: r
    version_source: github_tag
"#,
        );
        let (name, tool) = synth_url_config(&pkg, "o", "r", None).unwrap();
        assert_eq!(name, "r");
        assert_eq!(tool.spec, "url:https://example.com/download/r");
        assert!(tool.version_source.is_none(), "{:?}", tool.version_source);
    }

    #[test]
    fn alias_entry_is_dropped_not_misread_as_rename() {
        // An alias (`src` naming a sibling entry) is an extra link, not a
        // rename: synth must still succeed with the real member as the exe.
        let pkg = parse(
            r#"
packages:
  - type: http
    repo_owner: o
    repo_name: r
    url: https://h/{{.Version}}/{{.OS}}-{{.Arch}}.tar.gz
    files:
      - name: tool
      - name: t
        src: tool
    version_source: github_tag
"#,
        );
        let (name, tool) = synth_url_config(&pkg, "o", "r", None).unwrap();
        assert_eq!(name, "tool");
        assert_eq!(tool.exe.as_deref(), Some("tool"));
        assert_eq!(tool.exes, None);
    }

    #[test]
    fn alias_of_pathed_member_is_dropped_by_effective_src() {
        // The alias points at the SAME member as a sibling whose own `src` is a
        // path: matching by effective src (not sibling names) collapses it, and
        // the surviving pathed entry (basename == name) is not a rename.
        let pkg = parse(
            r#"
packages:
  - type: http
    repo_owner: o
    repo_name: r
    url: https://h/{{.Version}}/{{.OS}}-{{.Arch}}.tar.gz
    files:
      - name: tool
        src: dist/tool
      - name: t
        src: dist/tool
    version_source: github_tag
"#,
        );
        let (name, tool) = synth_url_config(&pkg, "o", "r", None).unwrap();
        assert_eq!(name, "tool");
        assert_eq!(tool.exe.as_deref(), Some("tool"));
        // Exes stay basenames; the layout is decided at install time.
        assert_eq!(tool.keep_tree, None);
        assert_eq!(tool.keep_tree_auto, Some(true));
    }

    #[test]
    fn shared_src_dir_never_becomes_explicit_keep_tree() {
        // helm (templated shared dir) and pulsar (`<versioned>/bin`) shapes: a
        // `src` dir must not become a fixed `keep_tree` (the raw `{{…}}` never
        // matches the archive) — exes stay basenames, found in the real archive
        // at install time under `keep_tree_auto`.
        let cases: [(&str, &[&str]); 3] = [
            ("{{.OS}}-{{.Arch}}", &["helm"]),
            ("apache-pulsar-{{trimV .Version}}/bin", &["pulsar", "pulsar-admin"]),
            ("sdk/bin", &["gcloud", "gsutil"]),
        ];
        for (dir, names) in cases {
            let entries: String = names
                .iter()
                .map(|n| format!("      - name: {n}\n        src: \"{dir}/{n}\"\n"))
                .collect();
            let pkg = parse(&format!(
                "packages:\n  - type: http\n    repo_owner: o\n    repo_name: r\n    \
                 url: https://h/{{{{.Version}}}}/{{{{.OS}}}}-{{{{.Arch}}}}.tar.gz\n    \
                 files:\n{entries}"
            ));
            let (_, tool) = synth_url_config(&pkg, "o", "r", None).unwrap();
            assert_eq!(tool.keep_tree, None, "{dir}");
            assert_eq!(tool.keep_tree_auto, Some(true), "{dir}");
            match names {
                [one] => assert_eq!(tool.exe.as_deref(), Some(*one)),
                many => assert_eq!(
                    tool.exes,
                    Some(many.iter().map(|s| s.to_string()).collect())
                ),
            }
            assert!(!http_hint(&pkg, "o", "r").contains("keep_tree = "), "{dir}");
        }
    }

    #[test]
    fn synth_bails_when_member_needs_rename() {
        // `src` basename differs from `name` → needs a rename url: can't express.
        let pkg = parse(
            r#"
packages:
  - type: http
    repo_owner: o
    repo_name: r
    url: https://h/{{.Version}}/{{.OS}}-{{.Arch}}.tar.gz
    files:
      - name: r
        src: dist/r-bin
    version_source: github_tag
"#,
        );
        assert!(synth_url_config(&pkg, "o", "r", None).is_none());
    }

    const AWS: &str = include_str!("../../tests/fixtures/aqua/aws_aws-cli.yaml");

    #[test]
    fn aws_cli_synthesizes_tag_url_with_auto_tree() {
        let pkg = parse(AWS);
        let (name, tool) = synth_url_config(&pkg, "aws", "aws-cli", None).unwrap();
        assert_eq!(name, "aws-cli");
        // github_tag: raw tag in the URL, latest from the tags API.
        assert_eq!(tool.spec, "url:https://awscli.amazonaws.com/awscli-exe-{os}-{arch}-{tag}.zip");
        assert_eq!(tool.version_source.as_deref(), Some("github_tag:aws/aws-cli"));
        // No allowlist: the zip's contents decide (libpython → keep aws/dist).
        assert_eq!(tool.keep_tree, None);
        assert_eq!(tool.keep_tree_auto, Some(true));
        assert_eq!(tool.exes, Some(vec!["aws".to_string(), "aws_completer".to_string()]));
        assert_eq!(tool.arch_replace.as_ref().unwrap()["amd64"], "x86_64");
        assert_eq!(tool.arch_replace.as_ref().unwrap()["arm64"], "aarch64");
        // darwin override: one versioned universal .pkg for amd64 and arm64
        // (`{{.Format}}` → `pkg`); the files' `src` differ, the names don't.
        assert_eq!(tool.url_darwin.as_deref(), Some("https://awscli.amazonaws.com/AWSCLIV2-{tag}.pkg"));
        let hint = http_hint(&pkg, "aws", "aws-cli");
        assert!(hint.contains("keep_tree_auto = true"), "{hint}");
        assert!(hint.contains("--url-darwin 'https://awscli.amazonaws.com/AWSCLIV2-{tag}.pkg'"), "{hint}");
    }

    /// An http package with a linux-style base URL plus `overrides`.
    fn with_overrides(overrides: &str) -> Package {
        parse(&format!(
            "packages:\n  - type: http\n    repo_owner: o\n    repo_name: r\n    \
             url: https://h/{{{{.Version}}}}/r-{{{{.OS}}}}-{{{{.Arch}}}}.tar.gz\n    \
             files:\n      - name: r\n    overrides:\n{overrides}"
        ))
    }

    #[test]
    fn no_darwin_override_keeps_url_darwin_unset() {
        let pkg = parse(CLAUDE);
        let (_, tool) = synth_url_config(&pkg, "anthropics", "claude-code", None).unwrap();
        assert_eq!(tool.url_darwin, None);
        // A linux-only override doesn't touch darwin either.
        let pkg = with_overrides("      - goos: linux\n        format: zip\n");
        assert_eq!(synth_url_config(&pkg, "o", "r", None).unwrap().1.url_darwin, None);
    }

    #[test]
    fn darwin_override_url_keeps_os_arch_tokens() {
        let pkg = with_overrides("      - goos: darwin\n        url: https://h/{{.Version}}/r-mac-{{.Arch}}.zip\n");
        let (_, tool) = synth_url_config(&pkg, "o", "r", None).unwrap();
        assert_eq!(tool.spec, "url:https://h/{version}/r-{os}-{arch}.tar.gz");
        assert_eq!(tool.url_darwin.as_deref(), Some("https://h/{version}/r-mac-{arch}.zip"));
    }

    #[test]
    fn darwin_override_without_url_is_rendered_per_platform() {
        let pkg = |base_fmt: &str, ov: &str| {
            parse(&format!(
                "packages:\n  - type: http\n    repo_owner: o\n    repo_name: r\n    \
                 url: https://h/{{{{.Version}}}}/{{{{.OS}}}}/{{{{.Arch}}}}/r.{{{{.Format}}}}\n    \
                 format: {base_fmt}\n    files:\n      - name: r\n    replacements:\n      darwin: macos\n    \
                 overrides:\n{ov}"
            ))
        };
        // orka: only `format` changes on darwin \u2192 the base URL with `.pkg`.
        let p = pkg("tar.gz", "      - goos: darwin\n        format: pkg\n        files:\n          - name: r\n            src: r.pkg/Payload/r\n");
        let (_, tool) = synth_url_config(&p, "o", "r", None).unwrap();
        assert_eq!(tool.spec, "url:https://h/{version}/{os}/{arch}/r.tar.gz");
        assert_eq!(tool.url_darwin.as_deref(), Some("https://h/{version}/macos/{arch}/r.pkg"));
        // snaplet: darwin/arm64 downloads the x64 build \u2192 one literal URL.
        let p = pkg("zip", "      - goos: darwin\n        goarch: arm64\n        replacements:\n          arm64: amd64\n");
        let (_, tool) = synth_url_config(&p, "o", "r", None).unwrap();
        assert_eq!(tool.url_darwin.as_deref(), Some("https://h/{version}/macos/amd64/r.zip"));
        // herdr: only `files[].src` changes (same name) \u2192 the base URL as is.
        let p = pkg("zip", "      - goos: darwin\n        files:\n          - name: r\n            src: R.app/Contents/MacOS/r\n");
        let (_, tool) = synth_url_config(&p, "o", "r", None).unwrap();
        assert_eq!(tool.url_darwin, None);
    }

    #[test]
    fn inexpressible_darwin_override_falls_back_to_hint() {
        let cases = [
            // amd64 and arm64 download different URLs.
            "      - goos: darwin\n        goarch: arm64\n        url: https://h/{{.Version}}/r-m1.zip\n",
            // A different command name on macOS.
            "      - goos: darwin\n        url: https://h/{{.Version}}/r.pkg\n        files:\n          - name: r2\n",
            // Own replacements for a URL that renders os/arch tokens.
            "      - goos: darwin\n        url: https://h/{{.Version}}/r-{{.Arch}}.zip\n        \
             replacements:\n          amd64: x64\n",
            // cockroach: a different os token per arch.
            "      - goos: darwin\n        goarch: amd64\n        replacements:\n          darwin: darwin-10.9\n      \
             - goos: darwin\n        goarch: arm64\n        replacements:\n          darwin: darwin-11.0\n",
            // blender: a format the url source can't unpack (dmg).
            "      - goos: darwin\n        format: dmg\n        url: https://h/{{.Version}}/r.{{.Format}}\n",
            // The same, known only from the URL (no `format` declared).
            "      - goos: darwin\n        url: https://h/{{.Version}}/R%20App.dmg?dl=1\n",
            // macOS switches to another package type.
            "      - goos: darwin\n        type: github_release\n        asset: r-mac.zip\n",
        ];
        for ov in cases {
            let pkg = with_overrides(ov);
            assert!(synth_url_config(&pkg, "o", "r", None).is_none(), "{ov}");
            let hint = http_hint(&pkg, "o", "r");
            assert!(hint.contains("macOS needs a download"), "{hint}");
            assert!(!hint.contains("--url-darwin"), "{hint}");
        }
    }

    /// [`with_overrides`] plus a `supported_envs` list.
    fn with_envs(envs: &[&str], overrides: &str) -> Package {
        let envs: String = envs.iter().map(|e| format!("      - {e}\n")).collect();
        parse(&format!(
            "packages:\n  - type: http\n    repo_owner: o\n    repo_name: r\n    \
             url: https://h/{{{{.Version}}}}/r-{{{{.OS}}}}-{{{{.Arch}}}}.tar.gz\n    \
             files:\n      - name: r\n    supported_envs:\n{envs}    overrides:\n{overrides}"
        ))
    }

    #[test]
    fn overrides_for_unserved_darwin_arches_are_ignored() {
        // A Linux-only package's goarch-only override (per-arch URLs that would
        // be inexpressible on darwin) says nothing about macOS: Linux keeps `--add`.
        let arm = "      - goarch: arm64\n        url: https://h/{{.Version}}/r-aarch64.tar.gz\n";
        let (_, tool) = synth_url_config(&with_envs(&["linux"], arm), "o", "r", None).unwrap();
        assert_eq!(tool.spec, "url:https://h/{version}/r-{os}-{arch}.tar.gz");
        assert_eq!(tool.url_darwin, None);
        // Same with the version branch's own `supported_envs` (it replaces the base's).
        let pkg = parse(
            r#"
packages:
  - type: http
    repo_owner: o
    repo_name: r
    supported_envs:
      - darwin
    version_constraint: "false"
    version_overrides:
      - version_constraint: "true"
        url: https://h/{{.Version}}/r-{{.OS}}-{{.Arch}}.tar.gz
        files:
          - name: r
        supported_envs:
          - linux/amd64
          - linux/arm64
        overrides:
          - goos: darwin
            goarch: arm64
            url: https://h/{{.Version}}/r-m1.zip
"#,
        );
        assert_eq!(synth_url_config(&pkg, "o", "r", None).unwrap().1.url_darwin, None);
        // Only darwin/arm64 is served (kunobi): its URL alone decides.
        let mac = "      - goos: darwin\n        url: https://h/{{.Version}}/r_darwin_aarch64.app.tar.gz\n";
        let (_, tool) = synth_url_config(&with_envs(&["linux/amd64", "darwin/arm64"], mac), "o", "r", None).unwrap();
        assert_eq!(tool.url_darwin.as_deref(), Some("https://h/{version}/r_darwin_aarch64.app.tar.gz"));
        // A served-arch override with an `{arch}` URL keeps the token, so an
        // unserved Intel Mac renders its own (missing) asset instead of arm64's.
        let mac = "      - goos: darwin\n        url: https://h/{{.Version}}/r-mac-{{.Arch}}.zip\n";
        let (_, tool) = synth_url_config(&with_envs(&["linux", "darwin/arm64"], mac), "o", "r", None).unwrap();
        assert_eq!(tool.url_darwin.as_deref(), Some("https://h/{version}/r-mac-{arch}.zip"));
    }

    #[test]
    fn no_asset_darwin_override_is_not_a_download() {
        // darwin has no asset at all: nothing to infer, the base URL stays as before.
        let (_, tool) = synth_url_config(&with_overrides("      - goos: darwin\n        no_asset: true\n"), "o", "r", None).unwrap();
        assert_eq!(tool.url_darwin, None);
        // Only arm64 lacks one: amd64's override alone decides.
        let ov = "      - goos: darwin\n        goarch: arm64\n        no_asset: true\n      \
                  - goos: darwin\n        url: https://h/{{.Version}}/r-mac.zip\n";
        let (_, tool) = synth_url_config(&with_overrides(ov), "o", "r", None).unwrap();
        assert_eq!(tool.url_darwin.as_deref(), Some("https://h/{version}/r-mac.zip"));
    }

    #[test]
    fn release_version_source_keeps_version_token() {
        // Not github_tag → unchanged: `{{.Version}}` → `{version}`, `github:`.
        let pkg = parse(
            r#"
packages:
  - type: http
    repo_owner: o
    repo_name: r
    url: https://h/{{.Version}}/{{.OS}}-{{.Arch}}/r
    files:
      - name: r
"#,
        );
        let (_, tool) = synth_url_config(&pkg, "o", "r", None).unwrap();
        assert_eq!(tool.spec, "url:https://h/{version}/{os}-{arch}/r");
        assert_eq!(tool.version_source.as_deref(), Some("github:o/r"));
        // A bare binary has no tree to keep: no auto marker.
        assert_eq!(tool.keep_tree, None);
        assert_eq!(tool.keep_tree_auto, None);
    }

    #[test]
    fn os_replacement_becomes_os_replace_flag() {
        let pkg = parse(
            r#"
packages:
  - type: http
    repo_owner: o
    repo_name: r
    url: https://h/{{.Version}}/{{.OS}}-{{.Arch}}/bin
    files:
      - name: bin
    replacements:
      darwin: macOS
      amd64: x86_64
"#,
        );
        let hint = http_hint(&pkg, "o", "r");
        assert!(hint.contains("--os-replace darwin=macOS"), "{hint}");
        assert!(hint.contains("--arch-replace amd64=x86_64"), "{hint}");
    }
}
