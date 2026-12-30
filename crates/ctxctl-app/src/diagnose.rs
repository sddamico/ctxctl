//! What `ctxctl doctor` looks at. It only reads, and it never opens the archive, because opening one
//! repairs the permissions that this checks.

use std::fmt::Display;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ctxctl_domain::Harness;
use serde_json::Value;

use crate::AppConfig;
use crate::plugin_fingerprint::plugin_fingerprint;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Ok,
    Info,
    Warn,
    /// ctxctl or its harness doesn't work, or another user can read the archive.
    Fail,
}

/// One thing that `diagnose` found, good or bad.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finding {
    /// Only its owner can read the archive.
    ArchivePrivate {
        state_dir: PathBuf,
    },
    /// Nothing has been archived yet.
    NoArchive {
        state_dir: PathBuf,
    },
    /// Other users have access to a file or directory of the archive.
    ArchiveExposed {
        path: PathBuf,
        mode: u32,
        private_mode: u32,
    },
    ArchiveUnreadable {
        path: PathBuf,
        reason: String,
    },
    HarnessRuns {
        harness: Harness,
        version: String,
    },
    HarnessNotFound {
        harness: Harness,
    },
    HarnessFailed {
        harness: Harness,
        reason: String,
    },
    /// A file of the harness's that could have changed the other findings.
    ConfigUnreadable {
        path: PathBuf,
        reason: String,
    },
    NoBaseUrl,
    BaseUrl {
        set_in: SetIn,
    },
    ToolSearch {
        value: String,
        set_in: SetIn,
    },
    PluginOn {
        plugin: String,
        path: PathBuf,
    },
    PluginOff {
        plugin: String,
        path: PathBuf,
    },
    /// The harness's settings turn the plugin on, but it has no record of installing it.
    PluginNotInstalled {
        plugin: String,
        path: PathBuf,
    },
    NoPlugin {
        harness: Harness,
    },
    /// Codex's config has ctxctl's MCP server without the plugin that brings the hooks.
    OnlyCodexServer {
        path: PathBuf,
    },
    /// The user trusted every hook of the plugin as it is installed now.
    CodexHooksTrusted,
    /// The user trusted every hook of the plugin. Whether it changed since can't be told.
    CodexHooksUnverified,
    /// The plugin changed since the user trusted its hooks, so Codex doesn't run them.
    CodexHooksChanged,
    /// Codex doesn't run a hook that the user hasn't trusted or has turned off.
    CodexHooksNotRun {
        events: Vec<&'static str>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetIn {
    Environment,
    File(PathBuf),
}

impl Finding {
    pub fn severity(&self) -> Severity {
        match self {
            Self::ArchivePrivate { .. }
            | Self::HarnessRuns { .. }
            | Self::NoBaseUrl
            | Self::PluginOn { .. }
            | Self::CodexHooksTrusted => Severity::Ok,
            Self::NoArchive { .. }
            | Self::ToolSearch { .. }
            | Self::OnlyCodexServer { .. }
            | Self::CodexHooksUnverified => Severity::Info,
            Self::ConfigUnreadable { .. }
            | Self::BaseUrl { .. }
            | Self::PluginOff { .. }
            | Self::PluginNotInstalled { .. }
            | Self::NoPlugin { .. }
            | Self::CodexHooksChanged
            | Self::CodexHooksNotRun { .. } => Severity::Warn,
            Self::ArchiveExposed { .. }
            | Self::ArchiveUnreadable { .. }
            | Self::HarnessNotFound { .. }
            | Self::HarnessFailed { .. } => Severity::Fail,
        }
    }
}

/// Checks the archive's permissions, the harness, and how ctxctl is set up in it.
pub fn diagnose(config: &AppConfig, harness: Harness) -> Vec<Finding> {
    let mut findings = archive(&config.state_dir);
    findings.push(harness_runs(harness));
    findings.extend(match harness {
        Harness::Claude => claude(config),
        Harness::Codex => codex(config),
        Harness::Agy => agy(config),
    });
    findings
}

