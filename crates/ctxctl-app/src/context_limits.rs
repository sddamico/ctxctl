use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use ctxctl_domain::{CompactionLimit, Harness};
use serde_json::Value;

/// Where each harness keeps what the user set about how full a session gets before it compacts.
///
/// No harness reports the limit it settled on, so this follows its documented precedence. Files are
/// read each time, because `ctxctl mcp` outlives a change such as Claude Code's `/autocompact`.
#[derive(Clone, Debug, Default)]
pub struct ContextLimits {
    /// `CLAUDE_CODE_MAX_CONTEXT_TOKENS`: the window of a model that Claude Code doesn't
    /// recognize, such as a gateway alias or a local model. It ignores this for the others.
    pub claude_unknown_model_window: Option<u64>,
    /// `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, which overrides every settings file.
    pub claude_compact: Option<u64>,
    /// `DISABLE_AUTO_COMPACT` or `DISABLE_COMPACT`.
    pub claude_never_compacts: bool,
    /// Claude Code's settings files, highest precedence first.
    pub claude_settings: Vec<ConfigFile>,
    pub codex: CodexConfig,
    /// `AGY_CLI_AUTO_COMPACT_OVERRIDE`.
    pub agy_compact: Option<CompactAt>,
}

#[derive(Clone, Debug)]
pub struct ConfigFile {
    /// What the meter calls it.
    pub name: &'static str,
    pub path: PathBuf,
}

/// Where Codex looks for `config.toml`.
#[derive(Clone, Debug, Default)]
pub struct CodexConfig {
    pub home: PathBuf,
    /// The directory the session runs in.
    pub cwd: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CompactAt {
    Tokens(u64),
    PercentOfWindow(f64),
}

impl ContextLimits {
    /// The smallest compaction window that Claude Code accepts. It raises a lower one to this in
    /// the environment, and ignores it in a settings file.
    const LEAST_CLAUDE_COMPACT: u64 = 100_000;

