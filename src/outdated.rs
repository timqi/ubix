//! `outdated` latest-version queries (§7.1). Every query goes through the
//! `HttpClient` seam and the response parsing is a pure function, so all of it
//! is unit-tested with fixtures and no network.

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::http::HttpClient;
use crate::sources::{ParsedSpec, SourceKind};

/// The latest version for a source, or `n/a` for sources without the concept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Latest {
    Version(String),
    NotApplicable,
}

impl std::fmt::Display for Latest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Latest::Version(v) => f.write_str(v),
            Latest::NotApplicable => f.write_str("n/a"),
        }
    }
}

/// Resolve the latest version for a parsed spec via the given HTTP client.
/// `host` is the optional self-hosted gitlab base (`https://gitlab.fish`).
pub fn latest_version(
    http: &dyn HttpClient,
    spec: &ParsedSpec,
    host: Option<&str>,
) -> Result<Latest> {
    match spec.source {
        SourceKind::Github => {
            let url = format!(
                "https://api.github.com/repos/{}/releases/latest",
                spec.locator
            );
            let body = http.get_text(&url)?;
            Ok(Latest::Version(parse_github(&body)?))
        }
        SourceKind::Gitlab => {
            let base = host.unwrap_or("https://gitlab.com").trim_end_matches('/');
            // GitLab needs the URL-encoded project path as the :id.
            let encoded = urlencode(&spec.locator);
            let url = format!("{base}/api/v4/projects/{encoded}/releases");
            let body = http.get_text(&url)?;
            Ok(Latest::Version(parse_gitlab(&body)?))
        }
        SourceKind::Pypi => {
            let pkg = pkg_name(&spec.locator);
            let url = format!("https://pypi.org/pypi/{pkg}/json");
            let body = http.get_text(&url)?;
            Ok(Latest::Version(parse_pypi(&body)?))
        }
        SourceKind::Npm => {
            let pkg = npm_pkg_name(&spec.locator);
            let url = format!("https://registry.npmjs.org/{pkg}/latest");
            let body = http.get_text(&url)?;
            Ok(Latest::Version(parse_npm(&body)?))
        }
        SourceKind::Cargo => {
            let name = pkg_name(&spec.locator);
            let url = format!("https://crates.io/api/v1/crates/{name}");
            let body = http.get_text(&url)?;
            Ok(Latest::Version(parse_cargo(&body)?))
        }
        SourceKind::Go => {
            let pkg = spec.locator.split('@').next().unwrap_or(&spec.locator);
            Ok(Latest::Version(go_latest(http, pkg)?))
        }
        SourceKind::Pixi => {
            // conda has no per-package REST endpoint; use the prefix.dev GraphQL
            // API. Channel comes from a `channel::name` locator (default conda-forge).
            let (channel, name) = crate::sources::pixi::split_channel(&spec.locator);
            match crate::prefix_dev::latest_version(http, &channel, &name)? {
                Some(v) => Ok(Latest::Version(v)),
                None => Ok(Latest::NotApplicable),
            }
        }
        // url latest depends on the tool's config (templated → version_source/pin),
        // not the spec alone; the CLI routes url tools to `sources::template::latest`
        // when templated, else treats them as n/a. A bare spec here is n/a.
        SourceKind::Url => Ok(Latest::NotApplicable),
    }
}

/// Strip a version constraint (`ruff==0.6`, `ruff@1`) to the bare package name.
fn pkg_name(locator: &str) -> String {
    locator
        .split(['@', '='])
        .next()
        .unwrap_or(locator)
        .to_string()
}

/// Bare npm package name, preserving a leading `@scope/`. npm uses `@` both for
/// the scope prefix AND the version separator (`@scope/pkg@1.2.3`), so a plain
/// split-on-`@` would wrongly return `""` for scoped packages.
fn npm_pkg_name(locator: &str) -> String {
    match locator.strip_prefix('@') {
        // Scoped: `@scope/pkg[@version]` → keep `@scope/pkg`, drop a trailing
        // `@version` (the second `@`).
        Some(rest) => match rest.split_once('@') {
            Some((name, _version)) => format!("@{name}"),
            None => format!("@{rest}"),
        },
        // Unscoped: `pkg[@version]`.
        None => pkg_name(locator),
    }
}

