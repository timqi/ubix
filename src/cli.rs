//! Clap CLI definition (§7) and command dispatch.

use std::collections::BTreeSet;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};

use crate::bootstrap;
use crate::config::{Config, ToolConfig};
use crate::engine::UbiEngine;
use crate::hooks::{self, Hook};
use crate::http::{HttpClient, ReqwestClient};
use crate::outdated::{self, Latest};
use crate::parallel;
use crate::paths::Paths;
use crate::remove;
use crate::report::{self, Action, UpgradeEntry};
use crate::runner::{CommandRunner, SystemRunner};
use crate::sources::github::GithubSource;
use crate::sources::template as template_source;
use crate::sources::{
    self, cargo, gitlab, go, npm, parse_spec, pixi, url, uv, Source, SourceKind, TREES_DIR,
};
use crate::state::{LockedState, ToolRecord};

/// ubix — declarative binary/CLI tool installer & tracker.
#[derive(Debug, Parser)]
#[command(
    name = "ubix",
    version = env!("UBIX_VERSION"),
    long_version = concat!(
        env!("UBIX_VERSION"),
        "\ncommit ", env!("UBIX_GIT_SHA"),
        " (", env!("UBIX_COMMIT_DATE"), ")"
    ),
    about,
    long_about = None
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    /// Suppress progress output (only the final result on stdout).
    #[arg(short, long, global = true)]
    pub quiet: bool,

    /// Show more detail, including dependency logs (ubi asset selection, etc.).
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Assume "yes" for interactive prompts (e.g. auto-run a missing toolchain's
    /// `ubix bootstrap`). Required to bootstrap in non-interactive contexts.
    #[arg(short = 'y', long, global = true)]
    pub yes: bool,

    /// Emit one machine-readable JSON document on stdout instead of the human
    /// report (progress still goes to stderr). Supported by `list` and
    /// `upgrade`; any other command errors out.
    #[arg(long, global = true)]
    pub json: bool,
}

impl Cli {
    /// Resolve the effective verbosity from the global flags (`--quiet` wins).
    pub fn verbosity(&self) -> crate::progress::Verbosity {
        use crate::progress::Verbosity;
        if self.quiet {
            Verbosity::Quiet
        } else if self.verbose {
            Verbosity::Verbose
        } else {
            Verbosity::Normal
        }
    }
}

#[derive(Debug, Subcommand)]
// `Add` carries the most flags (it's the richest subcommand); the size gap to
// the other variants is expected for a clap args enum and boxing an `Args`
// struct is not supported by the derive.
#[allow(clippy::large_enum_variant)]
pub enum Command {
    /// Add a tool (writes config and installs immediately). Spec syntax per PRD §4.2.
    Add(AddArgs),
    /// Uninstall one or more tools and remove them from config (only removes
    /// state-tracked files).
    Remove(RemoveArgs),
    #[command(
        about = "Install missing, upgrade to latest, and converge pinned tools.",
        long_about = "Install missing, upgrade to latest, and converge pinned tools.\n\nActs on the named tools, or every declared tool with --all (one of the two is required). A tool already at its target version is skipped; --force reinstalls it. Pinned `tag`/`version` tools converge to the pin. --dry-run reports installed vs latest and the chosen action without touching anything. --prune removes orphans (in state but not config). --node-lts first moves the fnm default node to the latest LTS (npm tools are then reinstalled on it); systemd units that hard-code the old node path must be updated to match."
    )]
    Upgrade(UpgradeArgs),
    /// List declared and installed tools.
    List,
    /// Show source, paths, and parameters for a tool.
    Info(InfoArgs),
    /// Open config.toml in $EDITOR.
    Edit,
    /// Check underlying tools and PATH readiness.
    Doctor,
    /// Bootstrap a language toolchain/runtime (rust|go|python|nodejs|pixi).
    Bootstrap(BootstrapArgs),
    /// List supported spec prefixes and their install backends.
    Sources,
    /// Search the aqua-registry and print (or add) a generated `github:` config.
    Search(SearchArgs),
}

/// The subcommand name as typed, for error messages.
fn command_name(cmd: &Command) -> &'static str {
    match cmd {
        Command::Add(_) => "add",
        Command::Remove(_) => "remove",
        Command::Upgrade(_) => "upgrade",
        Command::List => "list",
        Command::Info(_) => "info",
        Command::Edit => "edit",
        Command::Doctor => "doctor",
        Command::Bootstrap(_) => "bootstrap",
        Command::Sources => "sources",
        Command::Search(_) => "search",
    }
}

/// Whether a command has a `--json` document form (§7.2). Everything else must
/// reject `--json` instead of silently ignoring it.
fn json_supported(cmd: &Command) -> bool {
    matches!(cmd, Command::List | Command::Upgrade(_))
}

#[derive(Debug, Args)]
pub struct AddArgs {
    /// `$source:$locator` spec (e.g. github:owner/repo, pypi:ruff).
    pub spec: String,
    /// Explicit tool name (defaults to derived from the locator).
    #[arg(long)]
    pub name: Option<String>,
    /// Asset disambiguation substring (single-platform). For a cross-platform
    /// per-OS/arch table, edit `[tools.<name>.matching]` in config.toml.
    #[arg(long)]
    pub matching: Option<String>,
    #[arg(long)]
    pub exe: Option<String>,
    /// Comma-separated multi-exe list.
    #[arg(long, value_delimiter = ',')]
    pub exes: Option<Vec<String>>,
    #[arg(long)]
    pub tag: Option<String>,
    #[arg(long)]
    pub host: Option<String>,
    #[arg(long)]
    pub version: Option<String>,
    /// Rename the installed executable.
    #[arg(long)]
    pub rename: Option<String>,
    /// (template source) alternate URL template used on Linux+musl.
    #[arg(long)]
    pub url_musl: Option<String>,
    /// (template source) alternate URL template used on macOS.
    #[arg(long)]
    pub url_darwin: Option<String>,
    /// (template source) where to discover the version, e.g. github:owner/repo
    /// (latest release) or github_tag:owner/repo (latest tag).
    #[arg(long)]
    pub version_source: Option<String>,
    /// (template source) runtime-arch → url-token override, repeatable, e.g. --arch-replace amd64=x64.
    #[arg(long, value_name = "K=V")]
    pub arch_replace: Vec<String>,
    /// (template source) runtime-os → url-token override, repeatable, e.g. --os-replace darwin=macOS.
    #[arg(long, value_name = "K=V")]
    pub os_replace: Vec<String>,
    /// Overwrite an existing tool of the same name (reinstall + replace config entry).
    #[arg(long)]
    pub force: bool,
    /// Block waiting for the state lock instead of failing fast.
    #[arg(long)]
    pub wait: bool,
}

#[derive(Debug, Args)]
pub struct RemoveArgs {
    /// Tool names to uninstall; at least one. Each is removed independently — a
    /// failure on one does not abort the others.
    #[arg(required = true)]
    pub names: Vec<String>,
    /// Adopt an untracked file into state and then remove it (§8.5).
    #[arg(long)]
    pub force: bool,
    #[arg(long)]
    pub wait: bool,
}

#[derive(Debug, Args)]
pub struct UpgradeArgs {
    /// Tool names to upgrade/converge; omit with --all to act on every declared
    /// tool. Names may include orphans (state-only) when combined with --prune.
    pub names: Vec<String>,
    /// Act on every declared tool (plus orphans in scope).
    #[arg(long)]
    pub all: bool,
    /// Re-install even when already at the target version / pinned tag (§8.4).
    #[arg(long)]
    pub force: bool,
    /// Report installed vs latest and the chosen action without changing
    /// anything (read-only; no state lock, no install, no write).
    #[arg(long)]
    pub dry_run: bool,
    /// Remove orphaned tools in scope (state has it, config does not) (§8.3).
    #[arg(long)]
    pub prune: bool,
    /// First follow the latest Node LTS: `fnm install --lts` and, if it differs
    /// from the current fnm default, make it the default; npm tools in scope
    /// are then reinstalled on the new node. No-op when the LTS is unchanged.
    /// NOTE: this changes the fnm default node — systemd units (or anything
    /// else) that hard-code the old node's path must be updated to match.
    #[arg(long)]
    pub node_lts: bool,
    /// Block waiting for the state lock instead of failing fast.
    #[arg(long)]
    pub wait: bool,
}

#[derive(Debug, Args)]
pub struct InfoArgs {
    pub name: String,
}

#[derive(Debug, Args)]
pub struct BootstrapArgs {
    /// Toolchain/runtime to bootstrap: <rust|go|python|nodejs|pixi>.
    pub target: String,
    #[arg(long)]
    pub reinstall: bool,
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    /// `owner/repo` (direct lookup) or a repo-name substring (root-index search).
    pub query: String,
    /// Write the generated config and install immediately (like `add`).
    #[arg(long)]
    pub add: bool,
    /// Explicit tool name (defaults to the aqua command name / repo).
    #[arg(long)]
    pub name: Option<String>,
    /// Only search conda packages (prefix.dev, all channels). By default search
    /// queries BOTH aqua-registry (github:) and prefix.dev (pixi:) in parallel.
    #[arg(long, conflicts_with = "aqua")]
    pub pixi: bool,
    /// Only search the aqua-registry (github:). By default both backends run.
    #[arg(long)]
    pub aqua: bool,
    /// With pixi results: restrict to a single channel (e.g. `bioconda`,
    /// `robostack`). Omit to search every prefix.dev channel.
    #[arg(long)]
    pub channel: Option<String>,
    /// Block waiting for the state lock instead of failing fast (with --add).
    #[arg(long)]
    pub wait: bool,
    /// Force a fresh download of the aqua root index, ignoring the local cache
    /// TTL (default: reuse a cache younger than 24h to avoid rate limits).
    #[arg(long)]
    pub refresh: bool,
}

/// Shared context for command execution.
pub struct App {
    pub paths: Paths,
    pub runner: Box<dyn CommandRunner>,
    pub http: Box<dyn HttpClient>,
    /// Effective verbosity (also mirrored into the global used by `step!`).
    pub verbosity: crate::progress::Verbosity,
    /// Skip interactive confirmation (from `--yes`); auto-runs bootstrap prompts.
    pub assume_yes: bool,
    /// `--json`: stdout belongs to a single JSON document, so no human line may
    /// be printed there (see [`App::say`]).
    pub json: bool,
}

impl App {
    pub fn new(
        verbosity: crate::progress::Verbosity,
        assume_yes: bool,
        json: bool,
    ) -> Result<Self> {
        // Keep the global (consulted by the step!/detail! macros) in sync.
        crate::progress::set_verbosity(verbosity);
        Ok(Self {
            paths: Paths::resolve()?,
            runner: Box::new(SystemRunner::new()),
            http: Box::new(ReqwestClient::new()),
            verbosity,
            assume_yes,
            json,
        })
    }

    /// Print a human-facing result line on stdout — suppressed under `--json`,
    /// which reserves stdout for exactly one JSON document.
    fn say(&self, line: impl AsRef<str>) {
        if !self.json {
            println!("{}", line.as_ref());
        }
    }

    pub fn run(&self, cli: Cli) -> Result<()> {
        // Fail loudly rather than silently ignoring `--json` on a command that
        // has no machine-readable form.
        if self.json && !json_supported(&cli.command) {
            bail!(
                "`--json` is not supported by `ubix {}`; only `list` and `upgrade` emit JSON",
                command_name(&cli.command)
            );
        }
        match cli.command {
            Command::Add(a) => self.cmd_add(a),
            Command::Remove(a) => self.cmd_remove(a),
            Command::Upgrade(a) => self.cmd_upgrade(a),
            Command::List => self.cmd_list(),
            Command::Info(a) => self.cmd_info(a),
            Command::Edit => self.cmd_edit(),
            Command::Doctor => self.cmd_doctor(),
            Command::Bootstrap(a) => self.cmd_bootstrap(a),
            Command::Sources => self.cmd_sources(),
            Command::Search(a) => self.cmd_search(a),
        }
    }

    // ---- add ----
    fn cmd_add(&self, args: AddArgs) -> Result<()> {
        // aqua: prefix is intercepted BEFORE parse_spec (§8): resolve the aqua
        // package into a synthesized `github:` ToolConfig, then take the normal
        // add flow. `aqua:` never reaches parse_spec/SourceKind.
        if let Some(rest) = args.spec.strip_prefix("aqua:") {
            // aqua synthesizes matching/exe/rename/version-source/etc. FROM the
            // registry, so per-tool shaping flags would be silently dropped.
            // Reject them explicitly (only --name/--force/--wait apply here).
            let ignored: [(&str, bool); 12] = [
                ("--matching", args.matching.is_some()),
                ("--exe", args.exe.is_some()),
                ("--exes", args.exes.is_some()),
                ("--tag", args.tag.is_some()),
                ("--host", args.host.is_some()),
                ("--version", args.version.is_some()),
                ("--rename", args.rename.is_some()),
                ("--url-musl", args.url_musl.is_some()),
                ("--url-darwin", args.url_darwin.is_some()),
                ("--version-source", args.version_source.is_some()),
                ("--arch-replace", !args.arch_replace.is_empty()),
                ("--os-replace", !args.os_replace.is_empty()),
            ];
            let set: Vec<&str> = ignored.iter().filter(|(_, s)| *s).map(|(f, _)| *f).collect();
            if !set.is_empty() {
                bail!(
                    "`aqua:` synthesizes tool settings from the registry; \
                     these flags are not supported with it: {}. \
                     Add without them, then `ubix edit` to customize.",
                    set.join(", ")
                );
            }
            let (owner, repo) = split_owner_repo(rest.trim())?;
            step!("resolving aqua:{owner}/{repo}");
            let (name, tool) =
                crate::aqua::resolve_package(self.http.as_ref(), &owner, &repo, args.name.as_deref())?;
            return self.persist_and_install(name, tool, args.force, args.wait);
        }

        let mut tool = ToolConfig::from_spec(args.spec.clone());
        tool.matching = args.matching.map(crate::config::PlatformString::One);
        tool.exe = args.exe;
        tool.exes = args.exes;
        tool.tag = args.tag;
        tool.host = args.host;
        tool.version = args.version;
        tool.rename = args.rename;
        // http-source fields.
        tool.url_musl = args.url_musl;
        tool.url_darwin = args.url_darwin;
        tool.version_source = args.version_source;
        if !args.arch_replace.is_empty() {
            tool.arch_replace = Some(parse_kv_pairs(&args.arch_replace)?);
        }
        if !args.os_replace.is_empty() {
            tool.os_replace = Some(parse_kv_pairs(&args.os_replace)?);
        }

        let default_source = Config::load_or_default(&self.paths.config_file())?
            .settings
            .default_source_kind()?;
        let parsed = parse_spec(&args.spec, default_source)
            .with_context(|| format!("invalid spec `{}`", args.spec))?;
        let name = args.name.clone().unwrap_or_else(|| derive_name(&parsed.locator));

        self.persist_and_install(name, tool, args.force, args.wait)
    }

    /// Shared install-first-then-persist flow used by `add` and `search --add`:
    /// take the lock, guard existence, install via the tool's source, then write
    /// state + config. `tool.spec` decides the source (aqua synthesizes a
    /// `github:` spec upstream, so this stays source-agnostic).
    fn persist_and_install(
        &self,
        name: String,
        tool: ToolConfig,
        force: bool,
        wait: bool,
    ) -> Result<()> {
        let cfg_path = self.paths.config_file();

        // Resolve the source (for validation + the final message) and ensure the
        // language toolchain it rides on exists BEFORE taking the state lock —
        // bootstrap takes its own lock, and it may also mutate config (adds
        // fnm/uv/pixi), so we (re)load config fresh afterwards.
        let default_source = {
            let cfg = Config::load_or_default(&cfg_path)?;
            cfg.settings.default_source_kind()?
        };
        let parsed = parse_spec(&tool.spec, default_source)
            .with_context(|| format!("invalid spec `{}`", tool.spec))?;
        self.ensure_toolchain(parsed.source)?;

        let mut locked = LockedState::acquire(&self.paths.state_file(), wait)?;
        let mut cfg = Config::load_or_default(&cfg_path)?;

        // Existence guard: refuse to clobber an existing declaration unless --force.
        if cfg.tools.contains_key(&name) && !force {
            bail!(
                "tool `{name}` already exists in config; use `ubix upgrade {name}` to reinstall, \
                 or `ubix add --force` to overwrite its parameters"
            );
        }

        // Install first, then persist state + config so we never record a failed install.
        // `--force` overwrites an existing declaration and must force a real
        // reinstall (e.g. `uv tool install --reinstall`), otherwise a tool whose
        // manager already has it (uv/cargo/npm) reports "already installed" and
        // never relinks its entry points into our bin dir.
        let record = self.install_tool(&cfg, &name, &tool, force)?;
        let version = record.installed_version.clone();
        let install_paths = record.install_paths.clone();
        let old = locked.state.tools.insert(name.clone(), record.clone());
        locked.save()?;
        sources::retire_replaced_tree(old.as_ref(), &record);

        cfg.tools.insert(name.clone(), tool.clone());
        cfg.save(&cfg_path)?;
        // stdout: machine-facing result, augmented with the resolved version.
        println!("added `{name}` ({}) {version}", parsed.source);
        // The install is recorded either way; a failing hook is the run's error.
        self.run_post_install(&cfg, &name, &tool, &install_paths)
    }

    /// Run a tool's `post_install` hook (if declared) against the binaries the
    /// install just recorded. Callers invoke this only after state is saved: the
    /// binary stays installed whether or not the hook succeeds.
    fn run_post_install(
        &self,
        cfg: &Config,
        name: &str,
        tool: &ToolConfig,
        install_paths: &[std::path::PathBuf],
    ) -> Result<()> {
        let Some(argv) = &tool.post_install else {
            return Ok(());
        };
        let missing = hooks::missing_binaries(install_paths);
        if !missing.is_empty() {
            bail!(
                "post_install hook for `{name}` not run: {} is not on disk",
                missing[0].display()
            );
        }
        step!("running {}", hooks::describe(Hook::PostInstall, argv));
        hooks::run(
            self.runner.as_ref(),
            Hook::PostInstall,
            argv,
            &cfg.settings.install_dir_path(),
            install_paths,
        )
    }

    // ---- remove ----
    fn cmd_remove(&self, args: RemoveArgs) -> Result<()> {
        let cfg_path = self.paths.config_file();
        let mut locked = LockedState::acquire(&self.paths.state_file(), args.wait)?;
        let mut cfg = Config::load_or_default(&cfg_path)?;

        // One lock for the whole batch. Names are de-duplicated: the second pass
        // over a name would fail with a confusing "not tracked" error.
        let names = dedup_names(&args.names);
        let mut failures: Vec<(String, anyhow::Error)> = Vec::new();
        for name in &names {
            match remove::remove_tool(
                &mut cfg,
                &mut locked.state,
                self.runner.as_ref(),
                name,
                args.force,
            ) {
                Ok(()) => {
                    // Persist after each success so a later failure never undoes
                    // (or hides) the removals that already happened.
                    locked.save()?;
                    cfg.save(&cfg_path)?;
                    println!("removed `{name}`");
                }
                // A bad name must not sink the rest of the batch.
                Err(e) => failures.push((name.clone(), e)),
            }
        }

        match failures.len() {
            0 => Ok(()),
            // Single target: surface its error verbatim (unchanged behavior).
            _ if names.len() == 1 => Err(failures.remove(0).1),
            n => {
                for (name, e) in &failures {
                    eprintln!("error: removing `{name}`: {e:#}");
                }
                let failed: Vec<&str> = failures.iter().map(|(n, _)| n.as_str()).collect();
                bail!(
                    "failed to remove {n} of {} tool(s): {}",
                    names.len(),
                    failed.join(", ")
                )
            }
        }
    }

