//! Source abstraction: spec parsing plus the per-source handlers.

pub mod cargo;
pub mod github;
pub mod gitlab;
pub mod go;
pub mod npm;
pub mod pixi;
pub mod template;
pub mod url;
pub mod uv;

use std::fmt;
use std::str::FromStr;

use anyhow::{bail, Result};

use crate::config::ToolConfig;
use crate::runner::CommandRunner;
use crate::state::ToolRecord;

/// The recognized source kinds (§4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Github,
    Gitlab,
    /// Direct download of an archive/binary. The locator is a URL that MAY carry
    /// `{version}`/`{os}`/`{arch}` placeholders — a plain URL is just the
    /// degenerate template with no placeholders. Templating (placeholders,
    /// `version_source`, `url_musl`, `os_replace`/`arch_replace`) is auto-detected
    /// at install time. Legacy `template:`/`http:` prefixes are kept-for-compat
    /// aliases for `url:` (see `FromStr`).
    Url,
    Pypi,
    Npm,
    Cargo,
    Go,
    /// conda packages via `pixi global`.
    Pixi,
}

/// Human-facing description of a source kind, shown by `ubix sources`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceInfo {
    /// The spec prefix (without the trailing colon), e.g. `github`.
    pub prefix: &'static str,
    /// The backend/tooling used to install this source.
    pub backend: &'static str,
    /// A one-line summary of the source's behavior.
    pub summary: &'static str,
    /// A representative `prefix:locator` spec example.
    pub example: &'static str,
    /// Where installed binaries land (§1.4 / §8.7). `~/.local/bin` is the
    /// default install_dir.
    pub location: &'static str,
}

impl SourceKind {
    /// Every source kind, in display order. Iterating this makes `ubix sources`
    /// (and other exhaustive consumers) pick up new kinds automatically.
    pub fn all() -> &'static [SourceKind] {
        &[
            SourceKind::Github,
            SourceKind::Gitlab,
            SourceKind::Url,
            SourceKind::Pypi,
            SourceKind::Npm,
            SourceKind::Cargo,
            SourceKind::Go,
            SourceKind::Pixi,
        ]
    }

    /// The canonical prefix string as stored in `state.source`.
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Github => "github",
            SourceKind::Gitlab => "gitlab",
            SourceKind::Url => "url",
            SourceKind::Pypi => "pypi",
            SourceKind::Npm => "npm",
            SourceKind::Cargo => "cargo",
            SourceKind::Go => "go",
            SourceKind::Pixi => "pixi",
        }
    }

    /// Human-facing metadata for `ubix sources`. `prefix` is derived from
    /// [`as_str`] so it never drifts from the parser.
    pub fn describe(self) -> SourceInfo {
        let (backend, summary, example, location) = match self {
            SourceKind::Github => (
                "ubi (GitHub Releases)",
                "prebuilt binaries from GitHub releases (asset heuristics via ubi)",
                "github:eza-community/eza",
                "~/.local/bin",
            ),
            SourceKind::Gitlab => (
                "ubi (GitLab Releases; +host for self-hosted)",
                "prebuilt binaries from GitLab releases; set `host` for self-hosted",
                "gitlab:group/repo",
                "~/.local/bin",
            ),
            SourceKind::Url => (
                "built-in download (fixed or templated URL)",
                "download an archive/binary URL; optional {version}/{tag}/{os}/{arch} \
                 placeholders with version from a pin or version_source; \
                 keep_tree keeps an archive dir and links its exes",
                "url:https://host/{version}/{os}-{arch}/bin",
                "~/.local/bin",
            ),
            SourceKind::Pypi => (
                "uv tool",
                "install Python CLI tools via `uv tool install`",
                "pypi:ruff",
                "~/.local/bin (uv entry-point symlink → uv tools venv)",
            ),
            SourceKind::Npm => (
                "fnm default LTS node (npm -g)",
                "global npm package on the fnm default LTS node",
                "npm:pnpm",
                "fnm default node bin (~/.local/share/fnm/aliases/default/bin)",
            ),
            SourceKind::Cargo => (
                "cargo install --root ~/.local",
                "compile a Rust crate into ~/.local/bin via cargo",
                "cargo:ripgrep",
                "~/.local/bin (cargo --root ~/.local)",
            ),
            SourceKind::Go => (
                "GOBIN=~/.local/bin go install",
                "compile a Go module into ~/.local/bin via go install",
                "go:example.com/cmd/tool@latest",
                "~/.local/bin (GOBIN)",
            ),
            SourceKind::Pixi => (
                "pixi global",
                "install conda CLI tools via `pixi global install`; \
                 channel-qualify with `channel::name` (bare → conda-forge)",
                "pixi:ripgrep",
                "$PIXI_HOME/bin (default ~/.pixi/bin; add to PATH)",
            ),
        };
        SourceInfo {
            prefix: self.as_str(),
            backend,
            summary,
            example,
            location,
        }
    }
}