/// Latest version for a go spec, from the module proxy.
///
/// A `go:` locator is a **package** path (`mvdan.cc/sh/v3/cmd/shfmt`), but the
/// proxy only answers for the **module** path (`mvdan.cc/sh/v3`) — asking for the
/// package path 404s, which used to surface as `skip: latest query failed` for
/// every "command inside a module" tool. The boundary is invisible in the string,
/// so try the full path and walk up one element at a time.
fn go_latest(http: &dyn HttpClient, pkg: &str) -> Result<String> {
    let candidates = go_module_candidates(pkg);
    let mut first_err = None;
    for candidate in &candidates {
        let url = format!("https://proxy.golang.org/{candidate}/@latest");
        match http.get_text(&url) {
            // 200 means this IS the module path; a bad body is a real error.
            Ok(body) => return parse_go(&body),
            Err(e) => first_err.get_or_insert(e),
        };
    }
    let tried = candidates.join(", ");
    Err(first_err
        .unwrap_or_else(|| anyhow::anyhow!("empty go module path"))
        .context(format!("no go module found for `{pkg}` (tried: {tried})")))
}

/// Module-path candidates for a package path, longest first.
///
/// Stops at a major-version element (`/vN`): the module path always carries its
/// own suffix, so stripping past it would silently answer with the **v1**
/// module's version. Never goes below two elements.
fn go_module_candidates(pkg: &str) -> Vec<String> {
    let segs: Vec<&str> = pkg.split('/').filter(|s| !s.is_empty()).collect();
    let mut out = Vec::new();
    let mut n = segs.len();
    while n >= 2 {
        out.push(segs[..n].join("/"));
        if crate::sources::go::is_version_element(segs[n - 1]) {
            break;
        }
        n -= 1;
    }
    if out.is_empty() && !segs.is_empty() {
        out.push(segs.join("/"));
    }
    out
}

/// Minimal percent-encoding for a gitlab project path (`/` → `%2F`).
fn urlencode(s: &str) -> String {
    s.replace('/', "%2F")
}

// ---- pure parsers (fixture-tested) ----

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
}

pub fn parse_github(body: &str) -> Result<String> {
    let rel: GithubRelease =
        serde_json::from_str(body).context("parsing GitHub releases/latest JSON")?;
    Ok(rel.tag_name)
}

#[derive(Deserialize)]
struct GithubReleaseAssets {
    #[serde(default)]
    assets: Vec<GithubAsset>,
}
#[derive(Deserialize)]
struct GithubAsset {
    name: String,
}

/// Parse the `assets[].name` list from a GitHub `releases/latest` payload.
pub fn parse_github_asset_names(body: &str) -> Result<Vec<String>> {
    let rel: GithubReleaseAssets =
        serde_json::from_str(body).context("parsing GitHub release assets JSON")?;
    Ok(rel.assets.into_iter().map(|a| a.name).collect())
}

/// Fetch the asset names of a GitHub repo's latest release (best-effort input to
/// the aqua matching-pruning simulation). `locator` is `owner/repo`.
pub fn github_release_asset_names(http: &dyn HttpClient, locator: &str) -> Result<Vec<String>> {
    let url = format!("https://api.github.com/repos/{locator}/releases/latest");
    let body = http.get_text(&url)?;
    parse_github_asset_names(&body)
}

#[derive(Deserialize)]
struct GithubTag {
    name: String,
}

/// Latest tag of a GitHub repo from its `tags` API — for repos that tag versions
/// without publishing Releases (aqua `version_source: github_tag`, e.g.
/// aws/aws-cli, whose `releases/latest` 404s). `locator` is `owner/repo`.
pub fn github_latest_tag(http: &dyn HttpClient, locator: &str) -> Result<String> {
    let url = format!("https://api.github.com/repos/{locator}/tags?per_page=100");
    let body = http.get_text(&url)?;
    parse_github_tags(&body).with_context(|| format!("picking the latest tag of {locator}"))
}