    /// `var` looks up one of the harnesses' own variables.
    pub(crate) fn load(
        claude_config_dir: &Path,
        codex_home: &Path,
        cwd: Option<PathBuf>,
        var: impl Fn(&str) -> Option<OsString>,
    ) -> Self {
        // Claude Code sets it for what it starts. In a shell, the project is the one that `cwd` is in.
        let claude_project = var("CLAUDE_PROJECT_DIR").map(PathBuf::from).or_else(|| cwd.clone());
        let var = |name| var(name)?.into_string().ok();
        let is_on = |name| var(name).is_some_and(|v| !matches!(v.trim(), "" | "0" | "false"));
        Self {
            claude_unknown_model_window: var("CLAUDE_CODE_MAX_CONTEXT_TOKENS").and_then(|v| parse_tokens(&v)),
            claude_compact: var("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
                .and_then(|v| parse_tokens(&v))
                .map(|tokens| tokens.max(Self::LEAST_CLAUDE_COMPACT)),
            claude_never_compacts: is_on("DISABLE_AUTO_COMPACT") || is_on("DISABLE_COMPACT"),
            claude_settings: claude_settings_files(claude_config_dir, claude_project.as_deref()),
            codex: CodexConfig {
                home: codex_home.to_path_buf(),
                cwd,
            },
            agy_compact: var("AGY_CLI_AUTO_COMPACT_OVERRIDE").and_then(|v| parse_compact_at(&v)),
        }
    }

    /// The window of the session's model. `known` comes from the transcript or the catalog.
    pub fn window(&self, harness: Harness, known: Option<u64>) -> Option<u64> {
        match harness {
            Harness::Claude => known.or(self.claude_unknown_model_window),
            Harness::Codex | Harness::Agy => known,
        }
    }

    /// Where the user set the session to compact, if that is before its `window` is full.
    pub fn compaction(&self, harness: Harness, model: Option<&str>, window: Option<u64>) -> Option<CompactionLimit> {
        let limit = match harness {
            Harness::Claude => self.claude_compaction(model),
            Harness::Codex => self.codex.compaction(),
            Harness::Agy => self
                .agy_compact
                .and_then(|at| at.tokens(window))
                .map(|tokens| set_in("AGY_CLI_AUTO_COMPACT_OVERRIDE", tokens)),
        };
        limit.filter(|limit| window.is_none_or(|window| limit.tokens < window))
    }

    fn claude_compaction(&self, model: Option<&str>) -> Option<CompactionLimit> {
        let settings: Vec<(&str, Value)> = self
            .claude_settings
            .iter()
            .filter_map(|file| {
                let content = fs::read_to_string(&file.path).ok()?;
                Some((file.name, serde_json::from_str(&content).ok()?))
            })
            .collect();
        let enabled = settings
            .iter()
            .find_map(|(_, s)| s.get("autoCompactEnabled")?.as_bool());
        if self.claude_never_compacts || enabled == Some(false) {
            return None;
        }
        if let Some(tokens) = self.claude_compact {
            return Some(set_in("CLAUDE_CODE_AUTO_COMPACT_WINDOW", tokens));
        }
        let (name, window) = settings
            .iter()
            .find_map(|(name, s)| Some((name, claude_window_setting(s, model)?)))?;
        // The other valid value is `"auto"`, and Claude Code doesn't report where that compacts.
        window.as_u64().map(|tokens| set_in(name, tokens))
    }
}

fn set_in(name: &str, tokens: u64) -> CompactionLimit {
    CompactionLimit {
        tokens,
        set_in: name.to_string(),
    }
}

/// Every file that Claude Code reads `autoCompactWindow` from, highest precedence first.
/// <https://code.claude.com/docs/en/settings#settings-precedence>
fn claude_settings_files(config_dir: &Path, project: Option<&Path>) -> Vec<ConfigFile> {
    let managed_dir = if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode"
    } else {
        "/etc/claude-code"
    };
    let file = |name, path| ConfigFile { name, path };
    let mut files = vec![file(
        "managed-settings.json",
        Path::new(managed_dir).join("managed-settings.json"),
    )];
    let user = config_dir.join("settings.json");
    if let Some(project) = project {
        // One local file serves a whole repository and its worktrees. Before 2.1.211 it was in the project.
        let local_dirs = main_checkout(project).into_iter().chain([project.to_path_buf()]);
        files.extend(local_dirs.map(|dir| file("settings.local.json", dir.join(".claude/settings.local.json"))));
        // In the home directory, they are the same file.
        let shared = project.join(".claude/settings.json");
        files.extend((shared != user).then(|| file("project settings.json", shared)));
    }
    files.push(file("user settings.json", user));
    files
}

/// The window that a settings file gives a model: a number of tokens, or `"auto"`.
fn claude_window_setting<'a>(settings: &'a Value, model: Option<&str>) -> Option<&'a Value> {
    let model = model.map(claude_model_name);
    let for_model = settings
        .get("modelSettings")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .find(|(name, _)| Some(claude_model_name(name)) == model)
        .map(|(_, settings)| settings);
    for_model
        .into_iter()
        .chain([settings])
        .filter_map(|s| s.get("autoCompactWindow"))
        .find(|window| {
            window.as_str() == Some("auto")
                || window
                    .as_u64()
                    .is_some_and(|tokens| tokens >= ContextLimits::LEAST_CLAUDE_COMPACT)
        })
}