impl FromStr for SourceKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "github" => SourceKind::Github,
            "gitlab" => SourceKind::Gitlab,
            "url" => SourceKind::Url,
            // `template:` and `http:` are kept-for-compat aliases for `url:`
            // (existing configs may still use them). Canonical output is `url`.
            "template" => SourceKind::Url,
            "http" => SourceKind::Url,
            "pypi" => SourceKind::Pypi,
            "npm" => SourceKind::Npm,
            "cargo" => SourceKind::Cargo,
            "go" => SourceKind::Go,
            "pixi" => SourceKind::Pixi,
            other => bail!("unknown source prefix `{other}:` (expected one of {})", known_prefixes()),
        })
    }
}

impl fmt::Display for SourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A parsed `spec = "$source:$locator"` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSpec {
    pub source: SourceKind,
    /// The locator portion (after the prefix), e.g. `owner/repo`, a URL, a package name.
    pub locator: String,
}

/// The canonical source prefixes joined as `github/gitlab/…`, derived from
/// [`SourceKind::all`] so error hints never drift from the parser.
fn known_prefixes() -> String {
    SourceKind::all()
        .iter()
        .map(|k| k.as_str())
        .collect::<Vec<_>>()
        .join("/")
}

/// Parse a `spec` string with the rules of §4.2.
///
/// * `default_source` is applied *only* when the locator has no `prefix:`.
/// * A prefixless locator must be `owner/repo` (exactly two non-empty segments).
/// * A prefixless bare single word (e.g. `ruff`) is rejected.
pub fn parse_spec(spec: &str, default_source: SourceKind) -> Result<ParsedSpec> {
    let spec = spec.trim();
    if spec.is_empty() {
        bail!("empty spec");
    }

    // Detect an explicit `prefix:` where prefix is one of the known kinds.
    // We must be careful: `url:https://...` contains further colons, and a
    // GitHub locator never contains a colon. Split on the first colon only.
    if let Some((maybe_prefix, rest)) = spec.split_once(':') {
        if let Ok(kind) = SourceKind::from_str(maybe_prefix) {
            let locator = rest.trim();
            if locator.is_empty() {
                bail!("spec `{spec}` has an empty locator after `{maybe_prefix}:`");
            }
            validate_locator(kind, locator)?;
            return Ok(ParsedSpec {
                source: kind,
                locator: locator.to_string(),
            });
        }
        // A colon but not a known prefix. If it *looks* like `word:...` treat as
        // an unknown prefix rather than silently defaulting.
        if !maybe_prefix.contains('/') {
            bail!(
                "unknown source prefix `{maybe_prefix}:` in spec `{spec}` \
                 (expected one of {})",
                known_prefixes()
            );
        }
    }

    // No recognized prefix: apply default_source, which requires `owner/repo`.
    let segments: Vec<&str> = spec.split('/').filter(|s| !s.is_empty()).collect();
    if spec.split('/').count() != 2 || segments.len() != 2 {
        bail!(
            "bare locator `{spec}` is not `owner/repo`; \
             prefix it explicitly, e.g. `pypi:{spec}` or `cargo:{spec}`"
        );
    }
    validate_locator(default_source, spec)?;
    Ok(ParsedSpec {
        source: default_source,
        locator: spec.to_string(),
    })
}

fn validate_locator(kind: SourceKind, locator: &str) -> Result<()> {
    match kind {
        SourceKind::Github => {
            let segs: Vec<&str> = locator.split('/').filter(|s| !s.is_empty()).collect();
            if locator.split('/').count() != 2 || segs.len() != 2 {
                bail!("github locator `{locator}` must be `owner/repo`");
            }
        }
        SourceKind::Gitlab => {
            // group[/subgroup...]/repo — at least two segments, none empty (so
            // `group//repo`, `/group/repo`, `group/repo/` are all rejected).
            let segs: Vec<&str> = locator.split('/').collect();
            if segs.len() < 2 || segs.iter().any(|s| s.is_empty()) {
                bail!("gitlab locator `{locator}` must be `group[/subgroup…]/repo`");
            }
        }
        SourceKind::Url => {
            // A fixed URL or a URL TEMPLATE (may contain {version}/{os}/{arch}).
            if !(locator.starts_with("http://") || locator.starts_with("https://")) {
                bail!("url locator `{locator}` must be an http(s) URL");
            }
        }
        SourceKind::Pypi | SourceKind::Npm | SourceKind::Cargo | SourceKind::Pixi => {
            if locator.contains(char::is_whitespace) {
                bail!("{kind} package name `{locator}` must not contain whitespace");
            }
        }
        SourceKind::Go => {
            // module path, optionally `@version`.
            if !locator.contains('.') && !locator.contains('/') {
                bail!("go locator `{locator}` should be a module path (e.g. example.com/cmd/tool@latest)");
            }
        }
    }
    Ok(())
}