/// Pick the latest tag from a GitHub `tags` page: the highest STABLE version
/// (optional leading `v`, dot-separated numeric parts, no `-pre`/`+build`
/// suffix, e.g. skips `2.44.0-credsd-preview`). Only the first page (100 tags)
/// is read: GitHub's tag order is undocumented but in practice puts recent
/// version tags first. No stable version tag among them (`go1.25.3`,
/// `jq-1.7`, `weekly.…`) is an error here rather than a guessed tag that 404s
/// at download; aqua's `version_filter` is not applied. The tag is returned
/// verbatim (no `v` stripping).
pub fn parse_github_tags(body: &str) -> Result<String> {
    let tags: Vec<GithubTag> = serde_json::from_str(body).context("parsing GitHub tags JSON")?;
    if tags.is_empty() {
        bail!("repository has no tags");
    }
    tags.iter()
        .filter_map(|t| stable_version_key(&t.name).map(|k| (k, &t.name)))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, name)| name.clone())
        .with_context(|| {
            format!(
                "no stable version tag (like `1.2.3` or `v1.2.3`) among the latest {} tags \
                 (first: `{}`); pin `version` instead",
                tags.len(),
                tags[0].name
            )
        })
}

/// Numeric sort key of a stable version tag (`v1.2.3` / `2.44.0`), or `None`.
fn stable_version_key(tag: &str) -> Option<Vec<u64>> {
    let core = tag.strip_prefix('v').unwrap_or(tag);
    core.split('.').map(|p| p.parse::<u64>().ok()).collect()
}

#[derive(Deserialize)]
struct GitlabRelease {
    tag_name: String,
}

/// GitLab `/releases` returns an array ordered newest-first.
pub fn parse_gitlab(body: &str) -> Result<String> {
    let rels: Vec<GitlabRelease> =
        serde_json::from_str(body).context("parsing GitLab releases JSON")?;
    rels.into_iter()
        .next()
        .map(|r| r.tag_name)
        .context("GitLab project has no releases")
}

#[derive(Deserialize)]
struct PypiJson {
    info: PypiInfo,
}
#[derive(Deserialize)]
struct PypiInfo {
    version: String,
}

pub fn parse_pypi(body: &str) -> Result<String> {
    let j: PypiJson = serde_json::from_str(body).context("parsing PyPI JSON")?;
    Ok(j.info.version)
}

#[derive(Deserialize)]
struct NpmLatest {
    version: String,
}

pub fn parse_npm(body: &str) -> Result<String> {
    let j: NpmLatest = serde_json::from_str(body).context("parsing npm latest JSON")?;
    Ok(j.version)
}

#[derive(Deserialize)]
struct CargoJson {
    #[serde(rename = "crate")]
    krate: CargoCrate,
}
#[derive(Deserialize)]
struct CargoCrate {
    max_stable_version: Option<String>,
    max_version: Option<String>,
}

pub fn parse_cargo(body: &str) -> Result<String> {
    let j: CargoJson = serde_json::from_str(body).context("parsing crates.io JSON")?;
    j.krate
        .max_stable_version
        .or(j.krate.max_version)
        .context("crates.io response has no version")
}

#[derive(Deserialize)]
struct GoLatest {
    #[serde(rename = "Version")]
    version: String,
}

