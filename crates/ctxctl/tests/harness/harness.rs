//! What a test needs to know about a harness, and the throwaway machine it runs on.

use std::io::{Read, Seek};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use serde_json::{Deserializer, Value};
use tempfile::TempDir;

use crate::model::{Call, Model, Reply, Request};

const RUN_LIMIT: Duration = Duration::from_secs(60);

pub trait Harness: Sync {
    /// Executable name on `PATH`.
    fn bin(&self) -> &'static str;
    /// Points the harness at the model and installs the plugin the way a user would.
    fn install(&self, machine: &Machine, model_url: &str);
    /// Records the plugin in the harness's settings, where `install` loads it for each run instead.
    fn install_in_settings(&self, _machine: &Machine) {}
    fn prompt(&self, machine: &Machine, model_url: &str, resume: Option<&str>, prompt: &str) -> Command;
    /// Reads the session ID from the output of a run.
    fn session_id(&self, stdout: &str) -> Option<String>;
    /// Whether a request is a turn of the conversation, as opposed to a token count or a title.
    fn is_model_turn(&self, request: &Request) -> bool;
    fn side_response(&self, request: &Request) -> Value;
    /// Encodes a reply as the vendor's streaming response.
    fn encode(&self, turn: usize, reply: &Reply) -> String;
    /// Text of every tool result in a request, oldest first.
    fn tool_results(&self, request: &Request) -> Vec<String>;
    /// How to compact a conversation without a terminal.
    fn compaction(&self) -> Compaction;
}

/// A harness whose compaction limit can be set in files.
pub trait LimitFiles: Harness {
    /// Sets the user's compaction limit, and another for the project that overrides it.
    /// Returns what the meter calls the project's.
    fn limit_context(&self, machine: &Machine, user: u64, project: u64) -> &'static str;
}

/// A harness that can run a subagent while the conversation waits for it, so the script's order holds.
pub trait Subagents: Harness {
    fn subagent(&self, prompt: &str) -> Call;
}

/// A harness that tells its hooks the window of the model in use.
pub trait ReportedWindows: Harness {
    /// The model that the conversation goes on with.
    fn switch_model(&self, machine: &Machine, model: &str);
    /// Runs a subagent on a model of its own.
    fn subagent_on(&self, machine: &Machine, model: &str, prompt: &str) -> Call;
}