fn archive(state_dir: &Path) -> Vec<Finding> {
    let state_dir = state_dir.to_path_buf();
    if matches!(state_dir.try_exists(), Ok(false)) {
        return vec![Finding::NoArchive { state_dir }];
    }
    let sessions = state_dir.join("sessions");
    // SQLite keeps recent writes in files beside the database.
    let registry = ["registry.db", "registry.db-wal", "registry.db-shm"].map(|name| state_dir.join(name));
    let session_files = fs::read_dir(&sessions).into_iter().flatten().flatten();
    let dirs = [state_dir.clone(), sessions].map(|dir| (dir, 0o700));
    let files = registry.into_iter().chain(session_files.map(|entry| entry.path()));

    let problems: Vec<Finding> = dirs
        .into_iter()
        .chain(files.map(|file| (file, 0o600)))
        .filter_map(|(path, private_mode)| archive_problem(path, private_mode))
        .collect();
    if problems.is_empty() {
        vec![Finding::ArchivePrivate { state_dir }]
    } else {
        problems
    }
}

fn archive_problem(path: PathBuf, private_mode: u32) -> Option<Finding> {
    match File::open(&path).and_then(|file| mode(&file)) {
        Ok(mode) if mode & 0o077 == 0 => None,
        Ok(mode) => Some(Finding::ArchiveExposed {
            path,
            mode,
            private_mode,
        }),
        // SQLite removes its extra files when the last connection closes.
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => Some(Finding::ArchiveUnreadable {
            path,
            reason: e.to_string(),
        }),
    }
}