pub fn parse_go(body: &str) -> Result<String> {
    let j: GoLatest = serde_json::from_str(body).context("parsing go proxy @latest JSON")?;
    Ok(j.version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::MockHttp;

    #[test]
    fn github_json() {
        assert_eq!(
            parse_github(r#"{"tag_name":"v0.18.21","name":"eza"}"#).unwrap(),
            "v0.18.21"
        );
    }

    #[test]
    fn github_tags_pick_highest_stable() {
        // Prerelease tags are skipped even when listed first; versions compare
        // numerically (2.44.0 > 2.9.9), and the tag comes back verbatim.
        let body = r#"[{"name":"2.45.0-credsd-preview"},{"name":"2.9.9"},
                       {"name":"2.44.0"},{"name":"1.99.0"},{"name":"nightly"}]"#;
        assert_eq!(parse_github_tags(body).unwrap(), "2.44.0");
        let body = r#"[{"name":"v1.10.0"},{"name":"v1.9.0"}]"#;
        assert_eq!(parse_github_tags(body).unwrap(), "v1.10.0");
    }

    #[test]
    fn github_tags_without_stable_version_error() {
        // golang/go-shaped: no plain numeric tag → fail at discovery, not with
        // a download 404 for a guessed `weekly.…` tag.
        let err = parse_github_tags(r#"[{"name":"weekly.2012-03-27"},{"name":"go1.25.3"}]"#)
            .unwrap_err();
        assert!(format!("{err:#}").contains("no stable version tag"), "{err:#}");
        assert!(format!("{:#}", parse_github_tags("[]").unwrap_err()).contains("no tags"));
    }

    #[test]
    fn github_latest_tag_queries_tags_api() {
        let http = MockHttp::new().with_text(
            "https://api.github.com/repos/aws/aws-cli/tags?per_page=100",
            r#"[{"name":"2.44.0"}]"#,
        );
        assert_eq!(github_latest_tag(&http, "aws/aws-cli").unwrap(), "2.44.0");
    }

    #[test]
    fn gitlab_array_newest_first() {
        let body = r#"[{"tag_name":"v2.0.0"},{"tag_name":"v1.0.0"}]"#;
        assert_eq!(parse_gitlab(body).unwrap(), "v2.0.0");
    }

    #[test]
    fn gitlab_empty_errors() {
        assert!(parse_gitlab("[]").is_err());
    }

    #[test]
    fn pypi_json() {
        let body = r#"{"info":{"version":"0.6.9","name":"ruff"},"releases":{}}"#;
        assert_eq!(parse_pypi(body).unwrap(), "0.6.9");
    }

    #[test]
    fn npm_json() {
        assert_eq!(parse_npm(r#"{"version":"9.1.0","name":"pnpm"}"#).unwrap(), "9.1.0");
    }

    #[test]
    fn cargo_prefers_max_stable() {
        let body = r#"{"crate":{"max_stable_version":"1.2.3","max_version":"1.3.0-beta"}}"#;
        assert_eq!(parse_cargo(body).unwrap(), "1.2.3");
    }

    #[test]
    fn cargo_falls_back_to_max_version() {
        let body = r#"{"crate":{"max_version":"0.9.0"}}"#;
        assert_eq!(parse_cargo(body).unwrap(), "0.9.0");
    }

    #[test]
    fn go_json() {
        let body = r#"{"Version":"v1.4.0","Time":"2026-01-01T00:00:00Z"}"#;
        assert_eq!(parse_go(body).unwrap(), "v1.4.0");
    }

    #[test]
    fn go_module_candidates_walk_up_and_stop_at_the_version_element() {
        // A command inside a module: walk up to the module root.
        assert_eq!(
            go_module_candidates("mvdan.cc/sh/v3/cmd/shfmt"),
            vec![
                "mvdan.cc/sh/v3/cmd/shfmt",
                "mvdan.cc/sh/v3/cmd",
                "mvdan.cc/sh/v3",
            ]
        );
        // Stops AT `/v3` — `mvdan.cc/sh` is the v1 module and would answer with
        // the wrong major version.
        assert!(!go_module_candidates("mvdan.cc/sh/v3/cmd/shfmt")
            .contains(&"mvdan.cc/sh".to_string()));
        // Already a module path with a version suffix → a single candidate.
        assert_eq!(
            go_module_candidates("github.com/mikefarah/yq/v4"),
            vec!["github.com/mikefarah/yq/v4"]
        );
        // No version element → walk down to two elements.
        assert_eq!(
            go_module_candidates("example.com/cmd/tool"),
            vec!["example.com/cmd/tool", "example.com/cmd"]
        );
    }

    #[test]
    fn go_latest_falls_back_to_the_module_path() {
        // Only the module root answers; the package path 404s (unknown to the mock).
        let http = MockHttp::new().with_text(
            "https://proxy.golang.org/mvdan.cc/sh/v3/@latest",
            r#"{"Version":"v3.13.1"}"#,
        );
        let spec = ParsedSpec {
            source: SourceKind::Go,
            locator: "mvdan.cc/sh/v3/cmd/shfmt@latest".into(),
        };
        assert_eq!(
            latest_version(&http, &spec, None).unwrap(),
            Latest::Version("v3.13.1".into())
        );
    }

    #[test]
    fn go_latest_uses_the_full_path_when_it_resolves() {
        let http = MockHttp::new().with_text(
            "https://proxy.golang.org/github.com/mikefarah/yq/v4/@latest",
            r#"{"Version":"v4.44.3"}"#,
        );
        let spec = ParsedSpec {
            source: SourceKind::Go,
            locator: "github.com/mikefarah/yq/v4@latest".into(),
        };
        assert_eq!(
            latest_version(&http, &spec, None).unwrap(),
            Latest::Version("v4.44.3".into())
        );
    }

    #[test]
    fn go_latest_reports_every_path_it_tried() {
        let spec = ParsedSpec {
            source: SourceKind::Go,
            locator: "example.com/cmd/tool@latest".into(),
        };
        let err = latest_version(&MockHttp::new(), &spec, None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("no go module found for `example.com/cmd/tool`"), "{msg}");
        assert!(msg.contains("example.com/cmd/tool, example.com/cmd"), "{msg}");
    }

    #[test]
    fn url_is_not_applicable() {
        let http = MockHttp::new();
        let spec = ParsedSpec {
            source: SourceKind::Url,
            locator: "https://x/y.tar.gz".into(),
        };
        assert_eq!(latest_version(&http, &spec, None).unwrap(), Latest::NotApplicable);
    }

    #[test]
    fn latest_version_dispatches_url_and_parses() {
        let http = MockHttp::new().with_text(
            "https://api.github.com/repos/eza-community/eza/releases/latest",
            r#"{"tag_name":"v0.20.0"}"#,
        );
        let spec = ParsedSpec {
            source: SourceKind::Github,
            locator: "eza-community/eza".into(),
        };
        assert_eq!(
            latest_version(&http, &spec, None).unwrap(),
            Latest::Version("v0.20.0".into())
        );
    }

    #[test]
    fn gitlab_encodes_project_path_and_uses_host() {
        let http = MockHttp::new().with_text(
            "https://gitlab.fish/api/v4/projects/group%2Fsub%2Frepo/releases",
            r#"[{"tag_name":"v3.1.0"}]"#,
        );
        let spec = ParsedSpec {
            source: SourceKind::Gitlab,
            locator: "group/sub/repo".into(),
        };
        assert_eq!(
            latest_version(&http, &spec, Some("https://gitlab.fish")).unwrap(),
            Latest::Version("v3.1.0".into())
        );
    }

    #[test]
    fn pkg_name_strips_constraints() {
        assert_eq!(pkg_name("ruff==0.6"), "ruff");
        assert_eq!(pkg_name("ripgrep"), "ripgrep");
    }

    #[test]
    fn npm_pkg_name_preserves_scope() {
        assert_eq!(npm_pkg_name("pnpm"), "pnpm");
        assert_eq!(npm_pkg_name("pnpm@9.1.0"), "pnpm");
        assert_eq!(npm_pkg_name("@babel/core"), "@babel/core");
        assert_eq!(npm_pkg_name("@babel/core@7.24.0"), "@babel/core");
    }

    #[test]
    fn npm_scoped_package_queries_correct_url() {
        let http = MockHttp::new().with_text(
            "https://registry.npmjs.org/@babel/core/latest",
            r#"{"version":"7.24.0","name":"@babel/core"}"#,
        );
        let spec = ParsedSpec {
            source: SourceKind::Npm,
            locator: "@babel/core".into(),
        };
        assert_eq!(
            latest_version(&http, &spec, None).unwrap(),
            Latest::Version("7.24.0".into())
        );
    }
}