/// A model's ID without `[1m]` or a release date, which is how Claude Code matches `modelSettings`.
fn claude_model_name(id: &str) -> &str {
    let id = id.strip_suffix("[1m]").unwrap_or(id);
    match id.rsplit_once('-') {
        Some((name, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => id,
    }
}

impl CodexConfig {
    /// <https://learn.chatgpt.com/docs/config-file/config-basic#configuration-precedence>
    fn compaction(&self) -> Option<CompactionLimit> {
        let user = read_toml(&self.home.join("config.toml"));
        let mut layers: Vec<(&str, toml::Table)> = self
            .trusted_project_dirs(user.as_ref())
            .iter()
            .filter_map(|dir| Some(("project config.toml", read_toml(&dir.join("config.toml"))?)))
            .collect();
        layers.extend(user.map(|config| ("user config.toml", config)));
        layers.extend(read_toml(Path::new("/etc/codex/config.toml")).map(|config| ("system config.toml", config)));

        // Any scope but the default counts only part of the context, which can't be measured from here.
        let scope = layers
            .iter()
            .find_map(|(_, config)| config.get("model_auto_compact_token_limit_scope")?.as_str());
        if scope.is_some_and(|scope| scope != "total") {
            return None;
        }
        layers.iter().find_map(|(name, config)| {
            let limit = config.get("model_auto_compact_token_limit")?.as_integer()?;
            let tokens = u64::try_from(limit).ok().filter(|&tokens| tokens > 0)?;
            Some(set_in(name, tokens))
        })
    }

    /// The `.codex` directories between the session's and its repository's root, closest first.
    /// Codex ignores them until the user trusts the project, which it records in the user's config.
    fn trusted_project_dirs(&self, user: Option<&toml::Table>) -> Vec<PathBuf> {
        let Some((cwd, projects)) = self.cwd.as_deref().zip(user.and_then(|u| u.get("projects"))) else {
            return Vec::new();
        };
        let root = checkout_root(cwd).unwrap_or(cwd);
        let main_checkout = main_checkout(cwd);
        let is_trusted = |dir: &Path| {
            [Some(dir), Some(root), main_checkout.as_deref()]
                .into_iter()
                .flatten()
                .find_map(|dir| projects.get(dir.to_str()?)?.get("trust_level")?.as_str())
                == Some("trusted")
        };
        cwd.ancestors()
            .take_while(|dir| dir.starts_with(root))
            .filter(|dir| is_trusted(dir))
            .map(|dir| dir.join(".codex"))
            .filter(|dir| *dir != self.home)
            .collect()
    }
}

fn read_toml(path: &Path) -> Option<toml::Table> {
    fs::read_to_string(path).ok()?.parse().ok()
}

/// The root of the git checkout or worktree that holds `dir`.
fn checkout_root(dir: &Path) -> Option<&Path> {
    dir.ancestors().find(|dir| dir.join(".git").exists())
}

/// As `checkout_root`, but for a linked worktree it is the root of the checkout it was made from.
fn main_checkout(dir: &Path) -> Option<PathBuf> {
    let root = checkout_root(dir)?;
    // A worktree's `.git` is a file: `gitdir: <main checkout>/.git/worktrees/<name>`
    let main = fs::read_to_string(root.join(".git")).ok().and_then(|link| {
        let worktrees = Path::new(link.strip_prefix("gitdir:")?.trim()).parent()?;
        let git_dir = worktrees.parent()?;
        (worktrees.ends_with(".git/worktrees")).then(|| git_dir.parent().map(Path::to_path_buf))?
    });
    Some(main.unwrap_or_else(|| root.to_path_buf()))
}

impl CompactAt {
    fn tokens(self, window: Option<u64>) -> Option<u64> {
        match self {
            Self::Tokens(tokens) => Some(tokens),
            Self::PercentOfWindow(percent) => window.map(|w| whole_tokens(w as f64 * percent / 100.0)),
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "part of a token doesn't count, and a float cast stops at the ends of the range"
)]
fn whole_tokens(tokens: f64) -> u64 {
    tokens as u64
}

/// Reads a positive number of tokens, such as `200000`, `200k` or `0.5M`.
fn parse_tokens(value: &str) -> Option<u64> {
    let value = value.trim();
    let (number, unit) = if let Some(thousands) = value.strip_suffix(['k', 'K']) {
        (thousands, 1e3)
    } else if let Some(millions) = value.strip_suffix(['m', 'M']) {
        (millions, 1e6)
    } else {
        (value, 1.0)
    };
    let tokens = number.parse::<f64>().ok()? * unit;
    (tokens.is_finite() && tokens >= 1.0).then(|| whole_tokens(tokens))
}

/// Reads what `agy` takes: digits with no sign or exponent, and with a fraction only before a unit. Claude Code
/// takes those too.
fn parse_compact_at(value: &str) -> Option<CompactAt> {
    let value = value.trim();
    let number = value.strip_suffix(['k', 'K', 'm', 'M', '%']).unwrap_or(value);
    let parts: Vec<&str> = number.split('.').collect();
    let is_digits = |part: &&str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if parts.len() > if number == value { 1 } else { 2 } || !parts.iter().all(is_digits) {
        return None;
    }
    match value.strip_suffix('%') {
        Some(percent) => percent
            .parse()
            .ok()
            .filter(|p| *p > 0.0 && *p <= 100.0)
            .map(CompactAt::PercentOfWindow),
        None => parse_tokens(value).map(CompactAt::Tokens),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn token_counts_read_as_the_harnesses_read_them() {
        let cases = [
            ("200000", Some(200_000)),
            (" 200k ", Some(200_000)),
            ("0.5M", Some(500_000)),
            ("0", None),
            ("-5k", None),
            ("k", None),
            ("", None),
            ("inf", None),
            ("many", None),
        ];
        for (value, tokens) in cases {
            assert_eq!(parse_tokens(value), tokens, "{value:?}");
            assert_eq!(parse_compact_at(value), tokens.map(CompactAt::Tokens), "{value:?}");
        }
        for only_claude in ["2e5", "+200000", "200000.5", "200000.", ".2m", "200.k"] {
            assert_eq!(parse_tokens(only_claude), Some(200_000), "{only_claude:?}");
            assert_eq!(parse_compact_at(only_claude), None, "{only_claude:?}");
        }
        for ignored in ["120%", "0%", "+10%", "1e1%", "10.%", ".5%"] {
            assert_eq!(parse_compact_at(ignored), None, "{ignored:?}");
        }
        assert_eq!(parse_compact_at("80%"), Some(CompactAt::PercentOfWindow(80.0)));
        assert_eq!(parse_compact_at("12.5%"), Some(CompactAt::PercentOfWindow(12.5)));
    }

    const OPUS: Option<&str> = Some("claude-opus-5-6");
    const WINDOW: Option<u64> = Some(1_000_000);

    fn write(path: PathBuf, content: impl ToString) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content.to_string()).unwrap();
    }

    fn limit(set_in: &str, tokens: u64) -> Option<CompactionLimit> {
        Some(super::set_in(set_in, tokens))
    }

    /// Claude Code's settings files, highest precedence first, holding `contents`.
    fn claude_limits(dir: &TempDir, contents: &[Value]) -> ContextLimits {
        let names = ["first", "second", "third"];
        let claude_settings = names
            .into_iter()
            .zip(contents)
            .map(|(name, content)| {
                let path = dir.path().join(name);
                write(path.clone(), content);
                ConfigFile { name, path }
            })
            .collect();
        ContextLimits {
            claude_settings,
            ..Default::default()
        }
    }

    #[test]
    fn the_highest_claude_settings_file_that_sets_a_window_for_the_model_decides() {
        let all = |window: Value| json!({ "autoCompactWindow": window });
        let one = |model: &str, window: Value| json!({"modelSettings": {model: all(window)}});
        let both = |model: &str| json!({"autoCompactWindow": 500_000, "modelSettings": {model: all(json!(300_000))}});
        let cases = [
            (vec![all(json!(300_000)), all(json!(200_000))], limit("first", 300_000)),
            (vec![json!({}), all(json!(200_000))], limit("second", 200_000)),
            (
                vec![all(json!(300_000)), one("claude-opus-5-6", json!(200_000))],
                limit("first", 300_000),
            ),
            (vec![both("claude-opus-5-6")], limit("first", 300_000)),
            (vec![both("claude-opus-5-6[1m]")], limit("first", 300_000)),
            (vec![both("claude-opus-5-6-20261101")], limit("first", 300_000)),
            (vec![both("claude-sonnet-5-5")], limit("first", 500_000)),
            (vec![one("claude-opus-5-6", json!("auto")), all(json!(200_000))], None),
            // Claude Code skips a size it doesn't accept.
            (vec![all(json!(5)), all(json!(200_000))], limit("second", 200_000)),
        ];
        for (files, expected) in cases {
            let dir = TempDir::new().unwrap();
            let limits = claude_limits(&dir, &files);
            assert_eq!(limits.compaction(Harness::Claude, OPUS, WINDOW), expected, "{files:?}");
        }
    }

    #[test]
    fn a_claude_session_that_does_not_compact_by_itself_has_no_limit() {
        let dir = TempDir::new().unwrap();
        let window = json!({"autoCompactWindow": 200_000});
        let on = claude_limits(&dir, &[window.clone(), json!({"autoCompactEnabled": true})]);
        assert_eq!(on.compaction(Harness::Claude, OPUS, WINDOW), limit("first", 200_000));

        let never = ContextLimits {
            claude_never_compacts: true,
            ..on
        };
        assert_eq!(never.compaction(Harness::Claude, OPUS, WINDOW), None);

        let off = claude_limits(&dir, &[window, json!({"autoCompactEnabled": false})]);
        assert_eq!(off.compaction(Harness::Claude, OPUS, WINDOW), None);
    }

    #[test]
    fn a_window_saved_during_the_session_is_seen_on_the_next_read() {
        let dir = TempDir::new().unwrap();
        let limits = claude_limits(&dir, &[json!({})]);
        assert_eq!(limits.compaction(Harness::Claude, OPUS, WINDOW), None);
        write(dir.path().join("first"), json!({"autoCompactWindow": 200_000}));
        assert_eq!(
            limits.compaction(Harness::Claude, OPUS, WINDOW),
            limit("first", 200_000)
        );
    }

    #[test]
    fn a_worktree_takes_its_local_claude_settings_from_the_main_checkout() {
        let dir = TempDir::new().unwrap();
        let [main, worktree] = ["main", "worktree"].map(|name| dir.path().join(name));
        fs::create_dir_all(main.join(".git/worktrees/wt")).unwrap();
        write(
            worktree.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/wt").display()),
        );
        let project = worktree.join("app");
        let paths: Vec<PathBuf> = claude_settings_files(&dir.path().join("home"), Some(&project))
            .into_iter()
            .skip(1) // The managed file is the machine's.
            .map(|file| file.path)
            .collect();
        let expected = [
            "main/.claude/settings.local.json",
            "worktree/app/.claude/settings.local.json",
            "worktree/app/.claude/settings.json",
            "home/settings.json",
        ];
        assert_eq!(paths, expected.map(|path| dir.path().join(path)));
    }

    #[test]
    fn a_session_in_the_home_directory_has_one_shared_claude_settings_file() {
        let home = TempDir::new().unwrap();
        let config_dir = home.path().join(".claude");
        let files = claude_settings_files(&config_dir, Some(home.path()));
        let names: Vec<_> = files
            .iter()
            .filter(|file| file.path == config_dir.join("settings.json"))
            .map(|file| file.name)
            .collect();
        assert_eq!(names, ["user settings.json"]);
    }

    #[test]
    fn the_closest_trusted_codex_config_decides() {
        let limit_of = |tokens: u64| format!("model_auto_compact_token_limit = {tokens}\n");
        let dir = TempDir::new().unwrap();
        let [home, repo] = [".codex", "repo"].map(|name| dir.path().join(name));
        let cwd = repo.join("app/src");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let limits = ContextLimits {
            codex: CodexConfig {
                home: home.clone(),
                cwd: Some(cwd),
            },
            ..Default::default()
        };
        let found = || limits.compaction(Harness::Codex, None, WINDOW);
        let user = |trust: &str| {
            let project = format!("[projects.{:?}]\ntrust_level = {trust:?}\n", repo.to_str().unwrap());
            // A table that `--profile` no longer reads.
            let old_profile = "[profiles.small]\nmodel_auto_compact_token_limit = 50000\n";
            write(home.join("config.toml"), limit_of(200_000) + &project + old_profile);
        };

        user("trusted");
        assert_eq!(found(), limit("user config.toml", 200_000));
        write(repo.join(".codex/config.toml"), limit_of(300_000));
        assert_eq!(found(), limit("project config.toml", 300_000));
        write(repo.join("app/.codex/config.toml"), limit_of(150_000));
        assert_eq!(found(), limit("project config.toml", 150_000));
        user("untrusted");
        assert_eq!(found(), limit("user config.toml", 200_000));
        write(
            home.join("config.toml"),
            limit_of(200_000) + "model_auto_compact_token_limit_scope = \"body_after_prefix\"\n",
        );
        assert_eq!(found(), None);
    }

    #[test]
    fn a_limit_counts_only_below_the_model_s_window() {
        let limits = ContextLimits {
            claude_unknown_model_window: Some(262_144),
            claude_compact: Some(400_000),
            agy_compact: Some(CompactAt::PercentOfWindow(80.0)),
            ..Default::default()
        };
        let env = |name: &str, tokens| limit(name, tokens);
        let cases = [
            (Harness::Claude, None, Some(262_144), None),
            (
                Harness::Claude,
                WINDOW,
                WINDOW,
                env("CLAUDE_CODE_AUTO_COMPACT_WINDOW", 400_000),
            ),
            (Harness::Codex, Some(475_000), Some(475_000), None),
            (
                Harness::Agy,
                WINDOW,
                WINDOW,
                env("AGY_CLI_AUTO_COMPACT_OVERRIDE", 800_000),
            ),
            (Harness::Agy, None, None, None),
        ];
        for (harness, known, window, expected) in cases {
            assert_eq!(limits.window(harness, known), window, "{harness:?} {known:?}");
            assert_eq!(
                limits.compaction(harness, None, window),
                expected,
                "{harness:?} {known:?}"
            );
        }
    }
}