#[cfg(unix)]
fn mode(file: &File) -> io::Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(file.metadata()?.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn mode(_: &File) -> io::Result<u32> {
    Err(io::ErrorKind::Unsupported.into())
}

fn harness_runs(harness: Harness) -> Finding {
    let run = Command::new(harness.as_str())
        .arg("--version")
        .stdin(Stdio::null())
        .output();
    match run {
        Ok(out) if out.status.success() => Finding::HarnessRuns {
            harness,
            version: String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or_default()
                .into(),
        },
        Ok(out) => Finding::HarnessFailed {
            harness,
            reason: out.status.to_string(),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Finding::HarnessNotFound { harness },
        Err(e) => Finding::HarnessFailed {
            harness,
            reason: e.to_string(),
        },
    }
}

fn claude(config: &AppConfig) -> Vec<Finding> {
    let mut settings = Vec::new();
    let mut findings = Vec::new();
    for file in &config.context_limits.claude_settings {
        match read_json(&file.path) {
            Ok(content) => settings.extend(content.map(|content| (&file.path, content))),
            Err(unreadable) => findings.push(unreadable),
        }
    }
    let read_all = findings.is_empty();
    let variable = |name: &str| {
        settings.iter().find_map(|(path, settings)| {
            let value = settings.get("env")?.get(name)?;
            let value = value.as_str().map_or_else(|| value.to_string(), str::to_string);
            Some((value, SetIn::File(path.to_path_buf()))).filter(|(value, _)| !value.is_empty())
        })
    };

    let base_url = variable("ANTHROPIC_BASE_URL").map(|(_, set_in)| set_in);
    match base_url.or(config.anthropic_base_url.then_some(SetIn::Environment)) {
        Some(set_in) => findings.push(Finding::BaseUrl { set_in }),
        None if read_all => findings.push(Finding::NoBaseUrl),
        None => {}
    }
    let from_env = config.enable_tool_search.clone();
    let tool_search = variable("ENABLE_TOOL_SEARCH").or(from_env.map(|value| (value, SetIn::Environment)));
    findings.extend(tool_search.map(|(value, set_in)| Finding::ToolSearch { value, set_in }));

    let plugin = settings.iter().find_map(|(path, settings)| {
        let mut plugins = settings.get("enabledPlugins")?.as_object()?.iter();
        let (plugin, on) = plugins.find(|(plugin, _)| is_ctxctl(plugin))?;
        Some((plugin.clone(), path.to_path_buf(), on.as_bool() != Some(false)))
    });
    match plugin {
        Some((plugin, path, false)) => findings.push(Finding::PluginOff { plugin, path }),
        Some((plugin, path, true)) => {
            let record = read_json(&config.claude_config_dir.join("plugins/installed_plugins.json"));
            findings.push(match record {
                Ok(Some(record)) if record.get("plugins").is_some_and(|all| all.get(&plugin).is_some()) => {
                    Finding::PluginOn { plugin, path }
                }
                Ok(_) => Finding::PluginNotInstalled { plugin, path },
                Err(unreadable) => unreadable,
            });
        }
        None if read_all => findings.push(Finding::NoPlugin {
            harness: Harness::Claude,
        }),
        None => {}
    }
    findings
}

/// The hooks that the plugin gives Codex, as Codex names them in its config.
const CODEX_HOOKS: [&str; 2] = ["session_start", "user_prompt_submit"];

fn codex(config: &AppConfig) -> Vec<Finding> {
    let path = config.codex_home.join("config.toml");
    let parse = |content: &str| {
        let table = content.parse::<toml::Table>();
        // The whole error quotes the line, which can hold a credential.
        table.map_err(|e| e.message().to_string())
    };
    let settings = match read_config(&path, parse) {
        Ok(settings) => settings.unwrap_or_default(),
        Err(unreadable) => return vec![unreadable],
    };
    let table = |name: &str| settings.get(name).and_then(toml::Value::as_table);
    let is_on = |entry: &toml::Value| entry.get("enabled").and_then(toml::Value::as_bool) != Some(false);

    let Some((plugin, entry)) = table("plugins").and_then(|all| all.iter().find(|(plugin, _)| is_ctxctl(plugin)))
    else {
        let has_server = table("mcp_servers").is_some_and(|servers| servers.contains_key("ctxctl"));
        return vec![if has_server {
            Finding::OnlyCodexServer { path }
        } else {
            Finding::NoPlugin {
                harness: Harness::Codex,
            }
        }];
    };
    let plugin = plugin.clone();
    if !is_on(entry) {
        return vec![Finding::PluginOff { plugin, path }];
    }
    let hooks = table("hooks").and_then(|hooks| hooks.get("state"));
    let hook = |event: &str| {
        #[expect(clippy::disallowed_macros, reason = "it is a key in Codex's config")]
        let key = format!("{plugin}:codex/hooks.json:{event}:0:0");
        hooks.and_then(|hooks| hooks.get(key))
    };
    let runs = |event: &str| hook(event).is_some_and(|hook| hook.get("trusted_hash").is_some() && is_on(hook));
    let events: Vec<_> = CODEX_HOOKS.into_iter().filter(|event| !runs(event)).collect();
    // An older Codex stored no hash of the plugin.
    let trusted: Option<Vec<_>> = CODEX_HOOKS
        .into_iter()
        .map(|event| hook(event)?.get("trusted_content_hash")?.as_str())
        .collect();
    let hooks = if !events.is_empty() {
        Finding::CodexHooksNotRun { events }
    } else if let (Some(trusted), Some(installed)) = (trusted, installed_codex_plugin(&config.codex_home, &plugin)) {
        if trusted.iter().all(|hash| *hash == installed) {
            Finding::CodexHooksTrusted
        } else {
            Finding::CodexHooksChanged
        }
    } else {
        Finding::CodexHooksUnverified
    };
    vec![Finding::PluginOn { plugin, path }, hooks]
}

/// The fingerprint of the installed plugin, unless Codex could be using one of several versions.
fn installed_codex_plugin(codex_home: &Path, plugin: &str) -> Option<String> {
    let (name, marketplace) = plugin.split_once('@')?;
    let versions = codex_home.join("plugins/cache").join(marketplace).join(name);
    let mut versions = fs::read_dir(versions).ok()?;
    let version = versions.next()?.ok()?;
    if versions.next().is_some() {
        return None;
    }
    plugin_fingerprint(&version.path()).ok()
}

fn agy(config: &AppConfig) -> Vec<Finding> {
    let dir = config.agy_config_dir.join("plugins/ctxctl");
    let settings_path = config.agy_config_dir.join("config.json");
    let manifests = ["mcp_config.json", "hooks.json"].map(|name| read_json(&dir.join(name)));
    let settings = read_json(&settings_path);

    let is_off = |settings: &Value| settings.pointer("/plugins/ctxctl/enabled").and_then(Value::as_bool) == Some(false);
    let plugin = "ctxctl".to_string();
    let state = if manifests.iter().any(|manifest| matches!(manifest, Ok(None))) {
        Some(Finding::NoPlugin { harness: Harness::Agy })
    } else if matches!(&settings, Ok(Some(settings)) if is_off(settings)) {
        Some(Finding::PluginOff {
            plugin,
            path: settings_path,
        })
    } else if manifests.iter().chain([&settings]).all(Result::is_ok) {
        Some(Finding::PluginOn { plugin, path: dir })
    } else {
        None
    };
    let unreadable = manifests.into_iter().chain([settings]).filter_map(Result::err);
    unreadable.chain(state).collect()
}

/// Whether this is ctxctl's `<plugin>@<marketplace>`, whatever its marketplace is called.
fn is_ctxctl(plugin: &str) -> bool {
    plugin.starts_with("ctxctl@")
}

fn read_json(path: &Path) -> Result<Option<Value>, Finding> {
    read_config(path, |content| serde_json::from_str(content))
}

/// A harness's file, or `None` if there isn't one, which is how its defaults look.
fn read_config<T, E: Display>(path: &Path, parse: impl Fn(&str) -> Result<T, E>) -> Result<Option<T>, Finding> {
    let parsed = match fs::read_to_string(path) {
        Ok(content) => parse(&content).map(Some).map_err(|e| e.to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    };
    parsed.map_err(|reason| Finding::ConfigUnreadable {
        path: path.into(),
        reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ConfigFile;
    use serde_json::json;
    use tempfile::TempDir;

    fn write(path: &Path, content: impl ToString) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content.to_string()).unwrap();
    }

    /// The only finding, which must be a file that could not be read.
    fn unreadable(findings: &[Finding]) -> Option<&Path> {
        match findings {
            [Finding::ConfigUnreadable { path, .. }] => Some(path),
            [..] => None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn whatever_others_can_open_in_a_real_archive_is_reported() {
        use std::os::unix::fs::PermissionsExt;

        use crate::tests::{claude_session, make_app};

        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        assert_eq!(
            archive(&state_dir),
            [Finding::NoArchive {
                state_dir: state_dir.clone()
            }]
        );

        let app = make_app(&tmp, 1_700_000_000);
        let transcript = tmp.path().join("s1.jsonl");
        write(&transcript, "");
        let failed = app.before_compaction(claude_session("s1", &transcript), None);
        assert!(failed.is_empty(), "{failed:?}");
        // An eval keeps its corpus here too, and that isn't the archive.
        write(&state_dir.join("eval-corpus/manifest.json"), "{}");
        assert_eq!(
            archive(&state_dir),
            [Finding::ArchivePrivate {
                state_dir: state_dir.clone()
            }]
        );

        let sessions = state_dir.join("sessions");
        let session = fs::read_dir(&sessions).unwrap().next().unwrap().unwrap().path();
        for (path, private_mode, mode) in [
            (state_dir.clone(), 0o700, 0o750),
            (sessions, 0o700, 0o701),
            (state_dir.join("registry.db"), 0o600, 0o644),
            (session, 0o600, 0o620),
        ] {
            let set = |mode| fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            set(mode);
            let found = archive(&state_dir);
            set(private_mode);
            assert_eq!(
                found,
                [Finding::ArchiveExposed {
                    path,
                    mode,
                    private_mode
                }]
            );
        }
    }

    #[test]
    fn a_claude_plugin_is_on_only_if_the_deciding_file_turns_it_on_and_it_is_installed() {
        let tmp = TempDir::new().unwrap();
        let mut config = AppConfig::rooted_at(tmp.path());
        let [project, user] = ["project.json", "user.json"].map(|name| tmp.path().join(name));
        config.context_limits.claude_settings = [&project, &user]
            .map(|path| ConfigFile {
                name: "settings.json",
                path: path.clone(),
            })
            .into();
        let plugin = "ctxctl@ctxctl".to_string();
        let turned = |on: bool| json!({"enabledPlugins": {"other@ctxctl": true, "ctxctl@ctxctl": on}});
        let missing = Finding::NoPlugin {
            harness: Harness::Claude,
        };

        assert_eq!(claude(&config), [Finding::NoBaseUrl, missing.clone()]);
        write(&user, json!({"enabledPlugins": {"other@ctxctl": true}}));
        assert_eq!(claude(&config), [Finding::NoBaseUrl, missing]);

        write(&user, turned(true));
        let not_installed = Finding::PluginNotInstalled {
            plugin: plugin.clone(),
            path: user.clone(),
        };
        assert_eq!(claude(&config), [Finding::NoBaseUrl, not_installed]);

        let record = config.claude_config_dir.join("plugins/installed_plugins.json");
        write(&record, json!({"version": 2, "plugins": {"ctxctl@ctxctl": []}}));
        let on = Finding::PluginOn {
            plugin: plugin.clone(),
            path: user.clone(),
        };
        assert_eq!(claude(&config), [Finding::NoBaseUrl, on]);

        write(&project, turned(false));
        let off = Finding::PluginOff {
            plugin,
            path: project.clone(),
        };
        assert_eq!(claude(&config), [Finding::NoBaseUrl, off]);
    }

    #[test]
    fn a_claude_settings_file_that_cannot_be_read_rules_nothing_out() {
        let tmp = TempDir::new().unwrap();
        let mut config = AppConfig::rooted_at(tmp.path());
        let path = tmp.path().join("settings.json");
        config.context_limits.claude_settings = vec![ConfigFile {
            name: "settings.json",
            path: path.clone(),
        }];
        write(&path, "{");
        let findings = claude(&config);
        assert_eq!(unreadable(&findings), Some(path.as_path()));
    }

    #[test]
    fn a_base_url_is_reported_where_it_is_set_and_without_its_value() {
        let tmp = TempDir::new().unwrap();
        let mut config = AppConfig::rooted_at(tmp.path());
        let path = tmp.path().join("settings.json");
        config.context_limits.claude_settings = vec![ConfigFile {
            name: "settings.json",
            path: path.clone(),
        }];
        config.anthropic_base_url = true;
        let set_in = |set_in| Finding::BaseUrl { set_in };
        assert!(claude(&config).contains(&set_in(SetIn::Environment)));
        write(
            &path,
            json!({"env": {"ANTHROPIC_BASE_URL": "https://user:pass@gateway"}}),
        );
        let findings = claude(&config);
        assert!(findings.contains(&set_in(SetIn::File(path))));
        assert!(!format!("{findings:?}").contains("gateway"));
    }

    #[test]
    fn codex_has_the_plugin_only_where_its_config_says_so() {
        let tmp = TempDir::new().unwrap();
        let config = AppConfig::rooted_at(tmp.path());
        let path = config.codex_home.join("config.toml");
        let plugin = || "ctxctl@ctxctl".to_string();
        let on = || Finding::PluginOn {
            plugin: plugin(),
            path: path.clone(),
        };
        let missing = || Finding::NoPlugin {
            harness: Harness::Codex,
        };
        let trusted = |event: &str| {
            format!("[hooks.state.\"ctxctl@ctxctl:codex/hooks.json:{event}:0:0\"]\ntrusted_hash = \"sha256:0\"\n")
        };
        let enabled = "[plugins.\"ctxctl@ctxctl\"]\nenabled = true\n";
        let [start, prompt] = CODEX_HOOKS;
        for (content, expected) in [
            (String::new(), vec![missing()]),
            // A project and a comment that only mention them.
            (
                "[projects.\"/work/ctxctl\"]\ntrust_level = \"trusted\" # its hooks\n".into(),
                vec![missing()],
            ),
            (
                "[mcp_servers.ctxctl]\ncommand = \"ctxctl\"\n".into(),
                vec![Finding::OnlyCodexServer { path: path.clone() }],
            ),
            (
                enabled.replace("true", "false"),
                vec![Finding::PluginOff {
                    plugin: plugin(),
                    path: path.clone(),
                }],
            ),
            (
                enabled.to_string() + &trusted(start),
                vec![on(), Finding::CodexHooksNotRun { events: vec![prompt] }],
            ),
            (
                enabled.to_string() + &trusted(start) + "enabled = false\n" + &trusted(prompt),
                vec![on(), Finding::CodexHooksNotRun { events: vec![start] }],
            ),
            (
                enabled.to_string() + &trusted(start) + &trusted(prompt),
                vec![on(), Finding::CodexHooksUnverified],
            ),
        ] {
            write(&path, &content);
            assert_eq!(codex(&config), expected, "{content}");
        }

        write(&path, "api_key = \"hunter2\" oops");
        let findings = codex(&config);
        assert_eq!(unreadable(&findings), Some(path.as_path()));
        assert!(!format!("{findings:?}").contains("hunter2"));
    }

    /// What Codex 0.179.0 gave for the files of `PLUGIN` in `hooks/list`.
    const TRUSTED: &str = "sha256:569c603ef63b69f12678a6ddc303906dc722853699d9178e672c6cca3376f20e";

    #[test]
    fn codex_stops_trusting_the_hooks_when_a_file_of_the_plugin_changes() {
        let tmp = TempDir::new().unwrap();
        let config = AppConfig::rooted_at(tmp.path());
        let hooks = CODEX_HOOKS.map(|event| {
            format!(
                "[hooks.state.\"ctxctl@ctxctl:codex/hooks.json:{event}:0:0\"]\ntrusted_hash = \"sha256:0\"\n\
                 trusted_content_hash = \"{TRUSTED}\"\n"
            )
        });
        let settings = "[plugins.\"ctxctl@ctxctl\"]\n".to_string() + &hooks.concat();
        write(&config.codex_home.join("config.toml"), &settings);
        let versions = config.codex_home.join("plugins/cache/ctxctl/ctxctl");
        let found = || codex(&config).pop().unwrap();
        assert_eq!(found(), Finding::CodexHooksUnverified);

        let plugin = versions.join("1.0.0");
        for (name, content) in PLUGIN {
            write(&plugin.join(name), content);
        }
        assert_eq!(found(), Finding::CodexHooksTrusted);
        write(&plugin.join("skills/__pycache__/a"), "Codex leaves this out");
        assert_eq!(found(), Finding::CodexHooksTrusted);
        write(&plugin.join("skills/b.md"), "changed");
        assert_eq!(found(), Finding::CodexHooksChanged);
        write(&versions.join("1.0.1/a"), "");
        assert_eq!(found(), Finding::CodexHooksUnverified);
    }

    /// Its names tell the order of whole paths from that of a directory's entries.
    const PLUGIN: [(&str, &str); 5] = [
        (
            ".codex-plugin/plugin.json",
            "{\"name\":\"ctxctl\",\"version\":\"1.0.0\",\"hooks\":\"./codex/hooks.json\"}",
        ),
        (
            "codex/hooks.json",
            "{\"hooks\":{\"SessionStart\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"true\"}]}]}}",
        ),
        ("skills/b.md", "b"),
        ("skills-more", "é"),
        ("skills.md", ""),
    ];

    #[test]
    fn the_hooks_that_codex_must_trust_are_the_plugin_s() {
        let plugin: Value = serde_json::from_str(include_str!("../../../plugin/codex/hooks.json")).unwrap();
        let hooks = plugin["hooks"].as_object().unwrap();
        for groups in hooks.values() {
            let [group] = groups.as_array().unwrap().as_slice() else {
                panic!("one group for each event: {groups}")
            };
            assert_eq!(group["hooks"].as_array().unwrap().len(), 1, "{group}");
        }
        let events: Vec<String> = hooks.keys().map(|event| event.to_lowercase()).collect();
        assert_eq!(events, CODEX_HOOKS.map(|event| event.replace('_', "")));
    }

    #[test]
    fn an_agy_plugin_is_on_with_both_manifests_unless_agy_turned_it_off() {
        let tmp = TempDir::new().unwrap();
        let config = AppConfig::rooted_at(tmp.path());
        let dir = config.agy_config_dir.join("plugins/ctxctl");
        let settings = config.agy_config_dir.join("config.json");
        let plugin = || "ctxctl".to_string();
        let on = || Finding::PluginOn {
            plugin: plugin(),
            path: dir.clone(),
        };

        write(&dir.join("mcp_config.json"), "{}");
        assert_eq!(agy(&config), [Finding::NoPlugin { harness: Harness::Agy }]);
        write(&dir.join("hooks.json"), "{}");
        assert_eq!(agy(&config), [on()]);

        write(&settings, json!({"plugins": {"ctxctl": {"enabled": false}}}));
        let off = Finding::PluginOff {
            plugin: plugin(),
            path: settings.clone(),
        };
        assert_eq!(agy(&config), [off]);
        write(&settings, "{");
        let findings = agy(&config);
        assert_eq!(unreadable(&findings), Some(settings.as_path()));
    }
}