/// Order discovered executable names: `primary` first, then the rest sorted.
///
/// The head of `install_paths` is load-bearing — version backfill probes ONLY
/// `install_paths[0]` (`cli.rs`), and an auxiliary alias need not answer
/// `--version` at all. npm's `wrangler` ships `cf-wrangler`/`wrangler`/
/// `wrangler2` and `cf-wrangler` rejects every probe flag; conda's `vim` exposes
/// `ex` ahead of `vim` alphabetically. Electing either would leave the record at
/// the `latest` sentinel and make `decide_action` reinstall on every upgrade.
///
/// Sorting the remainder keeps state diffs stable, since neither npm's `bin` map
/// nor pixi's `exposed` list guarantees an order across versions.
pub(crate) fn order_exes(mut exes: Vec<String>, primary: &str) -> Vec<String> {
    exes.sort();
    if let Some(pos) = exes.iter().position(|e| e == primary) {
        exes[..=pos].rotate_right(1);
    }
    exes
}

/// Outcome of an install/upgrade operation, used to update state.
#[derive(Debug, Clone)]
pub struct InstallOutcome {
    pub installed_version: String,
    pub resolved_asset: Option<String>,
    pub install_paths: Vec<std::path::PathBuf>,
    /// Kept archive tree backing `install_paths` (url `keep_tree`), else `None`.
    pub install_root: Option<std::path::PathBuf>,
    pub sha256: Option<String>,
}

/// Interface for release-family handlers driven by the engine (github). The
/// command/HTTP-based sources (uv/npm/cargo/go/url) expose free `install`
/// functions instead, since they need the `CommandRunner`/`HttpClient` seams
/// and per-source options rather than a uniform object.
pub trait Source {
    /// Resolve and install the tool, returning what was installed.
    fn install(&self, tool: &ToolConfig, runner: &dyn CommandRunner) -> Result<InstallOutcome>;
}

/// Directory under the data dir holding each `keep_tree` tool's kept archive
/// trees (`<data_dir>/trees/<name>`).
pub const TREES_DIR: &str = "trees";

/// Unlink a record's tracked files directly (safe: they are ubix-tracked).
/// Used for file-based sources (github/gitlab/url/go) whose removal is just an
/// unlink. Tool-managed sources (uv/cargo/npm) are handled by the CLI via their
/// own uninstall commands.
pub fn unlink_tracked(record: &ToolRecord) -> Result<()> {
    for p in &record.install_paths {
        // `symlink_metadata`, not `exists`: a `keep_tree` link whose tree is
        // already gone is dangling but still ours to remove.
        if p.symlink_metadata().is_ok() {
            std::fs::remove_file(p)
                .map_err(|e| anyhow::anyhow!("removing {}: {e}", p.display()))?;
        }
    }
    if let Some(root) = &record.install_root {
        remove_tree_root(root)?;
    }
    Ok(())
}

/// Delete a record's `install_root` — only ever a `<data_dir>/trees/<name>`
/// dir, whatever state says.
fn remove_tree_root(root: &std::path::Path) -> Result<()> {
    let is_tree = root.parent().and_then(|p| p.file_name()) == Some(TREES_DIR.as_ref());
    if !is_tree {
        bail!("refusing to delete {}: not a ubix tree directory", root.display());
    }
    if root.symlink_metadata().is_ok() {
        std::fs::remove_dir_all(root)
            .map_err(|e| anyhow::anyhow!("removing {}: {e}", root.display()))?;
    }
    Ok(())
}