pub enum Compaction {
    /// A slash command, sent as a prompt of its own.
    Command(&'static str),
    /// The next prompt compacts first once the last reply reported this many tokens.
    OverLimit(u64),
}

/// An empty home and project, with the `ctxctl` under test as the only one on `PATH`.
pub struct Machine {
    root: TempDir,
    bin: PathBuf,
}

impl Machine {
    fn new(bin: &str) -> Self {
        // Codex refuses to install its helpers under the system temp directory.
        let root = tempfile::Builder::new()
            .prefix("harness-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .unwrap();
        for dir in ["home", "work", "bin"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        // Codex also reads the instructions of every directory above, up to the root of the checkout.
        let made = Command::new("git")
            .args(["init", "--quiet"])
            .arg(root.path().join("work"))
            .status();
        assert!(made.unwrap().success());
        std::os::unix::fs::symlink(crate::binary::ctxctl(), root.path().join("bin/ctxctl")).unwrap();
        Self { root, bin: find(bin) }
    }

    pub fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    pub fn project(&self) -> PathBuf {
        self.root.path().join("work")
    }

    /// Absolute path of a project file.
    pub fn file(&self, name: &str) -> String {
        self.project().join(name).to_string_lossy().into_owned()
    }

    pub fn write_home(&self, name: &str, content: &str) {
        write(&self.home().join(name), content);
    }

    pub fn write_project(&self, name: &str, content: &str) {
        write(&self.project().join(name), content);
    }

    /// Puts a shell script in the place of `ctxctl`.
    pub fn replace_ctxctl(&self, script: &str) {
        let path = self.root.path().join("bin/ctxctl");
        fs::remove_file(&path).unwrap();
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The harness with none of the developer's environment, credentials or settings.
    pub fn command(&self) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.env_clear()
            .env("HOME", self.home())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.path().join("bin").display()),
            )
            .env("TERM", "dumb")
            .current_dir(self.project())
            .stdin(Stdio::null());
        cmd
    }
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

pub fn plugin_repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// Runs a command to completion, failing the test if it exits non-zero or hangs.
pub fn run(mut cmd: Command) -> String {
    // Files, not pipes: a harness can print more than a pipe holds before it exits.
    let [mut stdout, mut stderr] = [(); 2].map(|()| tempfile::tempfile().unwrap());
    cmd.stdout(stdout.try_clone().unwrap())
        .stderr(stderr.try_clone().unwrap());
    let mut child = cmd.spawn().unwrap();
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if started.elapsed() > RUN_LIMIT {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let [stdout, stderr] = [&mut stdout, &mut stderr].map(|file| {
        let mut bytes = Vec::new();
        file.rewind().unwrap();
        file.read_to_end(&mut bytes).unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    });
    match status {
        Some(status) if status.success() => stdout,
        Some(status) => panic!("{status}: {cmd:?}\n{stdout}\n{stderr}"),
        None => panic!("still running after {RUN_LIMIT:?}: {cmd:?}\n{stdout}\n{stderr}"),
    }
}

/// A conversation with a real harness whose model is scripted.
pub struct Session {
    harness: &'static dyn Harness,
    pub machine: Machine,
    model: Model,
    id: Option<String>,
}

impl Session {
    pub fn new(harness: &'static dyn Harness) -> Self {
        let machine = Machine::new(harness.bin());
        let model = Model::start(harness);
        harness.install(&machine, &model.url());
        Self {
            harness,
            machine,
            model,
            id: None,
        }
    }

    /// Sends a prompt in this conversation and returns the requests the model received for it.
    pub fn prompt(&mut self, prompt: &str, replies: impl IntoIterator<Item = Reply>) -> Vec<Request> {
        let before = self.model.requests().len();
        self.model.queue(replies);
        let cmd = self
            .harness
            .prompt(&self.machine, &self.model.url(), self.id.as_deref(), prompt);
        let stdout = run(cmd);
        if self.id.is_none() {
            self.id = Some(
                self.harness
                    .session_id(&stdout)
                    .unwrap_or_else(|| panic!("no session ID in: {stdout}")),
            );
        }
        self.model.assert_script_finished();
        self.model.requests().split_off(before)
    }

    /// Context size for the last reply before compacting: over the limit only where that's the trigger.
    pub fn compaction_tokens(&self) -> u64 {
        match self.harness.compaction() {
            Compaction::Command(_) => 1_000,
            Compaction::OverLimit(tokens) => tokens,
        }
    }

    /// Compacts the conversation, then sends a prompt and returns the requests made for it.
    pub fn compact(&mut self, prompt: &str) -> Vec<Request> {
        let summary = Reply::text("<summary>Modules were written.</summary>");
        match self.harness.compaction() {
            Compaction::Command(command) => {
                self.prompt(command, [summary]);
                self.prompt(prompt, [Reply::text("ready")])
            }
            Compaction::OverLimit(_) => self.prompt(prompt, [summary, Reply::text("ready")]),
        }
    }

    /// The JSON that the model got back from its latest ctxctl call.
    pub fn ctxctl_result(&self, requests: &[Request]) -> Value {
        let results = self.harness.tool_results(requests.last().expect("a model request"));
        let last = results.last().expect("a tool result");
        last.find('{')
            .and_then(|at| Deserializer::from_str(&last[at..]).into_iter().next())
            .and_then(Result::ok)
            .unwrap_or_else(|| panic!("ctxctl returned no JSON: {last}"))
    }
}

fn find(name: &str) -> PathBuf {
    let path = env::var_os("PATH").unwrap_or_default();
    let found = env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("`{name}` is not installed"))
        .canonicalize()
        .unwrap();
    // A mise shim needs the developer's home to resolve, which the test hides.
    if found.file_name().is_some_and(|f| f == "mise") {
        let out = Command::new(found).args(["which", name]).output().unwrap();
        return PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());
    }
    found
}