    // ---- upgrade (unified converge / upgrade / report / prune) ----
    fn cmd_upgrade(&self, args: UpgradeArgs) -> Result<()> {
        // `--all` and explicit names are mutually exclusive; accepting both would
        // silently narrow `--all` to the named subset.
        if args.all && !args.names.is_empty() {
            bail!("`--all` cannot be combined with tool names; pass one or the other");
        }
        let cfg = Config::load_or_default(&self.paths.config_file())?;

        // 1) Select the scope (declared to act on + orphans in scope). Preserves
        //    user input order; unknown names error.
        let cfg_keys: Vec<String> = cfg.tools.keys().cloned().collect();
        // For select_targets we need the state keys; read them up front. dry-run
        // reads without a lock; otherwise we take the write lock.
        let dry_run = args.dry_run;
        // Acquire state: read-only (no lock) on --dry-run, else the write lock.
        // We deliberately accept that a concurrent writer could change state
        // between our read and our decisions on --dry-run [C11].
        let mut locked_opt = if dry_run {
            None
        } else {
            Some(LockedState::acquire(&self.paths.state_file(), args.wait)?)
        };
        let mut ro_state = if dry_run {
            Some(read_state_no_lock(&self.paths.state_file())?)
        } else {
            None
        };
        // A single accessor for the current state regardless of lock mode.
        macro_rules! state {
            () => {{
                match (&locked_opt, &ro_state) {
                    (Some(l), _) => &l.state,
                    (_, Some(s)) => s,
                    _ => unreachable!("state is always present"),
                }
            }};
        }

        let state_keys: Vec<String> = state!().tools.keys().cloned().collect();
        let selection = select_targets(&cfg_keys, &state_keys, &args.names, args.all)?;

        if selection.declared.is_empty() && selection.orphans.is_empty() && !args.all {
            // select_targets only returns empty when names is empty AND !all.
            bail!("specify tool names or --all");
        }

        // 1b) `--node-lts`: move the fnm default to the latest LTS first, so the
        //     LTS-jump detection below reinstalls npm tools on it.
        if args.node_lts {
            if dry_run {
                self.say("would run `fnm install --lts` and make it the fnm default if newer");
            } else if let Some((old, new)) = follow_node_lts(self.runner.as_ref())? {
                self.say(format!(
                    "fnm default node {} -> {new} (latest LTS)",
                    old.as_deref().unwrap_or("none")
                ));
            }
        }

        // 2) LTS-jump detection (§5.4), per tool: an npm tool whose recorded node
        //    differs from the live fnm default must be reinstalled on the new one.
        //    Only probe fnm when the scope holds an installed npm tool.
        let npm_installed: Vec<(&String, Option<String>)> = selection
            .declared
            .iter()
            .filter(|n| {
                cfg.parsed_spec(&cfg.tools[*n]).is_ok_and(|p| p.source == SourceKind::Npm)
            })
            .filter_map(|n| {
                let rec = state!().tool(n).filter(|r| r.source == "npm")?;
                Some((n, rec.node.clone()))
            })
            .collect();
        let mut node_jumped: BTreeSet<&String> = BTreeSet::new();
        if !npm_installed.is_empty() {
            if let Some(live) = npm::current_default_node(self.runner.as_ref()) {
                for (name, recorded) in &npm_installed {
                    if npm::lts_jump(recorded.as_deref(), Some(&live)) {
                        self.say(node_jump_notice(name, recorded.as_deref(), &live));
                        node_jumped.insert(*name);
                    }
                }
            }
        }

        // 3) Backfill the real version for records stuck on the `latest` sentinel,
        //    by running the installed binary's `--version` (no reinstall, no
        //    network). Done BEFORE version comparison so the decision sees the
        //    true installed version. `!dry_run` writes it back.
        for name in &selection.declared {
            let Some(rec) = state!().tool(name) else {
                continue;
            };
            // [R1] Only backfill sentinel `"latest"`. If install_paths is empty
            // the probe cannot run — leave the sentinel in place; the action
            // decision treats an unresolved sentinel as "allow upgrade".
            if rec.installed_version != "latest" || rec.install_paths.is_empty() {
                continue;
            }
            let bin = rec.install_paths[0].clone();
            let Some(ver) = probe_binary_version(self.runner.as_ref(), &bin) else {
                continue;
            };
            if ver == "latest" {
                continue;
            }
            if dry_run {
                self.say(format!("would backfill `{name}` version: {ver}"));
                // Reflect the backfill in the in-memory state so the action
                // decision below matches what a real run would decide (a real
                // run backfills first, which can turn an "upgrade" into a "skip").
                if let Some(s) = ro_state.as_mut() {
                    if let Some(rec) = s.tools.get_mut(name) {
                        rec.installed_version = ver.clone();
                    }
                }
                continue;
            }
            if let Some(locked) = locked_opt.as_mut() {
                if let Some(rec) = locked.state.tools.get_mut(name) {
                    rec.installed_version = ver.clone();
                    rec.updated_at = Some(crate::now_iso8601());
                }
                locked.save()?;
            }
            step!("backfilled `{name}` version: {ver}");
        }

        // The `--json` document is built alongside the human output; it is only
        // emitted (once, at the very end) when `--json` is set.
        let mut rep = report::UpgradeReport::new(dry_run);

        // 4) Orphans: in state but not config (§8.3), filtered to scope. Emitted
        //    BEFORE the declared installs.
        for name in &selection.orphans {
            // Captured before the prune drops the record.
            let from = state!().tool(name).map(|r| r.installed_version.clone());
            if args.prune {
                if dry_run {
                    self.say(format!("would prune orphan `{name}`"));
                    if let Some(argv) = state!().tool(name).and_then(|r| r.pre_remove.as_ref()) {
                        self.say(format!("  would run {}", hooks::describe(Hook::PreRemove, argv)));
                    }
                    rep.push(UpgradeEntry::new(name, Action::WouldPrune).versions(from, None));
                } else if let Some(locked) = locked_opt.as_mut() {
                    // Prune uses a throwaway config so remove_tool can still find
                    // the source from the state record.
                    let mut throwaway = cfg.clone();
                    let pruned = remove::remove_tool(
                        &mut throwaway,
                        &mut locked.state,
                        self.runner.as_ref(),
                        name,
                        false,
                    )
                    .with_context(|| format!("pruning orphan `{name}`"));
                    match pruned {
                        Ok(()) => {}
                        // Under --json a failure is recorded per tool and the run
                        // continues; the process still exits non-zero at the end.
                        Err(e) if self.json => {
                            rep.push(
                                UpgradeEntry::new(name, Action::Failed)
                                    .versions(from, None)
                                    .error(format!("{e:#}")),
                            );
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                    locked.save()?;
                    step!("pruning orphan `{name}`");
                    self.say(format!("pruned orphan `{name}`"));
                    rep.push(UpgradeEntry::new(name, Action::Pruned).versions(from, None));
                }
            } else {
                self.say(format!(
                    "orphan `{name}`: in state but not config (use `upgrade --prune` to remove)"
                ));
                rep.push(
                    UpgradeEntry::new(name, Action::Orphan)
                        .versions(from, None)
                        .reason("in state but not config (use `upgrade --prune` to remove)"),
                );
            }
        }

        // 5) Per-tool action decision + execution over declared tools, in
        //    parallel: workers only decide and install. This thread saves state
        //    as each tool lands (so an interrupted run keeps what finished),
        //    then reports and runs post_install hooks in declared order.
        //    `before` snapshots each record, as the saves overwrite it.
        let before: Vec<(&String, Option<ToolRecord>)> = selection
            .declared
            .iter()
            .map(|name| (name, state!().tool(name).cloned()))
            .collect();
        let runs = parallel::run(
            &before,
            |(name, _)| upgrade_lane(&cfg, &cfg.tools[*name]),
            |(name, _)| format!("`{name}`"),
            |(name, installed)| {
                let name: &String = name;
                let tool = &cfg.tools[name];
                let installed = installed.as_ref();
                let decided = cfg.parsed_spec(tool).and_then(|parsed| {
                    let lts_jumped = node_jumped.contains(name);
                    self.decide_action(&cfg, &parsed, tool, installed, lts_jumped, args.force)
                });
                let done = match &decided {
                    Ok(UpgradeAction::Install { .. } | UpgradeAction::Upgrade { .. })
                        if !dry_run =>
                    {
                        // A missing tool is a fresh INSTALL (e.g. `uv tool install`),
                        // not an upgrade — routing it through upgrade_tool would run
                        // `uv tool upgrade` on a not-yet-installed package and fail.
                        Some(match installed {
                            Some(_) => {
                                step!("upgrading `{name}`");
                                self.upgrade_tool(&cfg, name, tool)
                            }
                            None => {
                                step!("installing `{name}`");
                                self.install_tool(&cfg, name, tool, false)
                            }
                        })
                    }
                    _ => None,
                };
                (decided, done)
            },
            |i, (_, done)| {
                if let (Some(Ok(record)), Some(locked)) = (done, locked_opt.as_mut()) {
                    let old = locked.state.tools.insert(before[i].0.clone(), record.clone());
                    locked.save()?;
                    sources::retire_replaced_tree(old.as_ref(), record);
                }
                Ok(())
            },
        )?;

        let mut changed = 0usize;
        // Per-tool failures; under --json they only ride in the report.
        let mut failures: Vec<(String, anyhow::Error)> = Vec::new();
        let mut entries: Vec<UpgradeEntry> = Vec::new();
        // (entry index, tool, install paths) whose post_install runs after the save.
        let mut post: Vec<(usize, &String, Vec<std::path::PathBuf>)> = Vec::new();
        for ((name, installed), (decided, done)) in before.iter().zip(runs) {
            let name: &String = name;
            let tool = &cfg.tools[name];
            let from = installed.as_ref().map(|r| r.installed_version.clone());

            let action = match decided {
                Ok(a) => a,
                Err(e) => {
                    entries.push(
                        UpgradeEntry::new(name, Action::Failed)
                            .versions(from, None)
                            .error(format!("{e:#}")),
                    );
                    failures.push((name.clone(), e));
                    continue;
                }
            };

            match action {
                UpgradeAction::Skip { reason, pinned, target } => {
                    entries.push(
                        UpgradeEntry::new(
                            name,
                            if pinned { Action::PinnedSkip } else { Action::Skipped },
                        )
                        .versions(from, target)
                        .reason(reason.as_str()),
                    );
                    if dry_run {
                        self.say(format!(
                            "{name:20} {:16} action: skip ({reason})",
                            installed_ver(installed)
                        ));
                    } else {
                        self.say(format!("skip `{name}`: {reason}"));
                    }
                }
                UpgradeAction::Install { latest } | UpgradeAction::Upgrade { latest } => {
                    let is_install = installed.is_none();
                    let verb = if is_install { "install" } else { "upgrade" };
                    if dry_run {
                        self.say(format!(
                            "{name:20} {:16} -> {} action: {verb}",
                            installed_ver(installed),
                            latest.as_deref().unwrap_or("latest"),
                        ));
                        entries.push(
                            UpgradeEntry::new(
                                name,
                                if is_install {
                                    Action::WouldInstall
                                } else {
                                    Action::WouldUpgrade
                                },
                            )
                            .versions(from, latest),
                        );
                        if let Some(argv) = &tool.post_install {
                            self.say(format!("  would run {}", hooks::describe(Hook::PostInstall, argv)));
                        }
                        continue;
                    }
                    let record = match done.expect("non-dry-run install/upgrade always runs") {
                        Ok(r) => r,
                        Err(e) => {
                            entries.push(
                                UpgradeEntry::new(name, Action::Failed)
                                    .versions(from, latest)
                                    .error(format!("{e:#}")),
                            );
                            failures.push((name.clone(), e));
                            continue;
                        }
                    };
                    let to = record.installed_version.clone();
                    let install_paths = record.install_paths;
                    changed += 1;
                    // Report what actually changed, not just that something did:
                    // an install shows the landed version, an upgrade shows
                    // `old -> new` (equal on a --force reinstall).
                    self.say(format_change(
                        if is_install { "installed" } else { "upgraded" },
                        name,
                        from.as_deref(),
                        &to,
                    ));
                    entries.push(
                        UpgradeEntry::new(
                            name,
                            if is_install { Action::Installed } else { Action::Upgraded },
                        )
                        .versions(from, Some(to)),
                    );
                    post.push((entries.len() - 1, name, install_paths));
                }
            }
        }
        // post_install runs after every install/upgrade that actually changed
        // the tool (state is already saved). A failure keeps the action truthful
        // (the tool IS installed) and rides in `error`, which makes the run fail.
        for (i, name, install_paths) in post {
            if let Err(e) = self.run_post_install(&cfg, name, &cfg.tools[name], &install_paths) {
                entries[i].error = Some(format!("{e:#}"));
                failures.push((name.clone(), e));
            }
        }
        for entry in entries {
            rep.push(entry);
        }
        // Without --json a failure fails the run here, after every other tool
        // finished and was recorded.
        if !self.json && !failures.is_empty() {
            if failures.len() == 1 {
                return Err(failures.remove(0).1);
            }
            for (name, e) in &failures {
                eprintln!("error: upgrading `{name}`: {e:#}");
            }
            let failed: Vec<&str> = failures.iter().map(|(n, _)| n.as_str()).collect();
            bail!(
                "{} of {} tool(s) failed: {}",
                failures.len(),
                selection.declared.len(),
                failed.join(", ")
            );
        }

        if dry_run {
            self.say("dry-run complete");
        } else {
            self.say(format!("upgrade complete: {changed} tool(s) changed"));
        }

        if self.json {
            rep.finalize();
            report::emit(&rep)?;
            // Exit codes keep their meaning: any per-tool failure is still a
            // failed run. The JSON document is already on stdout; the error text
            // goes to stderr (and is repeated per tool inside the document).
            if rep.summary.failed > 0 {
                bail!(
                    "{} tool(s) failed (see the JSON report on stdout)",
                    rep.summary.failed
                );
            }
        }
        Ok(())
    }

    /// Decide the action for one declared tool (§8.2/§8.4). All version/tag
    /// comparisons use [`same_version`] (never `!=`). Queries `latest` only when
    /// needed (unpinned github/gitlab/template/npm/go with a resolved version).
    fn decide_action(
        &self,
        _cfg: &Config,
        parsed: &crate::sources::ParsedSpec,
        tool: &ToolConfig,
        installed: Option<&ToolRecord>,
        lts_jumped: bool,
        force: bool,
    ) -> Result<UpgradeAction> {
        // No state record → install (respecting any pin). Fixes the old
        // pinned+missing bug (never skip an uninstalled pinned tool).
        let Some(rec) = installed else {
            return Ok(UpgradeAction::Install { latest: None });
        };

        // --force always reinstalls (to the target: pin if set, else latest).
        if force {
            return Ok(UpgradeAction::Upgrade { latest: None });
        }

        // npm LTS jump → reinstall this tool on the new node.
        if parsed.source == SourceKind::Npm && lts_jumped {
            return Ok(UpgradeAction::Upgrade { latest: None });
        }

        // Pinned tag: converge to the tag; skip once it matches.
        if let Some(tag) = &tool.tag {
            if same_version(&rec.installed_version, tag) {
                return Ok(UpgradeAction::Skip {
                    reason: format!("pinned to tag `{tag}` (use --force)"),
                    pinned: true,
                    target: Some(tag.clone()),
                });
            }
            return Ok(UpgradeAction::Upgrade { latest: Some(tag.clone()) });
        }

        // Pinned version (pypi/cargo/npm): converge to the version; skip once
        // matched. npm honors `tool.version` at install, so a pin must converge
        // like pypi/cargo — otherwise it reinstalls against registry latest every run.
        if let Some(ver) = &tool.version {
            if matches!(
                parsed.source,
                SourceKind::Pypi | SourceKind::Cargo | SourceKind::Npm | SourceKind::Pixi
            ) {
                if same_version(&rec.installed_version, ver) {
                    return Ok(UpgradeAction::Skip {
                        reason: format!("pinned to version `{ver}` (use --force)"),
                        pinned: true,
                        target: Some(ver.clone()),
                    });
                }
                return Ok(UpgradeAction::Upgrade { latest: Some(ver.clone()) });
            }
        }

        // npm/go with the unresolved `"latest"` sentinel (backfill failed): allow
        // an upgrade — never compare against the literal `"latest"` string [C1].
        if matches!(parsed.source, SourceKind::Npm | SourceKind::Go)
            && rec.installed_version == "latest"
        {
            return Ok(UpgradeAction::Upgrade { latest: None });
        }

        // Query latest and compare. A templated `url` resolves via its pin /
        // version_source (template_source::latest); a fixed URL has no latest
        // concept (n/a → the skip below). Everything else goes through
        // outdated::latest_version.
        let latest_res = match parsed.source {
            SourceKind::Url if template_source::is_templated(&parsed.locator, tool) => {
                template_source::latest(tool, self.http.as_ref())
            }
            SourceKind::Url => Ok(Latest::NotApplicable),
            _ => outdated::latest_version(self.http.as_ref(), parsed, tool.host.as_deref()),
        };
        let latest = match latest_res {
            Ok(Latest::Version(v)) => v,
            Ok(Latest::NotApplicable) => {
                // No latest concept for this source → nothing to compare.
                return Ok(UpgradeAction::Skip {
                    reason: "no latest version available (use --force to reinstall)".to_string(),
                    pinned: false,
                    target: None,
                });
            }
            Err(e) => {
                // Query failed → can't compare; skip conservatively (unless
                // --force, already handled). Report the reason.
                return Ok(UpgradeAction::Skip {
                    reason: format!("latest query failed ({e})"),
                    pinned: false,
                    target: None,
                });
            }
        };

        // installed version "unknown" (sentinel never backfilled) → upgrade
        // directly (skip the same-version optimization) [C1].
        if rec.installed_version == "latest" {
            return Ok(UpgradeAction::Upgrade { latest: Some(latest) });
        }

        if same_version(&rec.installed_version, &latest) {
            Ok(UpgradeAction::Skip {
                reason: format!("already at latest `{latest}`"),
                pinned: false,
                target: Some(latest),
            })
        } else {
            Ok(UpgradeAction::Upgrade { latest: Some(latest) })
        }
    }

    // ---- list ----
    fn cmd_list(&self) -> Result<()> {
        let cfg = Config::load_or_default(&self.paths.config_file())?;
        let state = read_state_no_lock(&self.paths.state_file())?;

        if self.json {
            return self.list_json(&cfg, &state);
        }
        if cfg.tools.is_empty() {
            println!("no tools declared");
            return Ok(());
        }
        // Columns: name, spec (encodes the source), installed version. The spec
        // column is width-aligned to the widest spec so rows stay readable.
        let rows: Vec<(String, String, String)> = cfg
            .tools
            .iter()
            .map(|(name, tool)| {
                let ver = state
                    .tools
                    .get(name)
                    .map(|r| r.installed_version.clone())
                    .unwrap_or_else(|| "(not installed)".into());
                (name.clone(), tool.spec.clone(), ver)
            })
            .collect();
        for line in format_list(&rows) {
            println!("{line}");
        }
        Ok(())
    }

    /// `ubix list --json`: one [`report::ListReport`] on stdout, probing the
    /// real filesystem for `exists`.
    fn list_json(&self, cfg: &Config, state: &crate::state::State) -> Result<()> {
        report::emit(&list_report(cfg, state, &|p| p.exists()))
    }

    // ---- info ----
    fn cmd_info(&self, args: InfoArgs) -> Result<()> {
        let cfg = Config::load_or_default(&self.paths.config_file())?;
        let state = read_state_no_lock(&self.paths.state_file())?;
        // Declared tool → local info. Otherwise, if the argument parses as a spec
        // (e.g. `github:neovim/neovim`, `pixi:vim`), fetch remote metadata to help
        // vet the spec before adding it.
        if !cfg.tools.contains_key(&args.name) {
            let default_source = cfg.settings.default_source_kind()?;
            return match parse_spec(&args.name, default_source) {
                Ok(parsed) => self.info_spec(&args.name, &parsed),
                Err(e) => bail!(
                    "`{}` is neither a declared tool nor a recognizable spec ({e})",
                    args.name
                ),
            };
        }
        let tool = cfg.tools.get(&args.name).expect("checked above");
        let parsed = cfg.parsed_spec(tool)?;
        println!("name:    {}", args.name);
        println!("source:  {}", parsed.source);
        println!("locator: {}", parsed.locator);
        println!("spec:    {}", tool.spec);
        if tool.matching.is_some() {
            // Show the value resolved for THIS platform (per-platform tables
            // resolve to the current OS/arch entry).
            match tool.resolved_matching(crate::platform::goos(), crate::platform::goarch()) {
                Ok(Some(m)) => println!("matching: {m}"),
                Ok(None) => println!("matching: (none for this platform)"),
                Err(e) => println!("matching: (unresolved: {e})"),
            }
        }
        if let Some(e) = &tool.exe {
            println!("exe:     {e}");
        }
        if let Some(t) = &tool.tag {
            println!("tag:     {t}");
        }
        if let Some(rec) = state.tools.get(&args.name) {
            println!("installed_version: {}", rec.installed_version);
            println!("install_paths: {:?}", rec.install_paths);
            if let Some(sha) = &rec.sha256 {
                println!("sha256:  {sha}");
            }
        } else {
            println!("(not installed)");
        }
        // Also surface the live upstream metadata (latest version, assets,
        // summary, …) so `info` reflects reality, not just the recorded state.
        println!("--- upstream ({}) ---", parsed.source);
        self.info_remote(&parsed, tool);
        Ok(())
    }

    /// `ubix info <spec>`: fetch remote metadata for an un-declared spec to help
    /// the user vet it before `ubix add`. Best-effort — a failed lookup prints a
    /// note rather than erroring, so the parsed spec is always shown.
    fn info_spec(&self, spec: &str, parsed: &crate::sources::ParsedSpec) -> Result<()> {
        println!("spec:    {spec}");
        println!("source:  {}", parsed.source);
        println!("locator: {}", parsed.locator);
        self.info_remote(parsed, &ToolConfig::from_spec(spec));
        Ok(())
    }

    /// Print the remote metadata for a parsed spec (aqua/GitHub, prefix.dev, or a
    /// registry latest-version). Best-effort: each lookup prints a note on error.
    /// `tool` supplies url-templating fields when known (declared tools).
    fn info_remote(&self, parsed: &crate::sources::ParsedSpec, tool: &ToolConfig) {
        let loc = &parsed.locator;
        match parsed.source {
            SourceKind::Github => self.info_github(loc),
            SourceKind::Pixi => self.info_pixi(loc),
            SourceKind::Gitlab => {
                println!("repo:    https://gitlab.com/{loc}");
                self.info_latest(parsed);
            }
            SourceKind::Pypi => {
                println!("homepage: https://pypi.org/project/{}", pkg_base(loc));
                self.info_latest(parsed);
            }
            SourceKind::Npm => {
                println!("homepage: https://www.npmjs.com/package/{loc}");
                self.info_latest(parsed);
            }
            SourceKind::Cargo => {
                println!("homepage: https://crates.io/crates/{}", pkg_base(loc));
                self.info_latest(parsed);
            }
            SourceKind::Go => {
                let m = loc.split('@').next().unwrap_or(loc);
                println!("homepage: https://pkg.go.dev/{m}");
                self.info_latest(parsed);
            }
            SourceKind::Url => {
                let templated = template_source::is_templated(loc, tool);
                println!("kind:    {}", if templated { "templated URL" } else { "fixed URL" });
                if templated {
                    self.info_latest_url(tool);
                } else {
                    println!("note:    fixed url carries no registry metadata; open the URL to verify");
                }
            }
        }
    }

    /// Latest for a templated url tool via its `version_source`/pin.
    fn info_latest_url(&self, tool: &ToolConfig) {
        match template_source::latest(tool, self.http.as_ref()) {
            Ok(Latest::Version(v)) => println!("latest:  {v}"),
            Ok(Latest::NotApplicable) => println!("latest:  n/a (no version_source/pin)"),
            Err(e) => println!("latest:  (query failed: {e})"),
        }
    }

    /// Print the latest version for a spec via the registry query seam.
    fn info_latest(&self, parsed: &crate::sources::ParsedSpec) {
        match outdated::latest_version(self.http.as_ref(), parsed, None) {
            Ok(Latest::Version(v)) => println!("latest:  {v}"),
            Ok(Latest::NotApplicable) => println!("latest:  n/a"),
            Err(e) => println!("latest:  (query failed: {e})"),
        }
    }

    /// GitHub vetting: repo URL, latest release tag, and the release's asset names
    /// (so the user can confirm a binary exists for their platform).
    fn info_github(&self, locator: &str) {
        println!("repo:    https://github.com/{locator}");
        let url = format!("https://api.github.com/repos/{locator}/releases/latest");
        let body = match self.http.get_text(&url) {
            Ok(b) => b,
            Err(e) => {
                println!("latest release: (query failed: {e})");
                return;
            }
        };
        if let Ok(tag) = outdated::parse_github(&body) {
            println!("latest release: {tag}");
        }
        if let Ok(assets) = outdated::parse_github_asset_names(&body) {
            let (goos, goarch) = (crate::platform::goos(), crate::platform::goarch());
            println!("assets ({} total; your platform is {goos}/{goarch}):", assets.len());
            for a in assets.iter().take(15) {
                println!("  {a}");
            }
            if assets.len() > 15 {
                println!("  … and {} more", assets.len() - 15);
            }
        }
    }

    /// prefix.dev vetting: summary, description, latest version, and the platforms
    /// the latest build publishes for.
    fn info_pixi(&self, locator: &str) {
        let (channel, name) = crate::sources::pixi::split_channel(locator);
        println!("channel: {channel}");
        let found = match crate::prefix_dev::package_info(self.http.as_ref(), &channel, &name) {
            Ok(f) => f,
            Err(e) => {
                println!("latest:  (query failed: {e})");
                return;
            }
        };
        match found {
            Some(info) => {
                if let Some(s) = &info.summary {
                    println!("summary: {s}");
                }
                if let Some(d) = &info.description {
                    let d = d.trim();
                    let short: String = d.chars().take(300).collect();
                    let ell = if d.chars().count() > 300 { "…" } else { "" };
                    println!("description: {short}{ell}");
                }
                println!("latest:  {}", info.version.as_deref().unwrap_or("n/a"));
                if !info.platforms.is_empty() {
                    println!("platforms: {}", info.platforms.join(", "));
                }
                println!("verify:  https://prefix.dev/channels/{channel}/packages/{name}");
            }
            None => println!("latest:  (not found on prefix.dev channel `{channel}`)"),
        }
    }

    // ---- edit ----
    fn cmd_edit(&self) -> Result<()> {
        let cfg_path = self.paths.config_file();
        if !cfg_path.exists() {
            Config::default().save(&cfg_path)?;
        }
        let editor = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| "vi".to_string());
        // Support editors carrying args, e.g. EDITOR="code --wait" or "vim -p".
        let mut parts = editor.split_whitespace();
        let program = parts.next().unwrap_or("vi");
        let mut args: Vec<&str> = parts.collect();
        let path_str = cfg_path.to_string_lossy().into_owned();
        args.push(&path_str);
        // Launch interactively so the editor inherits the terminal (avoids a hang).
        let code = self
            .runner
            .run_interactive(program, &args)
            .with_context(|| format!("launching editor `{editor}`"))?;
        if code != 0 {
            bail!("editor `{editor}` exited with status {code}");
        }
        Ok(())
    }

    // ---- doctor (§8.9) ----
    fn cmd_doctor(&self) -> Result<()> {
        let cfg = Config::load_or_default(&self.paths.config_file())?;
        let install_dir = cfg.settings.install_dir_path();
        detail!("verbosity = {:?}", self.verbosity);
        println!("ubix doctor");
        // Effective locations, so a misconfigured UBIX_CONFIG_DIR/UBIX_DATA_DIR
        // (or XDG_*) is visible rather than silently pointing elsewhere.
        println!("  config:      {}", self.paths.config_file().display());
        println!("  state:       {}", self.paths.state_file().display());
        println!("  install_dir: {}", install_dir.display());
        for (var, val) in [
            ("UBIX_CONFIG_DIR", std::env::var_os("UBIX_CONFIG_DIR")),
            ("UBIX_DATA_DIR", std::env::var_os("UBIX_DATA_DIR")),
            ("XDG_CONFIG_HOME", std::env::var_os("XDG_CONFIG_HOME")),
            ("XDG_DATA_HOME", std::env::var_os("XDG_DATA_HOME")),
        ] {
            if let Some(v) = val.filter(|v| !v.is_empty()) {
                println!("  {var}={}", v.to_string_lossy());
            }
        }

        // PATH segments to verify (§8.9).
        let home = crate::paths::home_dir();
        let mut segments: Vec<std::path::PathBuf> = vec![
            install_dir.clone(),
            home.join(".cargo").join("bin"),
            crate::paths::expand(&cfg.settings.go_root).join("bin"),
        ];
        if let Some(base) = npm::detect_fnm_base(self.runner.as_ref()) {
            segments.push(npm::alias_bin_dir(&base));
        }
        // pixi exposes `pixi global` tools in $PIXI_HOME/bin (not install_dir), so
        // check that dir too — but only when pixi is actually in play (installed,
        // or a pixi: tool is declared) to avoid noise for non-pixi users.
        let uses_pixi = self.runner.which("pixi")
            || cfg
                .tools
                .values()
                .any(|t| t.spec.trim_start().starts_with("pixi:"));
        if uses_pixi {
            segments.push(pixi::pixi_bin_dir());
        }

        for seg in &segments {
            let ok = path_contains(seg);
            println!("  [{}] {} on $PATH", if ok { "ok" } else { "!!" }, seg.display());
            if !ok {
                println!("      add to your shell rc: export PATH=\"{}:$PATH\"", seg.display());
            }
        }

        // Underlying tools.
        for tool in ["uv", "fnm", "rustup", "go", "cargo", "npm", "pixi"] {
            let present = self.runner.which(tool);
            println!("  [{}] {tool}", if present { "ok" } else { "--" });
        }
        Ok(())
    }

    // ---- bootstrap ----
    fn cmd_bootstrap(&self, args: BootstrapArgs) -> Result<()> {
        let target: bootstrap::BootstrapTarget = args.target.parse()?;
        self.run_bootstrap_target(target, args.reinstall)
    }

    /// Run a bootstrap target. Shared by `ubix bootstrap` and the on-demand
    /// toolchain provisioning in [`ensure_toolchain`]. Acquires its own state
    /// lock (via `ensure_added`), so callers MUST NOT hold the lock.
    fn run_bootstrap_target(
        &self,
        target: bootstrap::BootstrapTarget,
        reinstall: bool,
    ) -> Result<()> {
        use bootstrap::BootstrapTarget;
        match target {
            // python/nodejs/pixi need the add/config/state machinery → handled here.
            BootstrapTarget::Python => self.cmd_bootstrap_python(reinstall),
            BootstrapTarget::Nodejs => self.cmd_bootstrap_nodejs(reinstall),
            BootstrapTarget::Pixi => self.cmd_bootstrap_pixi(reinstall),
            // rust/go are pure toolchain fetches → the ctx-only bootstrap.
            BootstrapTarget::Rust | BootstrapTarget::Go => {
                let cfg = Config::load_or_default(&self.paths.config_file())?;
                let ctx = bootstrap::BootstrapCtx {
                    runner: self.runner.as_ref(),
                    http: self.http.as_ref(),
                    go_root: crate::paths::expand(&cfg.settings.go_root),
                };
                bootstrap::bootstrap(target, reinstall, &ctx)
            }
        }
    }

    /// Pre-flight for package sources that ride a language toolchain (npm→fnm,
    /// pypi→uv, cargo→rust, go→go, pixi→pixi). If the toolchain is missing, offer
    /// to run the matching `ubix bootstrap` (interactive prompt, or auto with
    /// `--yes`); otherwise bail with the exact command. A single `ubix add fnm`
    /// is NOT enough for npm — a default node must also be set — so we always
    /// route through bootstrap, never a bare `ubix add`.
    ///
    /// MUST be called BEFORE the state lock is taken: bootstrap acquires its own
    /// lock, so calling this while holding one would deadlock.
    fn ensure_toolchain(&self, source: SourceKind) -> Result<()> {
        use bootstrap::BootstrapTarget::{Go, Nodejs, Pixi, Python, Rust};
        // (what's missing, bootstrap target, the exact command to suggest)
        let missing: Option<(&str, bootstrap::BootstrapTarget, &str)> = match source {
            SourceKind::Npm => {
                if !self.runner.which("fnm") {
                    Some(("npm tools need a Node runtime (fnm + a default node)", Nodejs, "ubix bootstrap nodejs"))
                } else if !npm::has_default_node(self.runner.as_ref()) {
                    Some(("npm tools need a default fnm node", Nodejs, "ubix bootstrap nodejs"))
                } else {
                    None
                }
            }
            SourceKind::Pypi => (!self.runner.which("uv"))
                .then_some(("pypi tools need `uv`", Python, "ubix bootstrap python")),
            SourceKind::Cargo => (!self.runner.which("cargo"))
                .then_some(("cargo tools need the Rust toolchain", Rust, "ubix bootstrap rust")),
            SourceKind::Go => (!self.runner.which("go"))
                .then_some(("go tools need the Go toolchain", Go, "ubix bootstrap go")),
            SourceKind::Pixi => (!self.runner.which("pixi"))
                .then_some(("pixi tools need `pixi`", Pixi, "ubix bootstrap pixi")),
            _ => None,
        };
        let Some((need, target, cmd)) = missing else {
            return Ok(());
        };
        if self.confirm_bootstrap(need, cmd) {
            step!("{need}; bootstrapping via `{cmd}`");
            self.run_bootstrap_target(target, false)?;
        } else {
            bail!("{need}; run `{cmd}` first (or re-run with `--yes` to auto-install)");
        }
        Ok(())
    }

    /// Decide whether to auto-run a bootstrap: `--yes` always consents; otherwise
    /// prompt on a TTY (default No). Non-interactive without `--yes` → false, so
    /// the caller bails with a copy-pasteable command.
    fn confirm_bootstrap(&self, need: &str, cmd: &str) -> bool {
        use std::io::{IsTerminal, Write};
        if self.assume_yes {
            return true;
        }
        if !std::io::stdin().is_terminal() {
            return false;
        }
        eprint!("{need}. Run `{cmd}` now? [y/N] ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }

    /// Ensure `name` is installed via the `ubix add` path for `spec` (with the
    /// given multi-exe list), then return the resolved install_dir. Idempotent:
    /// skips the add when the tool is already in config AND on PATH, unless
    /// `reinstall`. Takes the state lock, installs, and writes config+state.
    fn ensure_added(
        &self,
        spec: &str,
        name: &str,
        exes: &[&str],
        reinstall: bool,
    ) -> Result<std::path::PathBuf> {
        let cfg_path = self.paths.config_file();
        let mut locked = LockedState::acquire(&self.paths.state_file(), false)?;
        let mut cfg = Config::load_or_default(&cfg_path)?;
        let install_dir = cfg.settings.install_dir_path();

        let present = cfg.tools.contains_key(name) && self.runner.which(name);
        if present && !reinstall {
            step!("`{name}` already installed (config + PATH); skipping add");
            return Ok(install_dir);
        }

        step!("installing `{name}` via {spec}");
        let mut tool = ToolConfig::from_spec(spec);
        if !exes.is_empty() {
            tool.exes = Some(exes.iter().map(|s| s.to_string()).collect());
        }
        let record = self.install_tool(&cfg, name, &tool, reinstall)?;
        let version = record.installed_version.clone();
        locked.state.tools.insert(name.to_string(), record);
        locked.save()?;
        cfg.tools.insert(name.to_string(), tool);
        cfg.save(&cfg_path)?;
        println!("added `{name}` (github) {version}");
        Ok(install_dir)
    }

    // ---- bootstrap python (uv + default Python) ----
    fn cmd_bootstrap_python(&self, reinstall: bool) -> Result<()> {
        let install_dir =
            self.ensure_added("github:astral-sh/uv", "uv", &["uv", "uvx"], reinstall)?;
        run_python_runtime(self.runner.as_ref(), &install_dir)?;
        println!("bootstrapped python via uv (python/python3 in {})", install_dir.display());
        Ok(())
    }

    // ---- bootstrap nodejs (fnm + default LTS node) ----
    fn cmd_bootstrap_nodejs(&self, reinstall: bool) -> Result<()> {
        let install_dir = self.ensure_added("github:Schniz/fnm", "fnm", &[], reinstall)?;
        let default_arg = run_nodejs_runtime(self.runner.as_ref(), &install_dir)?;

        // The stable PATH entry is the fnm alias bin dir (follows LTS jumps).
        let path_hint = npm::detect_fnm_base(self.runner.as_ref())
            .map(|base| npm::alias_bin_dir(&base).display().to_string())
            .unwrap_or_else(|| "<fnm base>/aliases/default/bin".to_string());
        println!("bootstrapped nodejs via fnm; default node = {default_arg}");
        println!("add to PATH: {path_hint}");
        Ok(())
    }

    // ---- bootstrap pixi (prefix-dev/pixi github release) ----
    fn cmd_bootstrap_pixi(&self, reinstall: bool) -> Result<()> {
        // pixi is a plain GitHub-release binary; install it via the normal add
        // path so it's tracked/upgradable like any other tool.
        self.ensure_added("github:prefix-dev/pixi", "pixi", &[], reinstall)?;
        let bin = pixi::pixi_bin_dir();
        println!("bootstrapped pixi; `pixi global` tools install to {}", bin.display());
        println!("add to PATH: {}", bin.display());
        Ok(())
    }

    // ---- sources ----
    fn cmd_sources(&self) -> Result<()> {
        for line in format_sources() {
            println!("{line}");
        }
        Ok(())
    }

    // ---- search (aqua-registry github: + prefix.dev pixi:, run in parallel) ----
    fn cmd_search(&self, args: SearchArgs) -> Result<()> {
        let query = args.query.trim().to_string();

        // Explicit `owner/repo` → precise aqua GitHub lookup (full snippet +
        // per-platform matching preview); the combined list can't show that detail.
        if query.contains('/') {
            let (owner, repo) = split_owner_repo(&query)?;
            let (name, tool) =
                crate::aqua::resolve_package(self.http.as_ref(), &owner, &repo, args.name.as_deref())?;
            if args.add {
                return self.persist_and_install(name, tool, false, args.wait);
            }
            print_aqua_snippet(&name, &tool);
            return Ok(());
        }

        // Which backends? Default = BOTH; `--pixi`/`--aqua` narrow to one.
        let want_aqua = !args.pixi || args.aqua;
        let want_pixi = !args.aqua || args.pixi;

        // Fan aqua + pixi out concurrently. Each is best-effort: a failed backend
        // contributes nothing but never sinks the other. Only `&dyn HttpClient`
        // (Send+Sync) crosses the thread boundary — not `self`.
        let http = self.http.as_ref();
        let channel = args.channel.as_deref();
        let refresh = args.refresh;
        let (aqua_res, pixi_res) = std::thread::scope(|s| {
            let a = want_aqua.then(|| s.spawn(|| aqua_candidates(http, &query, refresh)));
            let p = want_pixi.then(|| s.spawn(|| crate::prefix_dev::search(http, &query, channel, 25)));
            // A panicked finder becomes a graceful Err (release builds are
            // panic=abort, so re-panicking here would kill the whole process).
            let a = a.map(|h| h.join().unwrap_or_else(|_| bail!("aqua search thread panicked")));
            let p = p.map(|h| h.join().unwrap_or_else(|_| bail!("pixi search thread panicked")));
            (a, p)
        });

        let mut cands: Vec<SearchHit> = Vec::new();
        match aqua_res {
            Some(Ok(list)) => cands.extend(list.into_iter().map(SearchHit::Aqua)),
            Some(Err(e)) => step!("aqua search unavailable: {e}"),
            None => {}
        }
        match pixi_res {
            Some(Ok(list)) => cands.extend(list.into_iter().map(SearchHit::Pixi)),
            Some(Err(e)) => step!("pixi search unavailable: {e}"),
            None => {}
        }
        if cands.is_empty() {
            bail!("no package matching `{query}` in aqua-registry or prefix.dev");
        }

        if args.add {
            return self.add_from_search(&query, cands, args.name.as_deref(), args.wait);
        }
        print_search_results(&query, &cands);
        Ok(())
    }

    /// `--add` over combined results: install the unambiguous choice. An exact
    /// name match wins; failing that, a lone candidate is taken; otherwise the
    /// list is printed and we bail asking the user to narrow the choice.
    fn add_from_search(
        &self,
        query: &str,
        cands: Vec<SearchHit>,
        name_override: Option<&str>,
        wait: bool,
    ) -> Result<()> {
        let exact: Vec<usize> = cands
            .iter()
            .enumerate()
            .filter(|(_, c)| c.name() == query)
            .map(|(i, _)| i)
            .collect();
        let idx = if exact.len() == 1 {
            exact[0]
        } else if exact.is_empty() && cands.len() == 1 {
            0
        } else {
            print_search_results(query, &cands);
            bail!(
                "`{query}` is ambiguous across {} candidates; narrow with --aqua/--pixi \
                 and/or an exact name, or run one of the `ubix add` commands above",
                cands.len()
            );
        };

        match &cands[idx] {
            SearchHit::Aqua(c) => {
                let (name, tool) = crate::aqua::resolve_package(
                    self.http.as_ref(),
                    &c.owner,
                    &c.repo,
                    name_override,
                )?;
                self.persist_and_install(name, tool, false, wait)
            }
            SearchHit::Pixi(h) => {
                let name = name_override.map(str::to_string).unwrap_or_else(|| h.name.clone());
                let tool = ToolConfig::from_spec(format!("pixi:{}", pixi_locator(h)));
                self.persist_and_install(name, tool, false, wait)
            }
        }
    }

    // ---- install / upgrade dispatch ----

    /// Upgrade a tool. pypi/pixi upgrade via their tool manager; other sources
    /// reinstall in place (an in-place upgrade for release/go/cargo/npm).
    fn upgrade_tool(&self, cfg: &Config, name: &str, tool: &ToolConfig) -> Result<ToolRecord> {
        let parsed = cfg.parsed_spec(tool)?;
        // A pinned pixi tool must CONVERGE to its pin: `pixi global update` ignores
        // the pin and jumps to latest, so reinstall via `pixi global install pkg=version`.
        if parsed.source == SourceKind::Pixi && tool.version.is_some() {
            return self.install_tool(cfg, name, tool, true);
        }
        if matches!(parsed.source, SourceKind::Pypi | SourceKind::Pixi) {
            let install_dir = cfg.settings.install_dir_path();
            let outcome = if parsed.source == SourceKind::Pixi {
                pixi::upgrade(tool, self.runner.as_ref())?
            } else {
                uv::upgrade(tool, self.runner.as_ref(), &install_dir)?
            };
            // Backfill the real version (pixi reports a "latest" sentinel) so an
            // already-current tool isn't needlessly re-upgraded on every run.
            let installed_version = resolve_record_version(
                self.http.as_ref(),
                &parsed,
                tool.tag.as_deref(),
                tool.host.as_deref(),
                &outcome.installed_version,
            );
            let now = crate::now_iso8601();
            return Ok(ToolRecord {
                source: parsed.source.to_string(),
                installed_version,
                locator: Some(parsed.locator.clone()),
                resolved_asset: outcome.resolved_asset,
                module: None,
                install_paths: outcome.install_paths,
                install_root: outcome.install_root,
                sha256: outcome.sha256,
                installed_at: Some(now.clone()),
                updated_at: Some(now),
                pre_remove: tool.pre_remove.clone(),
                node: None,
            });
        }
        // github/gitlab/url/go/cargo/npm "upgrade" is a reinstall in place.
        self.install_tool(cfg, name, tool, true)
    }

    /// Install a tool via its source handler and return a fresh state record.
    fn install_tool(
        &self,
        cfg: &Config,
        name: &str,
        tool: &ToolConfig,
        reinstall: bool,
    ) -> Result<ToolRecord> {
        let parsed = cfg.parsed_spec(tool)?;
        let install_dir = cfg.settings.install_dir_path();

        // Key step: what we're resolving, plus any pins/filters that shape it.
        let mut extras: Vec<String> = Vec::new();
        if let Some(t) = &tool.tag {
            extras.push(format!("tag={t}"));
        }
        if tool.matching.is_some() {
            if let Ok(Some(m)) =
                tool.resolved_matching(crate::platform::goos(), crate::platform::goarch())
            {
                extras.push(format!("matching={m}"));
            }
        }
        if let Some(v) = &tool.version {
            extras.push(format!("version={v}"));
        }
        let suffix = if extras.is_empty() {
            String::new()
        } else {
            format!(" ({})", extras.join(", "))
        };
        step!("resolving {}{}", tool.spec, suffix);

        // The node an npm tool lands on, recorded for the LTS-jump check (§5.4).
        let mut node = None;
        let outcome = match parsed.source {
            SourceKind::Github => {
                let src = GithubSource::for_tool(
                    name.to_string(),
                    install_dir,
                    Box::new(UbiEngine::new()),
                );
                src.install(tool, self.runner.as_ref())?
            }
            SourceKind::Gitlab => {
                gitlab::install(tool, name, install_dir, &UbiEngine::new())?
            }
            SourceKind::Pypi => uv::install(tool, self.runner.as_ref(), &install_dir, reinstall)?,
            SourceKind::Pixi => pixi::install(tool, self.runner.as_ref())?,
            SourceKind::Npm => {
                let (outcome, installed_on) = npm::install(tool, self.runner.as_ref())?;
                node = Some(installed_on);
                outcome
            }
            SourceKind::Cargo => cargo::install(tool, self.runner.as_ref(), &install_dir)?,
            SourceKind::Go => go::install(tool, self.runner.as_ref(), &install_dir)?,
            SourceKind::Url => url::install(
                tool,
                self.http.as_ref(),
                self.runner.as_ref(),
                &install_dir,
                &self.paths.data_dir.join(TREES_DIR),
                name,
            )?,
        };

        // Key step: where it landed.
        for p in &outcome.install_paths {
            step!("installing → {}", p.display());
        }

        // Record the real version. For unpinned github/gitlab, ubi doesn't expose
        // the resolved tag (outcome is "latest"), so query the releases API once
        // to record an accurate string; falls back to the ubi value on failure.
        let installed_version = resolve_record_version(
            self.http.as_ref(),
            &parsed,
            tool.tag.as_deref(),
            tool.host.as_deref(),
            &outcome.installed_version,
        );
        // npm/cargo (and `go:…@latest`) have no way to report which version their
        // CLI just resolved, so they hand back the `latest` sentinel. Probe the
        // binary we just installed — the same mechanism `upgrade` uses to backfill
        // on the NEXT run, one run earlier, so state and the result line carry a
        // real version immediately. No network.
        let installed_version = resolve_sentinel_by_probe(
            self.runner.as_ref(),
            installed_version,
            &outcome.install_paths,
        );
        detail!("resolved version = {installed_version}");
        if let Some(asset) = &outcome.resolved_asset {
            detail!("resolved asset = {asset}");
        }
        if let Some(sha) = &outcome.sha256 {
            detail!("sha256 = {sha}");
        }

        // Record go/url modules for reference.
        let module = match parsed.source {
            SourceKind::Go => Some(parsed.locator.split('@').next().unwrap_or(&parsed.locator).to_string()),
            _ => None,
        };

        let now = crate::now_iso8601();
        Ok(ToolRecord {
            source: parsed.source.to_string(),
            installed_version,
            locator: Some(parsed.locator.clone()),
            resolved_asset: outcome.resolved_asset,
            module,
            install_paths: outcome.install_paths,
            install_root: outcome.install_root,
            sha256: outcome.sha256,
            installed_at: Some(now.clone()),
            updated_at: Some(now),
            pre_remove: tool.pre_remove.clone(),
            node,
        })
    }
}

/// Build the `list --json` document from config + state. An empty config is a
/// valid document with `tools: []` (never the human "no tools declared").
/// `path_exists` is a seam so tests need no filesystem.
fn list_report(
    cfg: &Config,
    state: &crate::state::State,
    path_exists: &dyn Fn(&std::path::Path) -> bool,
) -> report::ListReport {
    let tools: Vec<report::ListEntry> = cfg
        .tools
        .iter()
        .map(|(name, tool)| {
            let record = state.tool(name);
            // The spec is the source of truth; fall back to the recorded source
            // (then `unknown`) if it no longer parses.
            let source = cfg
                .parsed_spec(tool)
                .map(|p| p.source.to_string())
                .unwrap_or_else(|_| {
                    record.map(|r| r.source.clone()).unwrap_or_else(|| "unknown".into())
                });
            report::ListEntry::build(name, tool, &source, record, path_exists)
        })
        .collect();
    report::ListReport::new(cfg.settings.install_dir_path(), tools)
}

/// Read state without taking the write lock (for read-only commands, §8.6).
fn read_state_no_lock(path: &std::path::Path) -> Result<crate::state::State> {
    if !path.exists() {
        return Ok(crate::state::State::default());
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(crate::state::State::default());
    }
    crate::state::State::from_toml(&text)
}

/// One combined-search candidate: a GitHub repo (aqua-registry) or a conda
/// package (prefix.dev). Each renders the command a user should run next.
enum SearchHit {
    Aqua(crate::aqua::registry::Candidate),
    Pixi(crate::prefix_dev::Hit),
}

impl SearchHit {
    /// The bare name used for exact-match selection (repo / package name).
    fn name(&self) -> &str {
        match self {
            SearchHit::Aqua(c) => &c.repo,
            SearchHit::Pixi(h) => &h.name,
        }
    }

    /// The command to run next for this hit.
    ///
    /// * aqua → `ubix search <owner>/<repo> --aqua`: aqua synthesizes
    ///   `matching`/`exe`/etc. from the registry, so the user should inspect that
    ///   generated config first. NOT `ubix add owner/repo` — that installs via the
    ///   plain github source and SKIPS the aqua synthesis, which is misleading.
    /// * pixi → `ubix add pixi:<locator>`: the spec installs exactly this package.
    fn suggest_cmd(&self) -> String {
        match self {
            SearchHit::Aqua(c) => format!("ubix search {}/{} --aqua", c.owner, c.repo),
            SearchHit::Pixi(h) => format!("ubix add pixi:{}", pixi_locator(h)),
        }
    }

    /// A left-hand descriptor for the results table.
    fn descriptor(&self) -> String {
        match self {
            SearchHit::Aqua(c) => format!("{}/{}", c.owner, c.repo),
            SearchHit::Pixi(h) => format!("{}::{} ({})", h.channel, h.name, h.version),
        }
    }
}

/// The pixi locator for a hit: bare `name` for conda-forge (the default), else
/// conda's `channel::name` so install + latest-query target the right channel.
fn pixi_locator(h: &crate::prefix_dev::Hit) -> String {
    if h.channel == crate::prefix_dev::DEFAULT_CHANNEL {
        h.name.clone()
    } else {
        format!("{}::{}", h.channel, h.name)
    }
}

/// Fetch aqua-registry candidates for a fuzzy `query` (repo-name substring).
/// Uses a TTL-cached root index (see [`registry::root_index`]) so repeated
/// searches don't re-download it; `force` bypasses the cache. Returns all hits.
fn aqua_candidates(
    http: &dyn HttpClient,
    query: &str,
    force: bool,
) -> Result<Vec<crate::aqua::registry::Candidate>> {
    let text = crate::aqua::registry::root_index(http, force)?;
    Ok(crate::aqua::search_index(&text, query))
}

/// Print combined search results, grouped by source, each with its `ubix add`
/// command. An exact name match is starred so `--add` behavior is predictable.
fn print_search_results(query: &str, cands: &[SearchHit]) {
    let width = cands.iter().map(|c| c.descriptor().len()).max().unwrap_or(0).min(48);
    let mut printed_aqua = false;
    let mut printed_pixi = false;
    for c in cands {
        match c {
            SearchHit::Aqua(_) if !printed_aqua => {
                println!("# github (aqua-registry)");
                printed_aqua = true;
            }
            SearchHit::Pixi(_) if !printed_pixi => {
                println!("# conda (prefix.dev)");
                printed_pixi = true;
            }
            _ => {}
        }
        let star = if c.name() == query { " *" } else { "  " };
        println!("{star}{:<width$}   {}", c.descriptor(), c.suggest_cmd(), width = width);
    }
    println!(
        "# * = exact match. github hits → `ubix search … --aqua` to inspect the synthesized \
         config; pixi hits → `ubix add …`. Or append --add to install the exact match."
    );
}

/// Print the synthesized aqua `github:` snippet plus a one-line platform preview.
fn print_aqua_snippet(name: &str, tool: &ToolConfig) {
    print!("{}", crate::aqua::generate_snippet(name, tool));
    let (goos, goarch) = (crate::platform::goos(), crate::platform::goarch());
    // A synthesized `url:` tool has no ubi asset-picker; it renders a templated
    // URL and discovers {version} via version_source.
    if matches!(parse_spec(&tool.spec, SourceKind::Github).map(|p| p.source), Ok(SourceKind::Url)) {
        println!(
            "# url source: discovers {{version}} via version_source, renders {{os}}/{{arch}} for {goos}-{goarch}"
        );
        return;
    }
    if tool.matching.is_none() {
        println!("# no matching needed: ubi selects the asset for {goos}-{goarch} automatically");
        return;
    }
    match crate::aqua::current_platform_matching(tool) {
        Some(m) if !m.is_empty() => {
            println!("# on {goos}-{goarch}: matches asset containing `{m}`")
        }
        Some(_) => println!(
            "# no matching needed: ubi selects the asset for {goos}-{goarch} automatically"
        ),
        None => println!(
            "# note: {goos}-{goarch} is not among the supported platforms for this package"
        ),
    }
}

/// Determine the version string to record after a successful install.
///
/// * `tag` pinned → the tag (no query).
/// * unpinned github/gitlab → query the releases API for the latest tag (ubi
///   0.9 exposes no resolved-tag getter). `Ok(Version(v))` → `v`; error or
///   `NotApplicable` → `fallback` (the install already succeeded via ubi).
/// * other sources → `fallback` unchanged (they record their own real version).
pub fn resolve_record_version(
    http: &dyn HttpClient,
    parsed: &crate::sources::ParsedSpec,
    tag: Option<&str>,
    host: Option<&str>,
    fallback: &str,
) -> String {
    if let Some(t) = tag {
        return t.to_string();
    }
    // pixi: a pinned version arrives as a non-"latest" fallback and is kept as-is;
    // an unpinned install ("latest" sentinel) is backfilled from prefix.dev so
    // `outdated` can compare an accurate version next run.
    if parsed.source == SourceKind::Pixi {
        if fallback != "latest" {
            return fallback.to_string();
        }
        let (channel, name) = crate::sources::pixi::split_channel(&parsed.locator);
        return match crate::prefix_dev::latest_version(http, &channel, &name) {
            Ok(Some(v)) => v,
            _ => fallback.to_string(),
        };
    }
    if !matches!(parsed.source, SourceKind::Github | SourceKind::Gitlab) {
        return fallback.to_string();
    }
    match outdated::latest_version(http, parsed, host) {
        Ok(Latest::Version(v)) => v,
        Ok(Latest::NotApplicable) => {
            detail!("version query returned n/a; recording `{fallback}`");
            fallback.to_string()
        }
        Err(e) => {
            detail!("version query failed ({e}); recording `{fallback}`");
            fallback.to_string()
        }
    }
}

/// Install the latest stable Python via the freshly-installed uv, invoked by
/// ABSOLUTE path (`<install_dir>/uv`) since install_dir may not be on PATH yet.
/// Deliberately NOT `--default`: that flag drops a `python3` symlink in
/// install_dir, which precedes /usr/bin on PATH and hijacks every distro script
/// with a `#!/usr/bin/env python3` shebang (they then lose the system
/// dist-packages). uv finds its managed interpreters on its own, so `uv run`,
/// `uv venv` and `uv tool` are unaffected by the missing symlink.
fn run_python_runtime(runner: &dyn CommandRunner, install_dir: &std::path::Path) -> Result<()> {
    let uv = install_dir.join("uv");
    let uv_s = uv.to_string_lossy().into_owned();
    step!("uv python install (latest stable Python)…");
    let out = runner
        .run(&uv_s, &["python", "install"], &[])
        .context("running uv python install")?;
    if !out.success() {
        bail!("uv python install failed: {}", out.stderr.trim());
    }
    Ok(())
}

/// Install the latest LTS node and set it as the fnm default via the
/// freshly-installed fnm, invoked by ABSOLUTE path (`<install_dir>/fnm`).
/// Returns the argument passed to `fnm default` (the parsed `vX.Y.Z` or the
/// `lts-latest` alias fallback).
fn run_nodejs_runtime(
    runner: &dyn CommandRunner,
    install_dir: &std::path::Path,
) -> Result<String> {
    let fnm = install_dir.join("fnm");
    let fnm_s = fnm.to_string_lossy().into_owned();
    let default_arg = fnm_install_lts(runner, &fnm_s)?;
    fnm_set_default(runner, &fnm_s, &default_arg)?;
    Ok(default_arg)
}

/// The `upgrade` line announcing that npm tool `name` is reinstalled because the
/// fnm default node is not the one it was recorded on.
fn node_jump_notice(name: &str, recorded: Option<&str>, live: &str) -> String {
    match recorded {
        Some(old) => {
            format!("`{name}`: node default changed {old} -> {live} (will be reinstalled)")
        }
        None => format!(
            "`{name}`: no record of the node it was installed on (will be reinstalled on {live})"
        ),
    }
}

/// `upgrade --node-lts`: install the latest LTS via the `fnm` on PATH and make
/// it the fnm default unless it already is. Returns `Some((old, new))` when the
/// default actually moved, `None` when the LTS is unchanged (no `fnm default`;
/// with the `lts-latest` fallback, the live default is re-read to decide).
fn follow_node_lts(runner: &dyn CommandRunner) -> Result<Option<(Option<String>, String)>> {
    if !runner.which("fnm") {
        bail!("--node-lts needs fnm; run `ubix bootstrap nodejs` first");
    }
    let before = npm::current_default_node(runner);
    let target = fnm_install_lts(runner, "fnm")?;
    if before.as_deref() == Some(target.as_str()) {
        return Ok(None);
    }
    fnm_set_default(runner, "fnm", &target)?;
    if !target.starts_with('v') {
        // `lts-latest` fallback (no version in fnm's output): only the live
        // default tells whether the LTS actually moved.
        let after = npm::current_default_node(runner);
        return Ok(match after {
            Some(a) if before.as_deref() != Some(a.as_str()) => Some((before, a)),
            _ => None,
        });
    }
    Ok(Some((before, target)))
}

/// `fnm install --lts`; returns the installed `vX.Y.Z` parsed from its output,
/// else the `lts-latest` alias.
fn fnm_install_lts(runner: &dyn CommandRunner, fnm: &str) -> Result<String> {
    step!("fnm install --lts…");
    let out = runner
        .run(fnm, &["install", "--lts"], &[])
        .context("running fnm install --lts")?;
    if !out.success() {
        bail!("fnm install --lts failed: {}", out.stderr.trim());
    }
    let version = bootstrap::parse_semver_v(&out.stdout)
        .or_else(|| bootstrap::parse_semver_v(&out.stderr));
    Ok(version.unwrap_or_else(|| "lts-latest".to_string()))
}

/// `fnm default <arg>`.
fn fnm_set_default(runner: &dyn CommandRunner, fnm: &str, arg: &str) -> Result<()> {
    step!("fnm default {arg}…");
    let out = runner
        .run(fnm, &["default", arg], &[])
        .context("running fnm default")?;
    if !out.success() {
        bail!("fnm default failed: {}", out.stderr.trim());
    }
    Ok(())
}

/// Probe an installed binary's real version by running it, for backfilling
/// records stored as the `latest` sentinel. Tries `--version`, `-V`, `version`
/// in order; on each, runs `<bin> <flag>` via the runner, scans combined
/// stdout+stderr for the first semver (`v?MAJOR.MINOR.PATCH[-/+/.suffix]`), and
/// returns it (preserving a leading `v`). No network, no reinstall.
pub fn probe_binary_version(
    runner: &dyn CommandRunner,
    bin_path: &std::path::Path,
) -> Option<String> {
    let bin = bin_path.to_string_lossy();
    for flag in ["--version", "-V", "version"] {
        let Ok(out) = runner.run(&bin, &[flag], &[]) else {
            continue;
        };
        // Run the tool even on non-zero exit — some print version to stderr and
        // exit non-zero; scan whatever we got.
        let combined = format!("{}\n{}", out.stdout, out.stderr);
        if let Some(v) = scan_semver(&combined) {
            return Some(v);
        }
    }
    None
}

/// Find the first `v?MAJOR.MINOR.PATCH[suffix]` substring in `text`. Preserves a
/// leading `v`. Hand-rolled (no regex dep).
fn scan_semver(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        // Optional leading `v` (only when followed by a digit).
        let has_v = bytes[i] == b'v' && i + 1 < n && bytes[i + 1].is_ascii_digit();
        let start = i;
        let mut j = if has_v { i + 1 } else { i };
        if j < n && bytes[j].is_ascii_digit() {
            // MAJOR.MINOR.PATCH — require three dot-separated digit runs.
            if let Some(end) = match_core_semver(bytes, j) {
                j = end;
                // Optional pre-release / build suffix: [-+.][0-9A-Za-z.-]+
                if j < n && matches!(bytes[j], b'-' | b'+' | b'.') {
                    let mut k = j + 1;
                    while k < n && is_suffix_byte(bytes[k]) {
                        k += 1;
                    }
                    if k > j + 1 {
                        j = k;
                    }
                }
                return Some(text[start..j].to_string());
            }
        }
        i += 1;
    }
    None
}

/// Match `DIGITS.DIGITS.DIGITS` starting at `start`; return the end index or None.
fn match_core_semver(bytes: &[u8], start: usize) -> Option<usize> {
    let n = bytes.len();
    let mut i = start;
    for part in 0..3 {
        let run_start = i;
        while i < n && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == run_start {
            return None; // empty numeric run
        }
        if part < 2 {
            if i >= n || bytes[i] != b'.' {
                return None; // need a dot between the first three parts
            }
            i += 1;
        }
    }
    Some(i)
}

fn is_suffix_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'.' || b == b'-'
}

/// Compare two version strings ignoring ONE leading `v`/`V` on each, so a
/// backfilled bare `14.1.1` matches a tag `v14.1.1`.
pub fn same_version(a: &str, b: &str) -> bool {
    fn strip_v(s: &str) -> &str {
        s.strip_prefix('v').or_else(|| s.strip_prefix('V')).unwrap_or(s)
    }
    strip_v(a) == strip_v(b)
}

/// Replace a leftover `"latest"` sentinel with the version the freshly-installed
/// binary reports (`<bin> --version`, see [`probe_binary_version`]). Any other
/// version string, an empty path list, or a failed/uninformative probe leaves
/// the input untouched — an unresolved sentinel still means "allow upgrade".
fn resolve_sentinel_by_probe(
    runner: &dyn CommandRunner,
    version: String,
    install_paths: &[std::path::PathBuf],
) -> String {
    if version != "latest" {
        return version;
    }
    let Some(bin) = install_paths.first() else {
        return version;
    };
    match probe_binary_version(runner, bin) {
        Some(v) if v != "latest" => v,
        _ => version,
    }
}

/// The stdout line for a completed install/upgrade: `installed `x` v1.2.3` or
/// `upgraded `x` v1.0.0 -> v1.2.3`. `from` is `None` for a fresh install, which
/// has no previous version to show. `done` is the past-tense verb.
fn format_change(done: &str, name: &str, from: Option<&str>, to: &str) -> String {
    match from {
        Some(prev) => format!("{done} `{name}` {prev} -> {to}"),
        None => format!("{done} `{name}` {to}"),
    }
}

/// Render an installed version for the dry-run report, or `(none)` when unset.
fn installed_ver(installed: &Option<ToolRecord>) -> String {
    installed
        .as_ref()
        .map(|r| r.installed_version.clone())
        .unwrap_or_else(|| "(none)".into())
}

/// `upgrade`'s parallel lane for a tool (see [`parallel::run`]): package managers
/// with one shared global store (npm, cargo, uv tools, pixi global) queue per
/// source; release downloads (github/gitlab/url) and go each run on their own.
fn upgrade_lane(cfg: &Config, tool: &ToolConfig) -> Option<SourceKind> {
    let source = cfg.parsed_spec(tool).ok()?.source;
    matches!(
        source,
        SourceKind::Npm | SourceKind::Cargo | SourceKind::Pypi | SourceKind::Pixi
    )
    .then_some(source)
}

/// The per-tool action chosen by `decide_action`. `latest` carries the target
/// version string for the dry-run report (pin value or queried latest); `None`
/// means "install/reinstall to whatever the source resolves".
#[derive(Debug, PartialEq, Eq)]
pub enum UpgradeAction {
    /// Not installed → install to the target.
    Install { latest: Option<String> },
    /// Installed but out of date / forced → (re)install to the target.
    Upgrade { latest: Option<String> },
    /// Already at the target (or nothing to compare) → do nothing.
    Skip {
        /// Human explanation, also carried into the `--json` report.
        reason: String,
        /// True when the skip is because the tool sits on its `tag`/`version`
        /// pin (→ `pinned-skip` in `--json`), false for any other skip.
        pinned: bool,
        /// The version this skip settled on (the pin, or the queried latest);
        /// `None` when there was nothing to compare against.
        target: Option<String>,
    },
}

/// Which tools an `upgrade` invocation should act on.
#[derive(Debug, PartialEq, Eq)]
pub struct TargetSelection {
    /// Declared (config) tool names to converge/upgrade, in user-input order
    /// (or config order for `--all`).
    pub declared: Vec<String>,
    /// Orphan (state-only) tool names to report/prune, in user-input order (or
    /// state order for `--all`).
    pub orphans: Vec<String>,
}

/// Compute the upgrade scope from config keys, state keys, the requested names,
/// and `--all`. `config_keys`/`state_keys` preserve iteration order.
///
/// * `all = true` (names empty) → all declared tools + all orphans (state ∖ config).
/// * `names` non-empty → classify each name in input order:
///   * in config → declared.
///   * else in state (orphan) → orphan.
///   * in neither → error `no tool \`<n>\` in config or state`.
///   Order is preserved as given by `names` [R3]. Mixed config+orphan is allowed.
/// * names empty and `all = false` → empty selection (caller errors).
pub fn select_targets(
    config_keys: &[String],
    state_keys: &[String],
    names: &[String],
    all: bool,
) -> Result<TargetSelection> {
    let in_config = |n: &str| config_keys.iter().any(|c| c == n);
    let in_state = |n: &str| state_keys.iter().any(|s| s == n);

    if names.is_empty() {
        if all {
            return Ok(TargetSelection {
                declared: config_keys.to_vec(),
                orphans: state_keys
                    .iter()
                    .filter(|k| !in_config(k))
                    .cloned()
                    .collect(),
            });
        }
        return Ok(TargetSelection {
            declared: Vec::new(),
            orphans: Vec::new(),
        });
    }

    // Named subset: classify in input order, preserving duplicates-free order.
    let mut declared = Vec::new();
    let mut orphans = Vec::new();
    for n in names {
        if in_config(n) {
            if !declared.iter().any(|d| d == n) {
                declared.push(n.clone());
            }
        } else if in_state(n) {
            if !orphans.iter().any(|o| o == n) {
                orphans.push(n.clone());
            }
        } else {
            bail!("no tool `{n}` in config or state");
        }
    }
    Ok(TargetSelection { declared, orphans })
}

/// Format `ubix list` rows (name, spec, version) into aligned lines. The name
/// and spec columns are padded to the widest entry so output stays readable.
/// Max width of the spec column in `list`; longer specs (e.g. http templates
/// with a long URL) are truncated with `…` so alignment stays sane. Full spec
/// is always visible via `ubix info <name>`.
const LIST_SPEC_MAX: usize = 48;

/// Truncate `s` to at most `max` chars, appending `…` when shortened.
fn truncate_ellipsis(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

fn format_list(rows: &[(String, String, String)]) -> Vec<String> {
    let name_w = rows.iter().map(|(n, _, _)| n.chars().count()).max().unwrap_or(0);
    let specs: Vec<String> = rows
        .iter()
        .map(|(_, s, _)| truncate_ellipsis(s, LIST_SPEC_MAX))
        .collect();
    // Column width = widest (already-capped) spec, so it never exceeds the cap.
    let spec_w = specs.iter().map(|s| s.chars().count()).max().unwrap_or(0);
    rows.iter()
        .zip(specs.iter())
        .map(|((name, _, ver), spec)| format!("{name:<name_w$}  {spec:<spec_w$}  {ver}"))
        .collect()
}

/// Format the `ubix sources` table from every [`SourceKind`]. A header plus one
/// `PREFIX | BACKEND | EXAMPLE` row per source (aligned), with the summary and
/// install location on an indented second line. Data-driven from
/// `SourceKind::all()`.
fn format_sources() -> Vec<String> {
    let infos: Vec<_> = SourceKind::all().iter().map(|k| k.describe()).collect();
    // `prefix:` including the trailing colon for the PREFIX column.
    let prefix_col: Vec<String> = infos.iter().map(|i| format!("{}:", i.prefix)).collect();
    let prefix_w = prefix_col
        .iter()
        .map(String::len)
        .chain(std::iter::once("PREFIX".len()))
        .max()
        .unwrap_or(0);
    let backend_w = infos
        .iter()
        .map(|i| i.backend.len())
        .chain(std::iter::once("BACKEND".len()))
        .max()
        .unwrap_or(0);

    let mut out = Vec::new();
    out.push(format!(
        "{:<prefix_w$}  {:<backend_w$}  {}",
        "PREFIX", "BACKEND", "EXAMPLE"
    ));
    for (i, info) in infos.iter().enumerate() {
        out.push(format!(
            "{:<prefix_w$}  {:<backend_w$}  {}",
            prefix_col[i], info.backend, info.example
        ));
        out.push(format!(
            "{:prefix_w$}  {} · installs to {}",
            "", info.summary, info.location
        ));
    }
    // aqua is NOT a source kind — it is a config GENERATOR. It resolves an
    // aqua-registry package into a `github:` entry (spec + per-platform
    // matching) via `ubix add aqua:owner/repo` or `ubix search`.
    out.push(String::new());
    out.push("generator (not a source kind):".to_string());
    out.push(format!(
        "{:<prefix_w$}  {}  {}",
        "aqua:", "aqua-registry → github: config", "aqua:openai/codex"
    ));
    out.push(format!(
        "{:prefix_w$}  resolves an aqua package to a `github:` entry · via `add`/`search`",
        ""
    ));
    out
}

/// Parse repeatable `k=v` CLI values into a map (used for `--arch-replace`).
fn parse_kv_pairs(pairs: &[String]) -> Result<std::collections::BTreeMap<String, String>> {
    let mut map = std::collections::BTreeMap::new();
    for p in pairs {
        let (k, v) = p
            .split_once('=')
            .with_context(|| format!("expected `key=value`, got `{p}`"))?;
        if k.is_empty() {
            bail!("empty key in `{p}`");
        }
        map.insert(k.to_string(), v.to_string());
    }
    Ok(map)
}

/// De-duplicate names, preserving first-seen order (like [`select_targets`]).
fn dedup_names(names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(names.len());
    for n in names {
        if !out.iter().any(|k| k == n) {
            out.push(n.clone());
        }
    }
    out
}

/// Split an `owner/repo` string into its two non-empty segments.
pub fn split_owner_repo(s: &str) -> Result<(String, String)> {
    let segs: Vec<&str> = s.split('/').filter(|p| !p.is_empty()).collect();
    if s.split('/').count() != 2 || segs.len() != 2 {
        bail!("expected `owner/repo`, got `{s}`");
    }
    Ok((segs[0].to_string(), segs[1].to_string()))
}

/// Bare package name for registry homepage links: strip a `@`/`=` version pin.
fn pkg_base(locator: &str) -> &str {
    locator.split(['@', '=']).next().unwrap_or(locator)
}

/// Derive a tool name from a locator: last path segment, stripped of `@version`.
pub fn derive_name(locator: &str) -> String {
    let base = locator.rsplit('/').next().unwrap_or(locator);
    let base = base.split('@').next().unwrap_or(base);
    base.trim_end_matches(".tar.gz")
        .trim_end_matches(".tar.xz")
        .trim_end_matches(".zip")
        .to_string()
}

/// Whether `dir` appears as an entry in `$PATH`.
fn path_contains(dir: &std::path::Path) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|p| p == dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_kv_pairs_ok_and_errors() {
        let m = parse_kv_pairs(&["amd64=x64".to_string(), "arm64=arm64".to_string()]).unwrap();
        assert_eq!(m["amd64"], "x64");
        assert_eq!(m["arm64"], "arm64");
        assert!(parse_kv_pairs(&["novalue".to_string()]).is_err());
        assert!(parse_kv_pairs(&["=x".to_string()]).is_err());
    }

    #[test]
    fn cli_parses_template_add_flags() {
        let cli = Cli::try_parse_from([
            "ubix",
            "add",
            "template:https://h/{version}/{os}-{arch}/claude",
            "--version-source",
            "github:anthropics/claude-code",
            "--url-musl",
            "https://h/{version}/{os}-{arch}-musl/claude",
            "--arch-replace",
            "amd64=x64",
            "--os-replace",
            "darwin=macOS",
            "--exe",
            "claude",
        ])
        .unwrap();
        match cli.command {
            Command::Add(a) => {
                assert_eq!(a.version_source.as_deref(), Some("github:anthropics/claude-code"));
                assert!(a.url_musl.is_some());
                assert_eq!(a.arch_replace, vec!["amd64=x64".to_string()]);
                assert_eq!(a.os_replace, vec!["darwin=macOS".to_string()]);
                assert_eq!(a.exe.as_deref(), Some("claude"));
            }
            _ => panic!("expected add"),
        }
    }

    #[test]
    fn derive_name_owner_repo() {
        assert_eq!(derive_name("eza-community/eza"), "eza");
    }

    #[test]
    fn derive_name_go_module() {
        assert_eq!(derive_name("example.com/cmd/tool@latest"), "tool");
    }

    #[test]
    fn derive_name_url_archive() {
        assert_eq!(
            derive_name("https://example.com/something-linux.tar.gz"),
            "something-linux"
        );
    }

    #[test]
    fn cli_parses_add() {
        let cli = Cli::try_parse_from(["ubix", "add", "github:owner/repo", "--tag", "v1"]).unwrap();
        match cli.command {
            Command::Add(a) => {
                assert_eq!(a.spec, "github:owner/repo");
                assert_eq!(a.tag.as_deref(), Some("v1"));
            }
            _ => panic!("expected add"),
        }
    }

    #[test]
    fn cli_add_force_defaults_false_and_parses() {
        let plain = Cli::try_parse_from(["ubix", "add", "github:owner/repo"]).unwrap();
        match plain.command {
            Command::Add(a) => assert!(!a.force, "force should default to false"),
            _ => panic!("expected add"),
        }
        let forced =
            Cli::try_parse_from(["ubix", "add", "github:owner/repo", "--force"]).unwrap();
        match forced.command {
            Command::Add(a) => assert!(a.force),
            _ => panic!("expected add"),
        }
    }

    #[test]
    fn cli_parses_exes_list() {
        let cli =
            Cli::try_parse_from(["ubix", "add", "github:astral-sh/uv", "--exes", "uv,uvx"]).unwrap();
        match cli.command {
            Command::Add(a) => assert_eq!(a.exes, Some(vec!["uv".into(), "uvx".into()])),
            _ => panic!("expected add"),
        }
    }

    #[test]
    fn cli_parses_remove_multi_names() {
        // `remove a b c` → variadic names (regression: it used to take one).
        match Cli::try_parse_from(["ubix", "remove", "pier", "opencode", "herdr"])
            .unwrap()
            .command
        {
            Command::Remove(a) => {
                assert_eq!(a.names, vec!["pier", "opencode", "herdr"]);
                assert!(!a.force);
            }
            _ => panic!("expected remove"),
        }
        // Flags still bind after the names.
        match Cli::try_parse_from(["ubix", "remove", "pier", "--force"]).unwrap().command {
            Command::Remove(a) => {
                assert_eq!(a.names, vec!["pier"]);
                assert!(a.force);
            }
            _ => panic!("expected remove"),
        }
        // At least one name is required.
        assert!(Cli::try_parse_from(["ubix", "remove"]).is_err());
    }

    #[test]
    fn dedup_names_preserves_first_seen_order() {
        let names = ["b".to_string(), "a".to_string(), "b".to_string()];
        assert_eq!(dedup_names(&names), vec!["b".to_string(), "a".to_string()]);
        assert!(dedup_names(&[]).is_empty());
    }

    #[test]
    fn cli_parses_upgrade_flags() {
        let cli =
            Cli::try_parse_from(["ubix", "upgrade", "--all", "--dry-run", "--prune"]).unwrap();
        match cli.command {
            Command::Upgrade(a) => {
                assert!(a.all && a.dry_run && a.prune);
                assert!(a.names.is_empty());
            }
            _ => panic!("expected upgrade"),
        }
    }

    #[test]
    fn cli_parses_upgrade_multi_names() {
        // `upgrade foo bar` → two variadic names.
        match Cli::try_parse_from(["ubix", "upgrade", "foo", "bar"]).unwrap().command {
            Command::Upgrade(a) => {
                assert_eq!(a.names, vec!["foo".to_string(), "bar".to_string()]);
                assert!(!a.all);
            }
            _ => panic!("expected upgrade"),
        }
        // `upgrade foo --force` → name + flag.
        match Cli::try_parse_from(["ubix", "upgrade", "foo", "--force"]).unwrap().command {
            Command::Upgrade(a) => {
                assert_eq!(a.names, vec!["foo".to_string()]);
                assert!(a.force);
            }
            _ => panic!("expected upgrade"),
        }
        // Bare `upgrade` → no names, no --all (cmd errors at runtime).
        match Cli::try_parse_from(["ubix", "upgrade"]).unwrap().command {
            Command::Upgrade(a) => {
                assert!(a.names.is_empty() && !a.all);
            }
            _ => panic!("expected upgrade"),
        }
    }

    // ---- --json (§7.2) ----

    #[test]
    fn cli_parses_global_json_flag() {
        // Global flag: accepted both before and after the subcommand.
        assert!(Cli::try_parse_from(["ubix", "list", "--json"]).unwrap().json);
        assert!(Cli::try_parse_from(["ubix", "--json", "upgrade", "--all"]).unwrap().json);
        assert!(!Cli::try_parse_from(["ubix", "list"]).unwrap().json);
    }

    #[test]
    fn json_is_supported_only_by_list_and_upgrade() {
        let supported = [
            Cli::try_parse_from(["ubix", "list"]).unwrap().command,
            Cli::try_parse_from(["ubix", "upgrade", "--all"]).unwrap().command,
        ];
        for c in &supported {
            assert!(json_supported(c), "{} should support --json", command_name(c));
        }
        let unsupported = [
            Cli::try_parse_from(["ubix", "sources"]).unwrap().command,
            Cli::try_parse_from(["ubix", "doctor"]).unwrap().command,
            Cli::try_parse_from(["ubix", "info", "eza"]).unwrap().command,
            Cli::try_parse_from(["ubix", "add", "github:o/r"]).unwrap().command,
            Cli::try_parse_from(["ubix", "remove", "eza"]).unwrap().command,
            Cli::try_parse_from(["ubix", "edit"]).unwrap().command,
            Cli::try_parse_from(["ubix", "bootstrap", "rust"]).unwrap().command,
            Cli::try_parse_from(["ubix", "search", "eza"]).unwrap().command,
        ];
        for c in &unsupported {
            assert!(!json_supported(c), "{} must reject --json", command_name(c));
        }
    }

    #[test]
    fn json_on_unsupported_command_errors_loudly() {
        // `sources` has no JSON form: must fail (→ non-zero exit), never be a
        // silently-ignored flag. Nothing is dispatched, so no FS/network is hit.
        let mut app = test_app(MockHttp::new());
        app.json = true;
        let cli = Cli::try_parse_from(["ubix", "sources", "--json"]).unwrap();
        let err = app.run(cli).unwrap_err();
        assert!(
            err.to_string().contains("`--json` is not supported by `ubix sources`"),
            "{err}"
        );
    }

    #[test]
    fn list_report_carries_config_state_and_disk_truth() {
        let mut cfg = Config::default();
        cfg.settings.install_dir = "/opt/bin".into();
        let mut pinned = ToolConfig::from_spec("github:eza-community/eza");
        pinned.tag = Some("v0.23.4".into());
        cfg.tools.insert("eza".into(), pinned);
        cfg.tools.insert("ruff".into(), ToolConfig::from_spec("pypi:ruff"));

        let mut state = crate::state::State::default();
        let mut r = rec("v0.23.4");
        r.install_paths = vec![std::path::PathBuf::from("/opt/bin/eza")];
        r.installed_at = Some("2026-07-02T08:45:00Z".into());
        state.tools.insert("eza".into(), r);

        // Pretend the tracked binary was deleted behind our back.
        let doc = list_report(&cfg, &state, &|_| false);
        assert_eq!(doc.schema_version, crate::report::REPORT_SCHEMA_VERSION);
        assert_eq!(doc.install_dir, std::path::PathBuf::from("/opt/bin"));
        assert_eq!(doc.tools.len(), 2);

        let eza = &doc.tools[0];
        assert_eq!(eza.name, "eza");
        assert_eq!(eza.source, "github");
        assert_eq!(eza.spec, "github:eza-community/eza");
        assert_eq!(eza.tag.as_deref(), Some("v0.23.4"));
        assert_eq!(eza.installed_version.as_deref(), Some("v0.23.4"));
        assert!(eza.installed, "state record present");
        assert!(!eza.exists, "binary is gone from disk");
        assert_eq!(eza.missing_paths, vec![std::path::PathBuf::from("/opt/bin/eza")]);
        assert_eq!(eza.installed_at.as_deref(), Some("2026-07-02T08:45:00Z"));

        // Declared but never installed.
        let ruff = &doc.tools[1];
        assert_eq!(ruff.source, "pypi");
        assert!(!ruff.installed && !ruff.exists);
        assert!(ruff.installed_version.is_none());
    }

    #[test]
    fn list_report_empty_config_is_still_a_document() {
        let doc = list_report(&Config::default(), &crate::state::State::default(), &|_| true);
        assert!(doc.tools.is_empty());
        assert_eq!(doc.schema_version, crate::report::REPORT_SCHEMA_VERSION);
    }

    #[test]
    fn select_targets_all_is_config_plus_orphans() {
        let cfg = vec!["eza".to_string(), "ruff".to_string()];
        let state = vec!["eza".to_string(), "orphan".to_string()];
        let sel = select_targets(&cfg, &state, &[], true).unwrap();
        assert_eq!(sel.declared, vec!["eza", "ruff"]);
        assert_eq!(sel.orphans, vec!["orphan"]);
    }

    #[test]
    fn select_targets_known_config_name() {
        let cfg = vec!["eza".to_string(), "ruff".to_string()];
        let state = vec!["eza".to_string()];
        let sel = select_targets(&cfg, &state, &["ruff".to_string()], false).unwrap();
        assert_eq!(sel.declared, vec!["ruff"]);
        assert!(sel.orphans.is_empty());
    }

    #[test]
    fn select_targets_orphan_name() {
        let cfg = vec!["eza".to_string()];
        let state = vec!["eza".to_string(), "gone".to_string()];
        let sel = select_targets(&cfg, &state, &["gone".to_string()], false).unwrap();
        assert!(sel.declared.is_empty());
        assert_eq!(sel.orphans, vec!["gone"]);
    }

    #[test]
    fn select_targets_unknown_name_errors() {
        let cfg = vec!["eza".to_string()];
        let state = vec!["eza".to_string()];
        let err = select_targets(&cfg, &state, &["nope".to_string()], false).unwrap_err();
        assert!(err.to_string().contains("no tool `nope` in config or state"), "{err}");
    }

    #[test]
    fn select_targets_mixed_config_and_orphan_preserves_order() {
        // tool1 ∈ config, tool2 ∈ orphan; order must follow the input names.
        let cfg = vec!["tool1".to_string(), "zzz".to_string()];
        let state = vec!["tool2".to_string()];
        let sel = select_targets(
            &cfg,
            &state,
            &["tool1".to_string(), "tool2".to_string()],
            false,
        )
        .unwrap();
        assert_eq!(sel.declared, vec!["tool1"]);
        assert_eq!(sel.orphans, vec!["tool2"]);
    }

    #[test]
    fn select_targets_empty_no_all_is_empty() {
        let cfg = vec!["eza".to_string()];
        let state = vec!["eza".to_string()];
        let sel = select_targets(&cfg, &state, &[], false).unwrap();
        assert!(sel.declared.is_empty() && sel.orphans.is_empty());
    }

    use crate::sources::{ParsedSpec, SourceKind};

    #[test]
    fn resolve_record_version_tag_pin_no_query() {
        use crate::http::MockHttp;
        let parsed = ParsedSpec { source: SourceKind::Github, locator: "o/r".into() };
        // MockHttp has no canned responses; a query would error. Tag pin must not
        // query, so this returns the tag.
        let http = MockHttp::new();
        assert_eq!(
            resolve_record_version(&http, &parsed, Some("v1.2.3"), None, "latest"),
            "v1.2.3"
        );
    }

    #[test]
    fn resolve_record_version_github_unpinned_queries_latest() {
        use crate::http::MockHttp;
        let parsed = ParsedSpec {
            source: SourceKind::Github,
            locator: "eza-community/eza".into(),
        };
        let http = MockHttp::new().with_text(
            "https://api.github.com/repos/eza-community/eza/releases/latest",
            r#"{"tag_name":"v0.23.4"}"#,
        );
        assert_eq!(
            resolve_record_version(&http, &parsed, None, None, "latest"),
            "v0.23.4"
        );
    }

    #[test]
    fn resolve_record_version_github_query_error_falls_back() {
        use crate::http::MockHttp;
        let parsed = ParsedSpec { source: SourceKind::Github, locator: "o/r".into() };
        // No canned response → query errors → fallback preserved.
        let http = MockHttp::new();
        assert_eq!(
            resolve_record_version(&http, &parsed, None, None, "latest"),
            "latest"
        );
    }

    #[test]
    fn resolve_record_version_non_release_source_unchanged() {
        use crate::http::MockHttp;
        let parsed = ParsedSpec { source: SourceKind::Pypi, locator: "ruff".into() };
        // pypi never queries here; returns fallback unchanged (uv reports the real one).
        let http = MockHttp::new();
        assert_eq!(
            resolve_record_version(&http, &parsed, None, None, "0.6.9"),
            "0.6.9"
        );
    }

    #[test]
    fn resolve_record_version_gitlab_unpinned_queries_with_host() {
        use crate::http::MockHttp;
        let parsed = ParsedSpec {
            source: SourceKind::Gitlab,
            locator: "group/sub/repo".into(),
        };
        let http = MockHttp::new().with_text(
            "https://gitlab.fish/api/v4/projects/group%2Fsub%2Frepo/releases",
            r#"[{"tag_name":"v3.1.0"}]"#,
        );
        assert_eq!(
            resolve_record_version(&http, &parsed, None, Some("https://gitlab.fish"), "latest"),
            "v3.1.0"
        );
    }

    fn rec(version: &str) -> ToolRecord {
        ToolRecord {
            source: "github".into(),
            installed_version: version.into(),
            locator: None,
            resolved_asset: None,
            module: None,
            install_paths: vec![],
            install_root: None,
            sha256: None,
            installed_at: None,
            updated_at: None,
            pre_remove: None,
            node: None,
        }
    }

    // ---- action decision (decide_action) ----

    use crate::http::MockHttp;

    /// Build a test `App` with a mock http client and runner. Paths point at a
    /// throwaway dir; `decide_action` only touches http/runner (never the FS).
    fn test_app(http: MockHttp) -> App {
        App {
            paths: Paths { config_dir: "/tmp/ubix-test".into(), data_dir: "/tmp/ubix-test".into() },
            runner: Box::new(MockRunner::new()),
            http: Box::new(http),
            verbosity: crate::progress::Verbosity::Quiet,
            assume_yes: false,
            json: false,
        }
    }

    /// Run `decide_action` for a tool with no config/state extras beyond `tool`.
    fn decide(
        app: &App,
        parsed: &ParsedSpec,
        tool: &ToolConfig,
        installed: Option<&ToolRecord>,
        lts_jumped: bool,
        force: bool,
    ) -> UpgradeAction {
        let cfg = Config::default();
        app.decide_action(&cfg, parsed, tool, installed, lts_jumped, force).unwrap()
    }

    #[test]
    fn action_missing_pinned_installs() {
        // Pinned+missing must install (fixes the old skip-when-pinned bug).
        let app = test_app(MockHttp::new());
        let parsed = ParsedSpec { source: SourceKind::Github, locator: "o/r".into() };
        let mut tool = ToolConfig::from_spec("github:o/r");
        tool.tag = Some("v2".into());
        assert_eq!(
            decide(&app, &parsed, &tool, None, false, false),
            UpgradeAction::Install { latest: None }
        );
    }

    #[test]
    fn action_pinned_tag_same_version_skips() {
        let app = test_app(MockHttp::new());
        let parsed = ParsedSpec { source: SourceKind::Github, locator: "o/r".into() };
        let mut tool = ToolConfig::from_spec("github:o/r");
        // Installed bare `1.0.0` vs tag `v1.0.0` → same_version → skip.
        tool.tag = Some("v1.0.0".into());
        match decide(&app, &parsed, &tool, Some(&rec("1.0.0")), false, false) {
            // `pinned` drives the `pinned-skip` action in the --json report, and
            // `target` carries the pin the tool settled on.
            UpgradeAction::Skip { pinned, target, .. } => {
                assert!(pinned);
                assert_eq!(target.as_deref(), Some("v1.0.0"));
            }
            other => panic!("expected skip, got {other:?}"),
        }
    }

    #[test]
    fn action_already_at_latest_skip_is_not_pinned() {
        // A plain "already at latest" skip must NOT be reported as pinned-skip,
        // but still carries the version it settled on.
        let http = MockHttp::new().with_text(
            "https://api.github.com/repos/eza-community/eza/releases/latest",
            r#"{"tag_name":"v0.23.4"}"#,
        );
        let app = test_app(http);
        let parsed = ParsedSpec {
            source: SourceKind::Github,
            locator: "eza-community/eza".into(),
        };
        let tool = ToolConfig::from_spec("github:eza-community/eza");
        match decide(&app, &parsed, &tool, Some(&rec("v0.23.4")), false, false) {
            UpgradeAction::Skip { pinned, target, .. } => {
                assert!(!pinned);
                assert_eq!(target.as_deref(), Some("v0.23.4"));
            }
            other => panic!("expected skip, got {other:?}"),
        }
    }

    #[test]
    fn action_npm_version_pin_converges_and_skips() {
        // An npm tool pinned to a version must converge like pypi/cargo: skip
        // when already at the pin, upgrade (reinstall the pin) when it differs.
        // No HTTP is consulted for a pinned tool (registry latest is irrelevant).
        let app = test_app(MockHttp::new());
        let parsed = ParsedSpec { source: SourceKind::Npm, locator: "pnpm".into() };
        let mut tool = ToolConfig::from_spec("npm:pnpm");
        tool.version = Some("9.1.0".into());
        let mut installed = rec("9.1.0");
        installed.source = "npm".into();
        match decide(&app, &parsed, &tool, Some(&installed), false, false) {
            UpgradeAction::Skip { .. } => {}
            other => panic!("expected skip at pinned version, got {other:?}"),
        }
        // Different installed version → converge to the pin.
        let mut older = rec("8.0.0");
        older.source = "npm".into();
        match decide(&app, &parsed, &tool, Some(&older), false, false) {
            UpgradeAction::Upgrade { latest } => assert_eq!(latest.as_deref(), Some("9.1.0")),
            other => panic!("expected upgrade to pin, got {other:?}"),
        }
    }

    #[test]
    fn action_pinned_tag_differs_upgrades() {
        let app = test_app(MockHttp::new());
        let parsed = ParsedSpec { source: SourceKind::Github, locator: "o/r".into() };
        let mut tool = ToolConfig::from_spec("github:o/r");
        tool.tag = Some("v2".into());
        assert_eq!(
            decide(&app, &parsed, &tool, Some(&rec("v1")), false, false),
            UpgradeAction::Upgrade { latest: Some("v2".into()) }
        );
    }

    #[test]
    fn action_force_reinstalls_even_when_pinned_match() {
        let app = test_app(MockHttp::new());
        let parsed = ParsedSpec { source: SourceKind::Github, locator: "o/r".into() };
        let mut tool = ToolConfig::from_spec("github:o/r");
        tool.tag = Some("v1".into());
        assert_eq!(
            decide(&app, &parsed, &tool, Some(&rec("v1")), false, true),
            UpgradeAction::Upgrade { latest: None }
        );
    }

    #[test]
    fn action_pypi_pinned_version_converges() {
        let app = test_app(MockHttp::new());
        let parsed = ParsedSpec { source: SourceKind::Pypi, locator: "ruff".into() };
        let mut tool = ToolConfig::from_spec("pypi:ruff");
        tool.version = Some("0.7.0".into());
        assert_eq!(
            decide(&app, &parsed, &tool, Some(&rec("0.6.0")), false, false),
            UpgradeAction::Upgrade { latest: Some("0.7.0".into()) }
        );
        // Same version → skip.
        match decide(&app, &parsed, &tool, Some(&rec("0.7.0")), false, false) {
            UpgradeAction::Skip { .. } => {}
            other => panic!("expected skip, got {other:?}"),
        }
    }

    #[test]
    fn action_npm_lts_jump_reinstalls() {
        let app = test_app(MockHttp::new());
        let parsed = ParsedSpec { source: SourceKind::Npm, locator: "pnpm".into() };
        let tool = ToolConfig::from_spec("npm:pnpm");
        assert_eq!(
            decide(&app, &parsed, &tool, Some(&rec("latest")), true, false),
            UpgradeAction::Upgrade { latest: None }
        );
    }

    #[test]
    fn action_npm_sentinel_latest_allows_upgrade() {
        // npm record stuck on the literal `"latest"` sentinel (backfill failed):
        // allow an upgrade — never compare against the literal string.
        let app = test_app(MockHttp::new());
        let parsed = ParsedSpec { source: SourceKind::Npm, locator: "pnpm".into() };
        let tool = ToolConfig::from_spec("npm:pnpm");
        assert_eq!(
            decide(&app, &parsed, &tool, Some(&rec("latest")), false, false),
            UpgradeAction::Upgrade { latest: None }
        );
    }

    #[test]
    fn action_go_sentinel_latest_allows_upgrade() {
        let app = test_app(MockHttp::new());
        let parsed = ParsedSpec {
            source: SourceKind::Go,
            locator: "example.com/cmd/tool".into(),
        };
        let tool = ToolConfig::from_spec("go:example.com/cmd/tool@latest");
        assert_eq!(
            decide(&app, &parsed, &tool, Some(&rec("latest")), false, false),
            UpgradeAction::Upgrade { latest: None }
        );
    }

    #[test]
    fn action_unpinned_github_same_latest_skips() {
        let http = MockHttp::new().with_text(
            "https://api.github.com/repos/eza-community/eza/releases/latest",
            r#"{"tag_name":"v0.23.4"}"#,
        );
        let app = test_app(http);
        let parsed = ParsedSpec {
            source: SourceKind::Github,
            locator: "eza-community/eza".into(),
        };
        let tool = ToolConfig::from_spec("github:eza-community/eza");
        // Installed bare `0.23.4` vs latest `v0.23.4` → same_version → skip.
        match decide(&app, &parsed, &tool, Some(&rec("0.23.4")), false, false) {
            UpgradeAction::Skip { .. } => {}
            other => panic!("expected skip, got {other:?}"),
        }
    }

    #[test]
    fn action_unpinned_github_diff_latest_upgrades() {
        let http = MockHttp::new().with_text(
            "https://api.github.com/repos/eza-community/eza/releases/latest",
            r#"{"tag_name":"v0.23.4"}"#,
        );
        let app = test_app(http);
        let parsed = ParsedSpec {
            source: SourceKind::Github,
            locator: "eza-community/eza".into(),
        };
        let tool = ToolConfig::from_spec("github:eza-community/eza");
        assert_eq!(
            decide(&app, &parsed, &tool, Some(&rec("v0.20.0")), false, false),
            UpgradeAction::Upgrade { latest: Some("v0.23.4".into()) }
        );
    }

    #[test]
    fn action_unpinned_github_unknown_installed_upgrades() {
        // installed sentinel `"latest"` never backfilled → upgrade directly.
        let http = MockHttp::new().with_text(
            "https://api.github.com/repos/eza-community/eza/releases/latest",
            r#"{"tag_name":"v0.23.4"}"#,
        );
        let app = test_app(http);
        let parsed = ParsedSpec {
            source: SourceKind::Github,
            locator: "eza-community/eza".into(),
        };
        let tool = ToolConfig::from_spec("github:eza-community/eza");
        assert_eq!(
            decide(&app, &parsed, &tool, Some(&rec("latest")), false, false),
            UpgradeAction::Upgrade { latest: Some("v0.23.4".into()) }
        );
    }

    #[test]
    fn action_url_skips_unless_forced() {
        let app = test_app(MockHttp::new());
        let parsed = ParsedSpec {
            source: SourceKind::Url,
            locator: "https://x/y.tar.gz".into(),
        };
        let tool = ToolConfig::from_spec("url:https://x/y.tar.gz");
        match decide(&app, &parsed, &tool, Some(&rec("1.0.0")), false, false) {
            UpgradeAction::Skip { .. } => {}
            other => panic!("expected skip, got {other:?}"),
        }
        assert_eq!(
            decide(&app, &parsed, &tool, Some(&rec("1.0.0")), false, true),
            UpgradeAction::Upgrade { latest: None }
        );
    }

    #[test]
    fn probe_resolves_the_latest_sentinel_at_install_time() {
        // npm/cargo report `latest`; the freshly installed binary knows better.
        let bin = std::path::PathBuf::from("/home/u/.local/bin/wrangler");
        let runner = MockRunner::new().expect(
            "/home/u/.local/bin/wrangler --version",
            crate::runner::CommandOutput {
                status: 0,
                stdout: "4.126.0\n".into(),
                stderr: String::new(),
            },
        );
        assert_eq!(
            resolve_sentinel_by_probe(&runner, "latest".into(), &[bin]),
            "4.126.0"
        );
    }

    #[test]
    fn probe_leaves_a_real_version_and_a_failed_probe_alone() {
        let bin = std::path::PathBuf::from("/home/u/.local/bin/eza");
        // A real version is never re-probed (MockRunner would error if it were).
        assert_eq!(
            resolve_sentinel_by_probe(
                &MockRunner::new(),
                "v0.23.5".into(),
                std::slice::from_ref(&bin)
            ),
            "v0.23.5"
        );
        // Probe fails (no canned response) → the sentinel survives, so
        // decide_action still treats the tool as upgradable.
        assert_eq!(
            resolve_sentinel_by_probe(&MockRunner::new(), "latest".into(), &[bin]),
            "latest"
        );
        // Nothing tracked → nothing to probe.
        assert_eq!(
            resolve_sentinel_by_probe(&MockRunner::new(), "latest".into(), &[]),
            "latest"
        );
    }

    #[test]
    fn format_change_shows_old_and_new_version() {
        // Upgrade: both versions, so the log says what actually moved.
        assert_eq!(
            format_change("upgraded", "eza", Some("v0.20.0"), "v0.23.5"),
            "upgraded `eza` v0.20.0 -> v0.23.5"
        );
        // Fresh install: no previous version to show (and it reads `installed`,
        // not the old `installd`).
        assert_eq!(
            format_change("installed", "ruff", None, "0.6.9"),
            "installed `ruff` 0.6.9"
        );
        // --force reinstall at the same version is shown honestly.
        assert_eq!(
            format_change("upgraded", "eza", Some("v0.23.5"), "v0.23.5"),
            "upgraded `eza` v0.23.5 -> v0.23.5"
        );
    }

    #[test]
    fn format_list_aligns_and_shows_spec_and_version() {
        let rows = vec![
            ("eza".to_string(), "github:eza-community/eza".to_string(), "v0.23.4".to_string()),
            ("ruff".to_string(), "pypi:ruff".to_string(), "(not installed)".to_string()),
        ];
        let lines = format_list(&rows);
        // Name column padded to width of "ruff" (4); spec padded to widest spec.
        assert_eq!(lines[0], "eza   github:eza-community/eza  v0.23.4");
        assert!(lines[1].starts_with("ruff  pypi:ruff"));
        assert!(lines[1].ends_with("(not installed)"));
        // Both the spec and the version appear on each line.
        assert!(lines[0].contains("github:eza-community/eza"));
        assert!(lines[1].contains("pypi:ruff"));
    }

    #[test]
    fn format_list_empty() {
        assert!(format_list(&[]).is_empty());
    }

    #[test]
    fn format_list_truncates_long_spec() {
        let long = format!("template:https://example.com/{}/bin", "x".repeat(200));
        let rows = vec![("claude".to_string(), long, "(not installed)".to_string())];
        let lines = format_list(&rows);
        // Spec is capped at LIST_SPEC_MAX chars and ends with the ellipsis.
        let spec_part = lines[0].split("  ").nth(1).unwrap();
        assert_eq!(spec_part.chars().count(), LIST_SPEC_MAX);
        assert!(spec_part.ends_with('…'));
        assert!(lines[0].ends_with("(not installed)"));
    }

    #[test]
    fn format_sources_has_header_and_every_source() {
        let lines = format_sources();
        // Header + two lines (row + summary) per source, plus the aqua generator
        // note block (blank + heading + 2 lines).
        assert_eq!(lines.len(), 1 + SourceKind::all().len() * 2 + 4);
        // aqua is documented as a generator, NOT a SourceKind.
        let joined_all = lines.join("\n");
        assert!(joined_all.contains("generator (not a source kind)"));
        assert!(joined_all.contains("aqua:openai/codex"));
        assert!(lines[0].contains("PREFIX"));
        assert!(lines[0].contains("BACKEND"));
        assert!(lines[0].contains("EXAMPLE"));
        let joined = lines.join("\n");
        // Every prefix, example, backend, and install location appear.
        for &k in SourceKind::all() {
            let info = k.describe();
            assert!(joined.contains(&format!("{}:", info.prefix)), "missing prefix {}", info.prefix);
            assert!(joined.contains(info.example), "missing example {}", info.example);
            assert!(joined.contains(info.backend), "missing backend {}", info.backend);
            assert!(joined.contains(info.location), "missing location {}", info.location);
        }
        // The location is rendered as an "installs to <location>" suffix.
        assert!(joined.contains("installs to "));
        // Spot-check a couple of the required backend strings.
        assert!(joined.contains("ubi (GitHub Releases)"));
        assert!(joined.contains("cargo install --root ~/.local"));
        // Spot-check locations: the default install_dir and npm's fnm alias path.
        assert!(joined.contains("~/.local/bin"));
        assert!(joined.contains("~/.local/share/fnm/aliases/default/bin"));
    }

    #[test]
    fn cli_parses_sources_subcommand() {
        let cli = Cli::try_parse_from(["ubix", "sources"]).unwrap();
        assert!(matches!(cli.command, Command::Sources));
    }

    #[test]
    fn cli_parses_search_flags() {
        let cli = Cli::try_parse_from(["ubix", "search", "codex", "--add", "--name", "cx"]).unwrap();
        match cli.command {
            Command::Search(a) => {
                assert_eq!(a.query, "codex");
                assert!(a.add);
                assert_eq!(a.name.as_deref(), Some("cx"));
            }
            _ => panic!("expected search"),
        }
    }

    #[test]
    fn split_owner_repo_ok_and_errors() {
        assert_eq!(split_owner_repo("openai/codex").unwrap(), ("openai".into(), "codex".into()));
        assert!(split_owner_repo("codex").is_err());
        assert!(split_owner_repo("a/b/c").is_err());
    }

    // ---- bootstrap python/nodejs runtime command construction ----
    use crate::runner::{CommandOutput, MockRunner};
    use std::path::Path;

    fn ok_out(stdout: &str) -> CommandOutput {
        CommandOutput { status: 0, stdout: stdout.into(), stderr: String::new() }
    }

    #[test]
    fn nodejs_runtime_absolute_path_and_parsed_version() {
        let dir = "/home/u/.local/bin";
        // fnm invoked by ABSOLUTE path; version parsed from install output.
        let runner = MockRunner::new()
            .expect(
                "/home/u/.local/bin/fnm install --lts",
                ok_out("Installing Node v22.14.0 (x64)\n"),
            )
            .expect("/home/u/.local/bin/fnm default v22.14.0", ok_out(""));
        let arg = run_nodejs_runtime(&runner, Path::new(dir)).unwrap();
        assert_eq!(arg, "v22.14.0");
        // Verify arg order + absolute path of the recorded calls.
        let calls = runner.calls.borrow();
        assert_eq!(calls[0].program, "/home/u/.local/bin/fnm");
        assert_eq!(calls[0].args, vec!["install", "--lts"]);
        assert_eq!(calls[1].program, "/home/u/.local/bin/fnm");
        assert_eq!(calls[1].args, vec!["default", "v22.14.0"]);
    }

    /// Build a test `App` around a specific runner (paths point at a throwaway
    /// dir; `ensure_toolchain`'s bail path never touches the FS).
    fn app_with_runner(runner: MockRunner) -> App {
        App {
            paths: Paths { config_dir: "/tmp/ubix-test".into(), data_dir: "/tmp/ubix-test".into() },
            runner: Box::new(runner),
            http: Box::new(MockHttp::new()),
            verbosity: crate::progress::Verbosity::Quiet,
            assume_yes: false,
            json: false,
        }
    }

    #[test]
    fn ensure_toolchain_ok_when_present() {
        // cargo on PATH → no prompt, no bail.
        let app = app_with_runner(MockRunner::new().with_present("cargo"));
        assert!(app.ensure_toolchain(SourceKind::Cargo).is_ok());
    }

    #[test]
    fn ensure_toolchain_bails_with_bootstrap_hint_non_interactive() {
        // Missing toolchain + non-interactive (test stdin is not a TTY) + no
        // --yes → bail pointing at the exact `ubix bootstrap` command.
        let cases = [
            (SourceKind::Cargo, "ubix bootstrap rust"),
            (SourceKind::Go, "ubix bootstrap go"),
            (SourceKind::Pypi, "ubix bootstrap python"),
            (SourceKind::Pixi, "ubix bootstrap pixi"),
            (SourceKind::Npm, "ubix bootstrap nodejs"),
        ];
        for (source, hint) in cases {
            let app = app_with_runner(MockRunner::new());
            let err = app.ensure_toolchain(source).unwrap_err().to_string();
            assert!(err.contains(hint), "source {source:?}: {err}");
            assert!(err.contains("--yes"), "source {source:?} should mention --yes: {err}");
        }
    }

    #[test]
    fn ensure_toolchain_npm_needs_default_node_even_with_fnm() {
        // fnm present but no default node → still routes to bootstrap nodejs
        // (a bare `ubix add fnm` would not be enough).
        let runner = MockRunner::new().with_present("fnm").expect(
            "fnm exec --using=default -- node --version",
            CommandOutput { status: 1, stdout: String::new(), stderr: "no default".into() },
        );
        let app = app_with_runner(runner);
        let err = app.ensure_toolchain(SourceKind::Npm).unwrap_err().to_string();
        assert!(err.contains("ubix bootstrap nodejs"), "{err}");
    }

    #[test]
    fn ensure_toolchain_noop_for_non_toolchain_sources() {
        // github/gitlab/url don't ride a language toolchain → always Ok.
        let app = app_with_runner(MockRunner::new());
        assert!(app.ensure_toolchain(SourceKind::Github).is_ok());
        assert!(app.ensure_toolchain(SourceKind::Url).is_ok());
    }

    #[test]
    fn nodejs_runtime_falls_back_to_lts_latest_alias() {
        let dir = "/opt/bin";
        let runner = MockRunner::new()
            .expect("/opt/bin/fnm install --lts", ok_out("done, no version line\n"))
            .expect("/opt/bin/fnm default lts-latest", ok_out(""));
        let arg = run_nodejs_runtime(&runner, Path::new(dir)).unwrap();
        assert_eq!(arg, "lts-latest");
    }

    #[test]
    fn python_runtime_installs_without_default_flag() {
        // No `--default`: it would symlink `python3` into install_dir and shadow
        // /usr/bin/python3 for every distro script on PATH.
        let dir = "/home/u/.local/bin";
        let runner =
            MockRunner::new().expect("/home/u/.local/bin/uv python install", ok_out(""));
        run_python_runtime(&runner, Path::new(dir)).unwrap();
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].program, "/home/u/.local/bin/uv");
        assert_eq!(calls[0].args, vec!["python", "install"]);
    }

    #[test]
    fn python_runtime_errors_when_uv_fails() {
        let dir = "/home/u/.local/bin";
        let runner = MockRunner::new().expect(
            "/home/u/.local/bin/uv python install",
            CommandOutput { status: 2, stdout: String::new(), stderr: "no such version".into() },
        );
        let err = run_python_runtime(&runner, Path::new(dir)).unwrap_err();
        assert!(err.to_string().contains("no such version"));
    }

    // ---- version backfill helpers ----

    #[test]
    fn probe_version_from_version_flag() {
        let runner = MockRunner::new()
            .expect("/bin/rg --version", ok_out("ripgrep 14.1.1\nfeatures:+pcre2\n"));
        assert_eq!(
            probe_binary_version(&runner, Path::new("/bin/rg")).as_deref(),
            Some("14.1.1")
        );
    }

    #[test]
    fn probe_version_falls_through_to_dash_capital_v() {
        // `--version` yields no semver; `-V` does.
        let runner = MockRunner::new()
            .expect("/bin/tool --version", ok_out("no version info here\n"))
            .expect("/bin/tool -V", ok_out("tool version 2.0.5\n"));
        assert_eq!(
            probe_binary_version(&runner, Path::new("/bin/tool")).as_deref(),
            Some("2.0.5")
        );
    }

    #[test]
    fn probe_version_prerelease_and_leading_v() {
        let rc = MockRunner::new().expect("/b/x --version", ok_out("x 1.2.3-rc.1\n"));
        assert_eq!(probe_binary_version(&rc, Path::new("/b/x")).as_deref(), Some("1.2.3-rc.1"));
        // Preserves a leading `v`.
        let v = MockRunner::new().expect("/b/eza --version", ok_out("eza v0.23.4\n"));
        assert_eq!(probe_binary_version(&v, Path::new("/b/eza")).as_deref(), Some("v0.23.4"));
    }

    #[test]
    fn probe_version_none_when_no_semver() {
        let runner = MockRunner::new()
            .expect("/b/x --version", ok_out("unknown"))
            .expect("/b/x -V", ok_out("still nothing"))
            .expect("/b/x version", ok_out("nope 1.2 only two parts"));
        assert_eq!(probe_binary_version(&runner, Path::new("/b/x")), None);
    }

    #[test]
    fn probe_version_reads_stderr_too() {
        // Some tools print version to stderr (and may exit non-zero).
        let runner = MockRunner::new().expect(
            "/b/x --version",
            CommandOutput { status: 1, stdout: String::new(), stderr: "x 3.4.5\n".into() },
        );
        assert_eq!(probe_binary_version(&runner, Path::new("/b/x")).as_deref(), Some("3.4.5"));
    }

    #[test]
    fn same_version_ignores_leading_v() {
        assert!(same_version("v1.2.3", "1.2.3"));
        assert!(same_version("1.2.3", "v1.2.3"));
        assert!(same_version("v1.2.3", "v1.2.3"));
        assert!(!same_version("1.2.3", "1.2.4"));
        assert!(!same_version("v1.2.3", "1.2.4"));
    }

    // ---- lifecycle hooks through the real upgrade flow ----
    //
    // A fixed `url:` tool is the one source that installs offline through the
    // seams (MockHttp bytes → real atomic install into a tempdir), so it drives
    // `cmd_upgrade` end to end with the MockRunner standing in for the hook.

    const HOOK_URL: &str = "https://example.invalid/rtk";
    const HOOK_KEY: &str = "rtk init -g --agent pi";

    use crate::runner::CallLog;

    /// A throwaway config/state/install_dir triple holding one `rtk` tool with
    /// `post_install`/`pre_remove` hooks. Returns the tempdir (keep it alive),
    /// the App, and a handle onto the runner's call log.
    fn hook_fixture(runner: MockRunner, json: bool) -> (tempfile::TempDir, App, CallLog) {
        let log = runner.calls_handle();
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let mut cfg = Config::default();
        cfg.settings.install_dir = bin.to_string_lossy().into_owned();
        let mut tool = ToolConfig::from_spec(format!("url:{HOOK_URL}"));
        tool.post_install = Some(HOOK_KEY.split(' ').map(str::to_string).collect());
        tool.pre_remove = Some(vec!["rtk".into(), "init".into(), "--uninstall".into()]);
        cfg.tools.insert("rtk".into(), tool);
        cfg.save(&dir.path().join("config.toml")).unwrap();
        let app = App {
            paths: Paths { config_dir: dir.path().to_path_buf(), data_dir: dir.path().to_path_buf() },
            runner: Box::new(runner),
            http: Box::new(MockHttp::new().with_bytes(HOOK_URL, b"#!/bin/sh\nexit 0\n".to_vec())),
            verbosity: crate::progress::Verbosity::Quiet,
            assume_yes: false,
            json,
        };
        (dir, app, log)
    }

    fn upgrade_args(force: bool, dry_run: bool) -> UpgradeArgs {
        UpgradeArgs {
            names: vec![],
            all: true,
            force,
            dry_run,
            prune: true,
            node_lts: false,
            wait: false,
        }
    }

    const FNM_NODE_VERSION: &str = "fnm exec --using=default -- node --version";

    #[test]
    fn follow_node_lts_sets_default_only_when_lts_moved() {
        // New LTS → `fnm default <ver>` (the PATH fnm, not an install_dir one).
        let runner = MockRunner::new()
            .with_present("fnm")
            .expect(FNM_NODE_VERSION, ok_out("v22.14.0\n"))
            .expect("fnm install --lts", ok_out("Installing Node v24.11.0 (x64)\n"))
            .expect("fnm default v24.11.0", ok_out(""));
        let moved = follow_node_lts(&runner).unwrap();
        assert_eq!(moved, Some((Some("v22.14.0".into()), "v24.11.0".into())));
        assert_eq!(runner.last_call().unwrap().args, vec!["default", "v24.11.0"]);

        // LTS unchanged (fnm warns "already installed") → no `fnm default`.
        let runner = MockRunner::new()
            .with_present("fnm")
            .expect(FNM_NODE_VERSION, ok_out("v24.11.0\n"))
            .expect(
                "fnm install --lts",
                CommandOutput {
                    status: 0,
                    stdout: "Installing Node v24.11.0 (x64)\n".into(),
                    stderr: "warning: Version already installed\n".into(),
                },
            );
        assert_eq!(follow_node_lts(&runner).unwrap(), None);
        assert!(runner.calls.borrow().iter().all(|c| c.args.first().map(String::as_str) != Some("default")));
    }

    /// `MockRunner` whose `node --version` answers change per call (before /
    /// after `fnm default`), which the static canned responses can't express.
    struct SeqNodeRunner {
        inner: MockRunner,
        node_versions: std::sync::Mutex<Vec<&'static str>>,
    }

    impl CommandRunner for SeqNodeRunner {
        fn run(&self, program: &str, args: &[&str], envs: &[(&str, &str)]) -> Result<CommandOutput> {
            if format!("{program} {}", args.join(" ")) == FNM_NODE_VERSION {
                return Ok(ok_out(self.node_versions.lock().unwrap().remove(0)));
            }
            self.inner.run(program, args, envs)
        }
        fn run_in(
            &self,
            program: &str,
            args: &[&str],
            envs: &[(&str, &str)],
            cwd: &Path,
            timeout: std::time::Duration,
        ) -> Result<CommandOutput> {
            self.inner.run_in(program, args, envs, cwd, timeout)
        }
        fn run_interactive(&self, program: &str, args: &[&str]) -> Result<i32> {
            self.inner.run_interactive(program, args)
        }
        fn which(&self, program: &str) -> bool {
            self.inner.which(program)
        }
    }

    #[test]
    fn follow_node_lts_lts_latest_fallback_reports_only_a_real_move() {
        let fallback = || {
            MockRunner::new()
                .with_present("fnm")
                .expect("fnm install --lts", ok_out("done, no version line\n"))
                .expect("fnm default lts-latest", ok_out(""))
        };
        // Live default unchanged after `fnm default lts-latest` → nothing to report.
        let runner = SeqNodeRunner {
            inner: fallback(),
            node_versions: vec!["v24.11.0\n", "v24.11.0\n"].into(),
        };
        assert_eq!(follow_node_lts(&runner).unwrap(), None);

        // Live default moved → report the real version, never `lts-latest`.
        let runner = SeqNodeRunner {
            inner: fallback(),
            node_versions: vec!["v22.14.0\n", "v24.11.0\n"].into(),
        };
        let moved = follow_node_lts(&runner).unwrap();
        assert_eq!(moved, Some((Some("v22.14.0".into()), "v24.11.0".into())));
    }

    #[test]
    fn follow_node_lts_needs_fnm_and_surfaces_install_failure() {
        let err = follow_node_lts(&MockRunner::new()).unwrap_err().to_string();
        assert!(err.contains("ubix bootstrap nodejs"), "{err}");

        let runner = MockRunner::new()
            .with_present("fnm")
            .expect(FNM_NODE_VERSION, ok_out("v22.14.0\n"))
            .expect(
                "fnm install --lts",
                CommandOutput { status: 1, stdout: String::new(), stderr: "offline".into() },
            );
        let err = follow_node_lts(&runner).unwrap_err().to_string();
        assert!(err.contains("fnm install --lts failed: offline"), "{err}");
    }

    #[test]
    fn upgrade_node_lts_runs_fnm_first_but_not_on_dry_run() {
        let runner = MockRunner::new()
            .with_present("fnm")
            .expect(HOOK_KEY, ok_out(""))
            .expect(FNM_NODE_VERSION, ok_out("v22.14.0\n"))
            .expect("fnm install --lts", ok_out("Installing Node v24.11.0 (x64)\n"))
            .expect("fnm default v24.11.0", ok_out(""));
        let (_dir, app, log) = hook_fixture(runner, false);

        // --dry-run: reports only, never touches fnm.
        app.cmd_upgrade(UpgradeArgs { node_lts: true, ..upgrade_args(false, true) }).unwrap();
        assert!(log.borrow().iter().all(|c| c.program != "fnm"), "{:?}", log.borrow());

        // Real run: fnm install --lts + fnm default happen before any tool work.
        app.cmd_upgrade(UpgradeArgs { node_lts: true, ..upgrade_args(false, false) }).unwrap();
        let calls = log.borrow();
        let argv: Vec<String> =
            calls.iter().map(|c| format!("{} {}", c.program, c.args.join(" "))).collect();
        assert_eq!(&argv[..3], [FNM_NODE_VERSION, "fnm install --lts", "fnm default v24.11.0"]);
        assert_eq!(argv[3], HOOK_KEY);
    }

    #[test]
    fn post_install_runs_on_install_and_force_reinstall_but_not_on_noop() {
        let runner = MockRunner::new().expect(HOOK_KEY, ok_out(""));
        let (dir, app, log) = hook_fixture(runner, false);
        let bin_dir = dir.path().join("bin");
        // 1) fresh install → hook runs once, with install_dir as cwd and on PATH.
        app.cmd_upgrade(upgrade_args(false, false)).unwrap();
        let state = read_state_no_lock(&dir.path().join("state.toml")).unwrap();
        let rec = state.tool("rtk").expect("installed");
        assert!(rec.install_paths[0].exists());
        // The pre_remove hook is recorded so a later orphan prune can run it.
        assert_eq!(rec.pre_remove.as_ref().unwrap()[1], "init");
        {
            let calls = log.borrow();
            assert_eq!(calls.len(), 1, "{calls:?}");
            assert_eq!(calls[0].program, "rtk");
            assert_eq!(calls[0].args, vec!["init", "-g", "--agent", "pi"]);
            assert_eq!(calls[0].cwd.as_deref(), Some(bin_dir.as_path()));
            assert_eq!(calls[0].envs[0].0, "PATH");
            assert!(calls[0].envs[0].1.starts_with(&bin_dir.display().to_string()));
        }

        // 2) already current (fixed url → skip) → no hook.
        app.cmd_upgrade(upgrade_args(false, false)).unwrap();
        assert_eq!(log.borrow().len(), 1);

        // 3) --dry-run (even with --force) → prints only, no hook.
        app.cmd_upgrade(upgrade_args(true, true)).unwrap();
        assert_eq!(log.borrow().len(), 1);

        // 4) --force reinstall counts as an install → hook runs again.
        app.cmd_upgrade(upgrade_args(true, false)).unwrap();
        assert_eq!(log.borrow().len(), 2);
    }

    #[test]
    fn failing_post_install_keeps_install_and_fails_the_run() {
        let runner = MockRunner::new().expect(
            HOOK_KEY,
            CommandOutput { status: 7, stdout: String::new(), stderr: "no PI dir\n".into() },
        );
        // Human mode: the error is the run's error, state still records the tool.
        let (dir, app, _log) = hook_fixture(runner, false);
        let err = app.cmd_upgrade(upgrade_args(false, false)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("post_install hook `rtk init -g --agent pi` exited 7: no PI dir"), "{msg}");
        let state = read_state_no_lock(&dir.path().join("state.toml")).unwrap();
        assert!(state.tool("rtk").unwrap().install_paths[0].exists());

        // --json: the entry stays `installed` with `error`, the run exits non-zero.
        let runner = MockRunner::new().expect(
            HOOK_KEY,
            CommandOutput { status: 7, stdout: String::new(), stderr: "no PI dir\n".into() },
        );
        let (dir, app, _log) = hook_fixture(runner, true);
        let err = app.cmd_upgrade(upgrade_args(false, false)).unwrap_err();
        assert!(err.to_string().contains("1 tool(s) failed"), "{err}");
        let state = read_state_no_lock(&dir.path().join("state.toml")).unwrap();
        assert!(state.tool("rtk").is_some());
    }

    #[test]
    fn prune_dry_run_and_failing_pre_remove_keep_the_orphan() {
        let runner = MockRunner::new()
            .expect(HOOK_KEY, ok_out(""))
            .expect(
                "rtk init --uninstall",
                CommandOutput { status: 3, stdout: String::new(), stderr: "still in use".into() },
            );
        let (dir, app, log) = hook_fixture(runner, true);
        app.cmd_upgrade(upgrade_args(false, false)).unwrap();
        // Drop rtk from config → it is now an orphan carrying a recorded pre_remove.
        let cfg_path = dir.path().join("config.toml");
        let mut cfg = Config::load(&cfg_path).unwrap().unwrap();
        cfg.tools.remove("rtk");
        cfg.save(&cfg_path).unwrap();

        // dry-run: no hook call.
        app.cmd_upgrade(upgrade_args(false, true)).unwrap();
        assert_eq!(log.borrow().len(), 1);

        // prune: the hook fails → binary + state survive, run fails (json).
        let err = app.cmd_upgrade(upgrade_args(false, false)).unwrap_err();
        assert!(err.to_string().contains("1 tool(s) failed"), "{err}");
        let state = read_state_no_lock(&dir.path().join("state.toml")).unwrap();
        let rec = state.tool("rtk").expect("orphan must survive a failed pre_remove");
        assert!(rec.install_paths[0].exists());
        assert_eq!(log.borrow().last().unwrap().args, vec!["init", "--uninstall"]);
    }

    // ---- parallel upgrade ----

    /// Many `url:` tools upgraded through the parallel path: every tool that
    /// landed is recorded in the one state write even when others fail, and a
    /// multi-failure run names each failed tool.
    #[test]
    fn parallel_upgrade_records_every_success_and_names_each_failure() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let mut cfg = Config::default();
        cfg.settings.install_dir = bin.to_string_lossy().into_owned();
        let mut http = MockHttp::new();
        let names: Vec<String> = (0..9).map(|i| format!("t{i}")).collect();
        for n in &names {
            let url = format!("https://example.invalid/{n}");
            cfg.tools.insert(n.clone(), ToolConfig::from_spec(format!("url:{url}")));
            // t3 and t7 have no download → their installs fail.
            if n != "t3" && n != "t7" {
                http = http.with_bytes(&url, format!("#!/bin/sh\necho {n}\n").into_bytes());
            }
        }
        cfg.save(&dir.path().join("config.toml")).unwrap();
        let app = App {
            paths: Paths { config_dir: dir.path().to_path_buf(), data_dir: dir.path().to_path_buf() },
            runner: Box::new(MockRunner::new()),
            http: Box::new(http),
            verbosity: crate::progress::Verbosity::Quiet,
            assume_yes: false,
            json: false,
        };

        let err = app.cmd_upgrade(upgrade_args(false, false)).unwrap_err().to_string();
        assert!(err.contains("2 of 9 tool(s) failed: t3, t7"), "{err}");
        let state = read_state_no_lock(&dir.path().join("state.toml")).unwrap();
        for n in &names {
            match n.as_str() {
                "t3" | "t7" => assert!(state.tool(n).is_none(), "{n}"),
                _ => {
                    let rec = state.tool(n).unwrap_or_else(|| panic!("{n} not recorded"));
                    let body = std::fs::read_to_string(&rec.install_paths[0]).unwrap();
                    assert!(body.contains(&format!("echo {n}")), "{n}: {body}");
                }
            }
        }
    }

    /// `--json` over a mix of queued (cargo) and parallel (url) tools with
    /// failures in both: `tools[]` stays in config order, the failed count is
    /// exact, and every success is in state.
    #[test]
    fn parallel_upgrade_json_keeps_config_order_and_counts_failures() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let mut cfg = Config::default();
        cfg.settings.install_dir = bin.to_string_lossy().into_owned();
        let root = cargo::root_for(&bin).to_string_lossy().into_owned();
        let mut http = MockHttp::new();
        let mut runner = MockRunner::new().with_present("cargo");
        // (name, failing?) — cargo tools share one serial lane, url tools don't.
        let tools = [
            ("a-url", false),
            ("b-cargo", false),
            ("c-url", true),
            ("d-cargo", true),
            ("e-url", false),
            ("f-cargo", false),
            ("g-url", false),
            ("h-url", false),
        ];
        for (name, bad) in tools {
            let krate = name.replace('-', "");
            let tool = if name.ends_with("cargo") {
                let tool = ToolConfig::from_spec(format!("cargo:{krate}"));
                let key = format!("cargo {}", cargo::install_args(&tool, &krate, &root).join(" "));
                runner = if bad {
                    runner.expect(
                        &key,
                        CommandOutput { status: 101, stdout: String::new(), stderr: "boom".into() },
                    )
                } else {
                    let exe = bin.join(&krate);
                    runner
                        .expect(&key, ok_out(&format!("Installing {}\n", exe.display())))
                        .expect(&format!("{} --version", exe.display()), ok_out(&format!("{krate} 1.2.3\n")))
                };
                tool
            } else {
                let url = format!("https://example.invalid/{krate}");
                if !bad {
                    http = http.with_bytes(&url, b"#!/bin/sh\n".to_vec());
                }
                ToolConfig::from_spec(format!("url:{url}"))
            };
            cfg.tools.insert(name.into(), tool);
        }
        cfg.save(&dir.path().join("config.toml")).unwrap();
        let app = App {
            paths: Paths { config_dir: dir.path().to_path_buf(), data_dir: dir.path().to_path_buf() },
            runner: Box::new(runner),
            http: Box::new(http),
            verbosity: crate::progress::Verbosity::Quiet,
            assume_yes: false,
            json: true,
        };

        let err = app.cmd_upgrade(upgrade_args(false, false)).unwrap_err().to_string();
        assert!(err.contains("2 tool(s) failed"), "{err}");
        let doc: serde_json::Value =
            serde_json::from_str(&report::take_emitted().expect("one JSON document")).unwrap();
        let got: Vec<(&str, &str)> = doc["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (t["name"].as_str().unwrap(), t["action"].as_str().unwrap()))
            .collect();
        let want: Vec<(&str, &str)> = tools
            .iter()
            .map(|&(n, bad)| (n, if bad { "failed" } else { "installed" }))
            .collect();
        assert_eq!(got, want);
        assert_eq!(doc["summary"]["failed"], 2, "{doc}");
        assert_eq!(doc["tools"][1]["to_version"], "1.2.3", "{doc}");
        assert!(doc["tools"][3]["error"].as_str().unwrap().contains("boom"), "{doc}");

        let state = read_state_no_lock(&dir.path().join("state.toml")).unwrap();
        for (name, bad) in tools {
            assert_eq!(state.tool(name).is_none(), bad, "{name}");
        }
    }

    #[test]
    fn upgrade_lanes_queue_package_managers_only() {
        let cfg = Config::default();
        let lane = |spec: &str| upgrade_lane(&cfg, &ToolConfig::from_spec(spec.to_string()));
        assert_eq!(lane("npm:wrangler"), Some(SourceKind::Npm));
        assert_eq!(lane("cargo:ripgrep"), Some(SourceKind::Cargo));
        assert_eq!(lane("pypi:ruff"), Some(SourceKind::Pypi));
        assert_eq!(lane("pixi:vim"), Some(SourceKind::Pixi));
        assert_eq!(lane("github:sharkdp/fd"), None);
        assert_eq!(lane("go:golang.org/x/tools/gopls"), None);
        assert_eq!(lane("url:https://example.invalid/x"), None);
    }

    // ---- keep_tree lifecycle through the App (state + remove) ----

    /// A zip in the aws-cli layout whose `aws` carries `tag`.
    fn aws_zip(tag: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut z = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, data) in [
            ("aws/dist/aws", tag),
            ("aws/dist/aws_completer", b"completer".as_slice()),
            ("aws/dist/libpython3.14.so.1.0", b"runtime".as_slice()),
        ] {
            z.start_file(name, opts).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap();
        buf.into_inner()
    }

    /// An App rooted in `root` (config/data/bin) declaring `aws-cli` as `tool`.
    fn tree_app(root: &Path, tool: &str) -> App {
        let http = MockHttp::new()
            .with_bytes("https://example.com/aws-1.zip", aws_zip(b"one"))
            .with_bytes("https://example.com/aws-2.zip", aws_zip(b"two"));
        let config = format!(
            "[settings]\ninstall_dir = \"{}\"\n[tools.aws-cli]\n{tool}\n",
            root.join("bin").display()
        );
        std::fs::create_dir_all(root.join("cfg")).unwrap();
        std::fs::write(root.join("cfg/config.toml"), config).unwrap();
        App {
            paths: Paths { config_dir: root.join("cfg"), data_dir: root.join("data") },
            ..test_app(http)
        }
    }

    fn load_state(root: &Path) -> crate::state::State {
        let text = std::fs::read_to_string(root.join("data/state.toml")).unwrap();
        crate::state::State::from_toml(&text).unwrap()
    }

    fn run_cmd(app: &App, args: &[&str]) {
        let mut argv = vec!["ubix"];
        argv.extend_from_slice(args);
        app.run(Cli::try_parse_from(argv).unwrap()).unwrap();
    }

    const KEPT: &str = "spec = \"url:https://example.com/aws-{version}.zip\"\nversion = \"1\"\n\
                        keep_tree = \"aws/dist\"\nexes = [\"aws\", \"aws_completer\"]";

    #[test]
    fn keep_tree_install_root_reaches_state_and_remove_deletes_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_cmd(&tree_app(root, KEPT), &["upgrade", "aws-cli"]);
        let trees = root.join("data").join(TREES_DIR).join("aws-cli");
        let state = load_state(root);
        let rec = &state.tools["aws-cli"];
        assert_eq!(rec.install_root.as_deref(), Some(trees.as_path()));
        assert_eq!(std::fs::read(root.join("bin/aws")).unwrap(), b"one");

        run_cmd(&tree_app(root, KEPT), &["remove", "aws-cli"]);
        assert!(!trees.exists(), "tree removed");
        assert!(root.join("bin/aws").symlink_metadata().is_err());
        assert!(root.join("bin/aws_completer").symlink_metadata().is_err());
        let state = load_state(root);
        assert!(!state.tools.contains_key("aws-cli"));
    }

    #[test]
    fn auto_tree_from_aqua_import_reaches_state_and_remove() {
        // What `add aqua:aws/aws-cli` writes now: basename exes + the marker.
        let auto = "spec = \"url:https://example.com/aws-{version}.zip\"\nversion = \"1\"\n\
                    keep_tree_auto = true\nexes = [\"aws\", \"aws_completer\"]";
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_cmd(&tree_app(root, auto), &["upgrade", "aws-cli"]);
        let trees = root.join("data").join(TREES_DIR).join("aws-cli");
        assert_eq!(load_state(root).tools["aws-cli"].install_root.as_deref(), Some(trees.as_path()));
        assert!(root.join("bin/aws").symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(root.join("bin/aws")).unwrap(), b"one");
        run_cmd(&tree_app(root, auto), &["remove", "aws-cli"]);
        assert!(!trees.exists());
        assert!(root.join("bin/aws").symlink_metadata().is_err());
    }

    #[test]
    fn dropping_keep_tree_on_upgrade_retires_tree_after_state_save() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_cmd(&tree_app(root, KEPT), &["upgrade", "aws-cli"]);
        // Upgrade to a plain install that also no longer lists aws_completer.
        let plain = "spec = \"url:https://example.com/aws-{version}.zip\"\nversion = \"2\"\nexe = \"aws\"";
        run_cmd(&tree_app(root, plain), &["upgrade", "aws-cli"]);
        assert!(!root.join("data").join(TREES_DIR).join("aws-cli").exists());
        assert!(root.join("bin/aws_completer").symlink_metadata().is_err());
        assert!(root.join("bin/aws").symlink_metadata().unwrap().file_type().is_file());
        assert_eq!(std::fs::read(root.join("bin/aws")).unwrap(), b"two");
        let state = load_state(root);
        assert_eq!(state.tools["aws-cli"].install_root, None);
    }

    // ---- npm node tracking through the real upgrade flow ----

    const NPM_CONFIG: &str = "[tools.a]\nspec = \"npm:a\"\n[tools.b]\nspec = \"npm:b\"\n";

    /// `a` and `b` installed at their latest `1.0.0`, `node` being an optional
    /// `node = …` line for each record.
    fn npm_state(node: &str) -> String {
        ["a", "b"]
            .map(|n| {
                format!(
                    "[tools.{n}]\nsource = \"npm\"\ninstalled_version = \"1.0.0\"\n\
                     install_paths = []\n{node}\n"
                )
            })
            .concat()
    }

    fn npm_root(state: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cfg")).unwrap();
        std::fs::create_dir_all(dir.path().join("data")).unwrap();
        std::fs::write(dir.path().join("cfg/config.toml"), NPM_CONFIG).unwrap();
        std::fs::write(dir.path().join("data/state.toml"), state).unwrap();
        dir
    }

    /// Run `ubix <args>` with `live` as the fnm default node; returns the result
    /// and the packages `npm i -g` was invoked for.
    fn npm_run(root: &Path, live: &str, npm_ok: bool, args: &[&str]) -> (Result<()>, Vec<String>) {
        let mut runner = MockRunner::new()
            .with_present("fnm")
            .expect(FNM_NODE_VERSION, ok_out(&format!("{live}\n")))
            .expect("fnm env", ok_out("export FNM_DIR=\"/fnm\"\n"));
        let mut http = MockHttp::new();
        for n in ["a", "b"] {
            let status = if npm_ok { 0 } else { 1 };
            runner = runner
                .expect(
                    &format!("fnm exec --using=default -- npm i -g {n}"),
                    CommandOutput { status, stdout: String::new(), stderr: "boom".into() },
                )
                .expect(&format!("/fnm/aliases/default/bin/{n} --version"), ok_out("1.0.0\n"));
            http = http.with_text(
                &format!("https://registry.npmjs.org/{n}/latest"),
                r#"{"version":"1.0.0"}"#,
            );
        }
        let log = runner.calls_handle();
        let app = App {
            paths: Paths { config_dir: root.join("cfg"), data_dir: root.join("data") },
            runner: Box::new(runner),
            ..test_app(http)
        };
        let argv = ["ubix"].iter().chain(args);
        let result = app.run(Cli::try_parse_from(argv).unwrap());
        let installs = log
            .borrow()
            .iter()
            .filter(|c| c.args.iter().any(|a| a == "i"))
            .map(|c| c.args.last().unwrap().clone())
            .collect();
        (result, installs)
    }

    /// The packages a successful run installed.
    fn npm_installs(root: &Path, live: &str, args: &[&str]) -> Vec<String> {
        let (result, installs) = npm_run(root, live, true, args);
        result.unwrap();
        installs
    }

    fn node_of(root: &Path, name: &str) -> Option<String> {
        load_state(root).tools[name].node.clone()
    }

    #[test]
    fn npm_install_records_node_and_scoped_upgrade_settles() {
        // Both the `add` flow and an upgrade that installs a missing tool record it.
        for args in [&["add", "npm:a", "--force"][..], &["upgrade", "a"]] {
            let dir = npm_root("");
            let root = dir.path();
            assert_eq!(npm_installs(root, "v22.0.0", args), ["a"]);
            assert_eq!(node_of(root, "a").as_deref(), Some("v22.0.0"));
            assert!(npm_installs(root, "v22.0.0", &["upgrade", "a"]).is_empty());
        }
    }

    #[test]
    fn npm_node_jump_is_tracked_per_tool() {
        let dir = npm_root(&npm_state("node = \"v20.0.0\""));
        let root = dir.path();
        // A dry run neither installs nor records.
        assert!(npm_installs(root, "v22.0.0", &["upgrade", "a", "--dry-run"]).is_empty());
        assert_eq!(node_of(root, "a").as_deref(), Some("v20.0.0"));

        assert_eq!(npm_installs(root, "v22.0.0", &["upgrade", "a"]), ["a"]);
        assert_eq!(node_of(root, "b").as_deref(), Some("v20.0.0"));
        assert!(npm_installs(root, "v22.0.0", &["upgrade", "a"]).is_empty());
        // `b` still has its own jump pending; `--all` leaves the settled `a` alone.
        assert_eq!(npm_installs(root, "v22.0.0", &["upgrade", "--all"]), ["b"]);
        assert!(npm_installs(root, "v22.0.0", &["upgrade", "--all"]).is_empty());

        // Next jump, one scoped upgrade at a time.
        assert_eq!(npm_installs(root, "v24.0.0", &["upgrade", "a"]), ["a"]);
        assert_eq!(npm_installs(root, "v24.0.0", &["upgrade", "b"]), ["b"]);
        assert!(npm_installs(root, "v24.0.0", &["upgrade", "a", "b"]).is_empty());
    }

    #[test]
    fn npm_legacy_state_uses_the_global_node() {
        let legacy = format!("{}[_runtime]\nnode_default = \"v22.0.0\"\n", npm_state(""));
        let dir = npm_root(&legacy);
        let root = dir.path();
        assert!(npm_installs(root, "v22.0.0", &["upgrade", "--all"]).is_empty());
        // A jump after the migration: the scoped upgrade must not lose `b`'s.
        assert_eq!(npm_installs(root, "v24.0.0", &["upgrade", "a"]), ["a"]);
        assert_eq!(node_of(root, "b").as_deref(), Some("v22.0.0"));
        let text = std::fs::read_to_string(root.join("data/state.toml")).unwrap();
        assert!(!text.contains("_runtime"), "{text}");
        assert_eq!(npm_installs(root, "v24.0.0", &["upgrade", "b"]), ["b"]);
    }

    #[test]
    fn npm_legacy_state_without_global_reinstalls_once() {
        let dir = npm_root(&npm_state(""));
        let root = dir.path();
        assert_eq!(npm_installs(root, "v22.0.0", &["upgrade", "a"]), ["a"]);
        assert!(npm_installs(root, "v22.0.0", &["upgrade", "a"]).is_empty());
        assert_eq!(npm_installs(root, "v22.0.0", &["upgrade", "b"]), ["b"]);
    }

    #[test]
    fn npm_failed_install_keeps_the_recorded_node() {
        let dir = npm_root(&npm_state("node = \"v20.0.0\""));
        let root = dir.path();
        let (result, installs) = npm_run(root, "v22.0.0", false, &["upgrade", "a"]);
        assert!(result.unwrap_err().to_string().contains("boom"));
        assert_eq!(installs, ["a"]);
        assert_eq!(node_of(root, "a").as_deref(), Some("v20.0.0"));
        // Still pending, so the next run retries.
        assert_eq!(npm_installs(root, "v22.0.0", &["upgrade", "a"]), ["a"]);
    }

    #[test]
    fn node_jump_notice_never_claims_a_change_from_none() {
        assert_eq!(
            node_jump_notice("a", Some("v20.0.0"), "v22.0.0"),
            "`a`: node default changed v20.0.0 -> v22.0.0 (will be reinstalled)"
        );
        assert_eq!(
            node_jump_notice("a", None, "v22.0.0"),
            "`a`: no record of the node it was installed on (will be reinstalled on v22.0.0)"
        );
    }
}