/// After `new` replaced `old` in the SAVED state (any source): drop what
/// `old`'s kept tree leaves behind — its links `new` no longer tracks (only
/// symlinks pointing into that tree), and the tree itself unless `new` keeps
/// the same root (`keep_tree` dropped, source switched). Runs after the save so
/// state never names a deleted tree; best-effort, a leftover only costs disk.
pub fn retire_replaced_tree(old: Option<&ToolRecord>, new: &ToolRecord) {
    let Some(root) = old.and_then(|o| o.install_root.as_ref()) else {
        return;
    };
    let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
    for p in old.into_iter().flat_map(|o| &o.install_paths) {
        let into_tree = std::fs::read_link(p)
            .is_ok_and(|t| t.starts_with(&canon) || t.starts_with(root));
        if into_tree && !new.install_paths.contains(p) {
            if let Err(e) = std::fs::remove_file(p) {
                crate::step!("warning: could not remove old link {}: {e}", p.display());
            }
        }
    }
    if new.install_root.as_ref() != Some(root) {
        if let Err(e) = remove_tree_root(root) {
            crate::step!("warning: could not remove old tree: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(spec: &str) -> ParsedSpec {
        parse_spec(spec, SourceKind::Github).unwrap()
    }

    #[test]
    fn order_exes_puts_primary_first() {
        // npm: `wrangler` ships cf-wrangler/wrangler/wrangler2. Plain sorting
        // elects `cf-wrangler`, which answers none of the probe flags, so version
        // backfill (which reads install_paths[0]) would silently fail and the tool
        // would be reinstalled on every upgrade.
        assert_eq!(
            order_exes(
                vec!["wrangler2".into(), "cf-wrangler".into(), "wrangler".into()],
                "wrangler"
            ),
            vec!["wrangler", "cf-wrangler", "wrangler2"]
        );
        // conda: `vim` exposes `ex`/`view`/`vim`/`xxd`; `ex` sorts first.
        assert_eq!(
            order_exes(
                vec!["xxd".into(), "ex".into(), "vim".into(), "view".into()],
                "vim"
            ),
            vec!["vim", "ex", "view", "xxd"]
        );
        // No exe matches the package name (conda `bubblewrap` exposes only
        // `bwrap`) → sorted, nothing promoted.
        assert_eq!(
            order_exes(vec!["bwrap".into()], "bubblewrap"),
            vec!["bwrap"]
        );
        assert_eq!(order_exes(vec!["b".into(), "a".into()], "pkg"), vec!["a", "b"]);
    }

    #[test]
    fn all_prefixes() {
        assert_eq!(p("github:eza-community/eza").source, SourceKind::Github);
        assert_eq!(p("gitlab:group/repo").source, SourceKind::Gitlab);
        assert_eq!(
            p("url:https://example.com/x-linux-x86_64.tar.gz").source,
            SourceKind::Url
        );
        // `template:`/`http:` are aliases that parse to Url.
        assert_eq!(p("template:https://h/{version}/bin").source, SourceKind::Url);
        assert_eq!(p("pypi:ruff").source, SourceKind::Pypi);
        assert_eq!(p("npm:pnpm").source, SourceKind::Npm);
        assert_eq!(p("cargo:somecli").source, SourceKind::Cargo);
        assert_eq!(p("go:example.com/cmd/tool@latest").source, SourceKind::Go);
        assert_eq!(p("pixi:ripgrep").source, SourceKind::Pixi);
    }

    #[test]
    fn url_locator_keeps_colons() {
        let parsed = p("url:https://example.com:8443/x.tar.gz");
        assert_eq!(parsed.source, SourceKind::Url);
        assert_eq!(parsed.locator, "https://example.com:8443/x.tar.gz");
    }

    #[test]
    fn template_prefix_is_url_alias_and_keeps_template_locator() {
        let parsed = p("template:https://h/{version}/{os}-{arch}/claude");
        assert_eq!(parsed.source, SourceKind::Url);
        assert_eq!(parsed.locator, "https://h/{version}/{os}-{arch}/claude");
    }

    #[test]
    fn http_and_template_prefixes_are_backcompat_aliases_for_url() {
        // Legacy `http:`/`template:` parse to Url (kept-for-compat aliases); the
        // canonical string is `url`.
        for spec in ["http:https://h/{version}/x", "template:https://h/{version}/x"] {
            let parsed = p(spec);
            assert_eq!(parsed.source, SourceKind::Url);
            assert_eq!(parsed.locator, "https://h/{version}/x");
        }
        assert_eq!(SourceKind::Url.as_str(), "url");
        assert_eq!(SourceKind::Url.to_string(), "url");
    }

    #[test]
    fn template_locator_requires_scheme() {
        assert!(parse_spec("template:h/{version}/claude", SourceKind::Github).is_err());
    }

    #[test]
    fn default_source_applies_to_owner_repo() {
        let parsed = parse_spec("eza-community/eza", SourceKind::Github).unwrap();
        assert_eq!(parsed.source, SourceKind::Github);
        assert_eq!(parsed.locator, "eza-community/eza");
    }

    #[test]
    fn default_source_respected() {
        // If default were somehow gitlab, a bare owner/repo would use gitlab.
        let parsed = parse_spec("group/repo", SourceKind::Gitlab).unwrap();
        assert_eq!(parsed.source, SourceKind::Gitlab);
    }

    #[test]
    fn bare_single_word_rejected() {
        let err = parse_spec("ruff", SourceKind::Github).unwrap_err();
        assert!(err.to_string().contains("bare locator"), "{err}");
    }

    #[test]
    fn three_segment_bare_rejected() {
        assert!(parse_spec("a/b/c", SourceKind::Github).is_err());
    }

    #[test]
    fn unknown_prefix_rejected() {
        let err = parse_spec("brew:wget", SourceKind::Github).unwrap_err();
        assert!(err.to_string().contains("unknown source prefix"), "{err}");
    }

    #[test]
    fn empty_locator_rejected() {
        assert!(parse_spec("github:", SourceKind::Github).is_err());
    }

    #[test]
    fn github_requires_two_segments() {
        assert!(parse_spec("github:justrepo", SourceKind::Github).is_err());
    }

    #[test]
    fn url_requires_scheme() {
        assert!(parse_spec("url:example.com/x.tar.gz", SourceKind::Github).is_err());
    }

    #[test]
    fn gitlab_rejects_empty_segments() {
        // Empty path segments (double slash, leading/trailing slash) are invalid.
        assert!(parse_spec("gitlab:group//repo", SourceKind::Github).is_err());
        assert!(parse_spec("gitlab:/group/repo", SourceKind::Github).is_err());
        assert!(parse_spec("gitlab:group/repo/", SourceKind::Github).is_err());
        // Valid group/subgroup/repo still parses.
        assert_eq!(
            parse_spec("gitlab:group/sub/repo", SourceKind::Github).unwrap().source,
            SourceKind::Gitlab
        );
    }

    #[test]
    fn unknown_prefix_hint_lists_url() {
        // Regression: the hint is derived from all() so it never drifts.
        let err = parse_spec("brew:wget", SourceKind::Github).unwrap_err();
        assert!(err.to_string().contains("url"), "{err}");
    }

    #[test]
    fn roundtrip_all_kinds_as_str() {
        for k in [
            SourceKind::Github,
            SourceKind::Gitlab,
            SourceKind::Url,
            SourceKind::Pypi,
            SourceKind::Npm,
            SourceKind::Cargo,
            SourceKind::Go,
            SourceKind::Pixi,
        ] {
            assert_eq!(k.as_str().parse::<SourceKind>().unwrap(), k);
        }
    }

    #[test]
    fn all_covers_every_variant() {
        // Exhaustive-match guard: if a variant is added, this match fails to
        // compile until it's also listed here (and thus in `all()`).
        for k in SourceKind::all() {
            match k {
                SourceKind::Github
                | SourceKind::Gitlab
                | SourceKind::Url
                | SourceKind::Pypi
                | SourceKind::Npm
                | SourceKind::Cargo
                | SourceKind::Go
                | SourceKind::Pixi => {}
            }
        }
        // `all()` has no duplicates and matches the known count.
        assert_eq!(SourceKind::all().len(), 8);
    }

    #[test]
    fn describe_fields_nonempty_and_prefix_matches_parser() {
        for &k in SourceKind::all() {
            let info = k.describe();
            assert!(!info.prefix.is_empty(), "{k} prefix empty");
            assert!(!info.backend.is_empty(), "{k} backend empty");
            assert!(!info.summary.is_empty(), "{k} summary empty");
            assert!(!info.example.is_empty(), "{k} example empty");
            assert!(!info.location.is_empty(), "{k} location empty");
            // prefix is derived from as_str().
            assert_eq!(info.prefix, k.as_str());
            // The example spec parses to this same kind.
            let parsed = parse_spec(info.example, SourceKind::Github).unwrap();
            assert_eq!(parsed.source, k, "example `{}` parsed to {}", info.example, parsed.source);
            // The example starts with `<prefix>:`.
            assert!(
                info.example.starts_with(&format!("{}:", info.prefix)),
                "example `{}` should start with `{}:`",
                info.example,
                info.prefix
            );
        }
    }
}
