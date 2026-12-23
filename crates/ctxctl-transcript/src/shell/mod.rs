//! Finds the files a shell command writes, from its text alone.
//!
//! A file wrongly listed as changed is worse than a missed one. Whatever the text doesn't settle is
//! left out: a target with an unknown variable or a glob, a write in a branch that may not run, or a
//! command this parser can't follow to its end.
//!
//! The parser is our own because transcripts hold any text at all, and the maintained ones can't be
//! trusted with that: `brush-parser` takes exponential time on `((((`, and the C scanner in
//! `tree-sitter-bash` crashes the process on some malformed input.

mod writers;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use ctxctl_domain::{EffectStatus, REDACTED_MARKER, Redactor, ToolEffect};

use crate::python::{self, MAX_PATH_BYTES};
use writers::written_by;

/// Longer commands are left out, so that one row can only cost so much time.
const MAX_COMMAND_BYTES: usize = 128 * 1024;

/// Blocks and substitutions to follow inside each other before giving up, so that the stack can't
/// overflow.
const MAX_DEPTH: usize = 64;

/// Variables to keep the value of, because each subshell copies them.
const MAX_VARIABLES: usize = 256;

/// A command always contains one of these if it writes in a way this module reads.
const WRITE_HINTS: &[&str] = &[">", "tee", "sed", "perl", "cp", "mv", "python"];

/// Words that end a block when they stand where a command would.
const CLOSING_WORDS: &[&str] = &["then", "elif", "else", "fi", "do", "done", "esac", "}"];

const HOME: &str = "HOME";

/// The command itself, then an `Edit` for each file it writes. `>` replaces a file as readily as it
/// makes one, so a command never claims a `Create`.
pub(crate) fn command_effects(command: &str, cwd: Option<&Path>, status: EffectStatus) -> Vec<ToolEffect> {
    let exec = ToolEffect::Exec {
        summary: command.to_string(),
        status,
    };
    let edits = written_files(command, cwd)
        .into_iter()
        .map(|path| ToolEffect::Edit { path, status });
    std::iter::once(exec).chain(edits).collect()
}

fn written_files(command: &str, cwd: Option<&Path>) -> BTreeSet<String> {
    if command.len() > MAX_COMMAND_BYTES || !WRITE_HINTS.iter().any(|hint| command.contains(hint)) {
        return BTreeSet::new();
    }
    // Following a variable can take a secret away from the name that gives it away, so hide it first.
    let command = Redactor.redact(command).into_inner();
    let mut shell = Shell::new(&command, cwd);
    match shell.block() {
        Some("") if shell.heredocs.is_empty() => shell.written,
        _ => BTreeSet::new(),
    }
}

/// Resolves a path the way the kernel would, except that it can't follow symlinks.
fn absolute(path: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if path.is_empty() || path.starts_with('~') || path.contains(char::is_control) {
        return None;
    }
    let mut resolved = PathBuf::new();
    for part in cwd.unwrap_or(Path::new("")).join(path).components() {
        match part {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            Component::RootDir | Component::Normal(_) | Component::Prefix(_) => resolved.push(part),
        }
    }
    (resolved.has_root() && resolved.as_os_str().len() <= MAX_PATH_BYTES).then_some(resolved)
}

/// The home directory that `cwd` is in, going by where Linux and macOS put them.
fn home_around(cwd: &Path) -> Option<String> {
    let mut parts = cwd.to_str()?.strip_prefix('/')?.split('/');
    match (parts.next()?, parts.next()) {
        ("root", _) => Some("/root".to_string()),
        (homes @ ("home" | "Users"), Some(user)) => Some(format!("/{homes}/{user}")),
        _ => None,
    }
}

/// What the shell knows at one point of the command. A subshell works on its own copy.
#[derive(Clone)]
struct Scope {
    cwd: Option<PathBuf>,
    vars: Rc<BTreeMap<String, String>>,
}

/// What a word stands for once the shell expands it, as far as the text tells.
enum Value {
    Known(String),
    /// One argument whose value isn't known, such as `"$file"`.
    Opaque,
    /// Any number of arguments, such as `$files` or `*.rs`.
    Several,
}

struct Word {
    value: Value,
    /// The word without its quotes, and with its expansions as they were written.
    text: String,
    has_expansion: bool,
}

struct Heredoc {
    delimiter: String,
    strips_tabs: bool,
    expands: bool,
    /// What the shell knew when it started the Python that runs this, if it does.
    python: Option<Scope>,
}

/// How the commands before this one in `a && b || c` bear on whether it runs.
#[derive(Default)]
struct Chain {
    after_check: bool,
    after_or: bool,
}

/// What the rest of the line needs to know about a command that was read.
#[derive(Clone, Copy, Default)]
struct Outcome {
    /// Failing is an answer here rather than an error, as with `[ -f x ] && ...`.
    is_check: bool,
    /// Errors go along with the output, as people send them to keep a log.
    prints_errors: bool,
}

/// Reads a command from start to end, and follows what running it would do. Every method that returns
/// an `Option` gives `None` when the text isn't a command it understands.
struct Shell<'a> {
    source: &'a str,
    at: usize,
    depth: usize,
    scope: Scope,
    /// Enclosing code whose writes don't count: it may not run, or it keeps a log. Logs would crowd
    /// the files a session worked on out of the trail.
    ignored: usize,
    /// Enclosing loops. A value assigned there can differ on each pass.
    loops: usize,
    /// Heredocs whose text starts on the next line.
    heredocs: Vec<Heredoc>,
    written: BTreeSet<String>,
}

impl<'a> Shell<'a> {
    fn new(source: &'a str, cwd: Option<&Path>) -> Self {
        let cwd = cwd.filter(|dir| dir.is_absolute());
        let home = cwd.and_then(home_around);
        Self {
            source,
            at: 0,
            depth: 0,
            scope: Scope {
                cwd: cwd.map(Path::to_path_buf),
                vars: Rc::new(home.map(|home| (HOME.to_string(), home)).into_iter().collect()),
            },
            ignored: 0,
            loops: 0,
            heredocs: Vec::new(),
            written: BTreeSet::new(),
        }
    }

    fn rest(&self) -> &'a str {
        self.source.get(self.at..).unwrap_or_default()
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at = self.at.saturating_add(c.len_utf8());
        Some(c)
    }

    fn eat(&mut self, text: &str) -> bool {
        let found = self.rest().starts_with(text);
        if found {
            self.at = self.at.saturating_add(text.len());
        }
        found
    }

    fn eat_while(&mut self, matches: impl Fn(char) -> bool) -> &'a str {
        let rest = self.rest();
        let (text, _) = rest.split_at(rest.find(|c| !matches(c)).unwrap_or(rest.len()));
        self.at = self.at.saturating_add(text.len());
        text
    }

    /// The plain word that comes next, if any: no quotes, no expansions.
    fn plain_word(&self) -> &'a str {
        let rest = self.rest();
        let end = rest.find(|c| ends_word(c) || matches!(c, '"' | '\'' | '\\' | '$' | '`'));
        let (word, after) = rest.split_at(end.unwrap_or(rest.len()));
        if after.starts_with(['"', '\'', '\\', '$', '`']) {
            ""
        } else {
            word
        }
    }

    fn eat_word(&mut self, word: &str) -> bool {
        self.plain_word() == word && self.eat(word)
    }

    /// Blanks and line continuations, which separate words.
    fn skip_blanks(&mut self) {
        while self.eat("\\\n") || !self.eat_while(|c| matches!(c, ' ' | '\t' | '\r')).is_empty() {}
        if self.peek() == Some('#') {
            self.eat_while(|c| c != '\n');
        }
    }

    /// Everything that may stand between two commands, along with the text of heredocs.
    fn skip_lines(&mut self) -> Option<()> {
        self.skip_blanks();
        while self.eat("\n") {
            for heredoc in std::mem::take(&mut self.heredocs) {
                self.heredoc_body(heredoc)?;
            }
            self.skip_blanks();
        }
        Some(())
    }

    fn heredoc_body(&mut self, heredoc: Heredoc) -> Option<()> {
        let mut body = String::new();
        loop {
            if self.rest().is_empty() {
                return None;
            }
            let line = self.eat_while(|c| c != '\n');
            self.eat("\n");
            let line = if heredoc.strips_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if line == heredoc.delimiter {
                break;
            }
            body.push_str(line);
            body.push('\n');
        }
        if let Some(scope) = heredoc.python {
            let here = std::mem::replace(&mut self.scope, scope);
            self.python(&body, heredoc.expands);
            self.scope = here;
        }
        Some(())
    }

    /// Reads commands up to whatever closes the block they're in, and returns that without consuming it.
    /// At the end of the text it's `""`.
    fn block(&mut self) -> Option<&'static str> {
        self.depth = self.depth.checked_add(1).filter(|&depth| depth <= MAX_DEPTH)?;
        let mut chain = Chain::default();
        loop {
            self.skip_lines()?;
            if let Some(closer) = self.closer() {
                self.depth = self.depth.saturating_sub(1);
                return Some(closer);
            }
            self.pipeline(&mut chain)?;
            self.skip_blanks();
            if self.eat("&&") {
                chain.after_or = false;
            } else if self.eat("||") {
                chain = Chain {
                    after_check: false,
                    after_or: true,
                };
            } else {
                let ends_here = matches!(self.peek(), None | Some('\n' | ')'))
                    || self.rest().starts_with(";;")
                    || self.rest().starts_with(";&");
                if !ends_here && !self.eat(";") && !self.eat("&") {
                    return None;
                }
                chain = Chain::default();
            }
        }
    }

    fn closer(&self) -> Option<&'static str> {
        match self.peek() {
            None => return Some(""),
            Some(')') => return Some(")"),
            Some(';') => return [";;", ";&"].into_iter().find(|closer| self.rest().starts_with(closer)),
            Some(_) => {}
        }
        let word = self.plain_word();
        CLOSING_WORDS.iter().find(|closer| **closer == word).copied()
    }

    /// Reads a block and the word that has to close it.
    fn block_until(&mut self, closer: &str) -> Option<()> {
        (self.block()? == closer && self.eat(closer)).then_some(())
    }

    fn ignoring<T>(&mut self, ignore: bool, read: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        let before = self.ignored;
        self.ignored = before.saturating_add(usize::from(ignore));
        let result = read(self);
        self.ignored = before;
        result
    }

    fn subshell<T>(&mut self, read: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        let scope = self.scope.clone();
        let result = read(self);
        self.scope = scope;
        result
    }

    fn pipeline(&mut self, chain: &mut Chain) -> Option<()> {
        let may_be_skipped = chain.after_check || chain.after_or;
        let is_negated = self.eat_word("!");
        let mut is_log = false;
        let mut is_piped = false;
        let outcome = loop {
            self.skip_blanks();
            while self.eat_word("time") {
                self.skip_blanks();
            }
            let scope = self.scope.clone();
            let outcome = self.ignoring(may_be_skipped || is_log, Self::command)?;
            self.skip_blanks();
            let is_last = self.rest().starts_with("||") || self.peek() != Some('|');
            // Each part of a pipeline runs in its own subshell.
            if is_piped || !is_last {
                self.scope = scope;
            }
            if is_last {
                break outcome;
            }
            is_log |= outcome.prints_errors || self.rest().starts_with("|&");
            is_piped = true;
            self.next();
            self.eat("&");
            self.skip_lines()?;
        };
        chain.after_check |= is_negated || outcome.is_check;
        Some(())
    }

    fn command(&mut self) -> Option<Outcome> {
        let word = self.plain_word();
        let is_check = match word {
            _ if self.rest().starts_with("((") && self.arithmetic("((") => true,
            _ if self.eat("(") => {
                self.subshell(|shell| shell.block_until(")"))?;
                false
            }
            "{" => {
                self.eat(word);
                self.block_until("}")?;
                false
            }
            "[[" => {
                self.eat(word);
                self.condition()?;
                true
            }
            "if" => {
                self.eat(word);
                self.ignoring(true, Self::branches)?;
                false
            }
            "while" | "until" => {
                self.eat(word);
                self.ignoring(true, |shell| {
                    shell.block_until("do")?;
                    shell.block_until("done")
                })?;
                false
            }
            "for" | "select" => {
                self.eat(word);
                self.for_loop()?;
                false
            }
            "case" => {
                self.eat(word);
                self.ignoring(true, Self::cases)?;
                false
            }
            "function" => {
                self.eat(word);
                self.skip_blanks();
                self.word()?;
                self.eat("()");
                self.function_body()?;
                false
            }
            "coproc" => return None,
            _ => return self.simple_command(),
        };
        let mut prints_errors = false;
        let mut targets = Vec::new();
        loop {
            self.skip_blanks();
            if !self.redirect(&mut targets, &mut prints_errors)? {
                break;
            }
        }
        self.write_output(targets, prints_errors);
        Some(Outcome {
            is_check,
            prints_errors,
        })
    }

    fn branches(&mut self) -> Option<()> {
        self.block_until("then")?;
        loop {
            match self.block()? {
                "fi" => return self.eat("fi").then_some(()),
                "else" => {
                    self.eat("else");
                    return self.block_until("fi");
                }
                "elif" => {
                    self.eat("elif");
                    self.block_until("then")?;
                }
                _ => return None,
            }
        }
    }

    fn for_loop(&mut self) -> Option<()> {
        self.skip_blanks();
        if self.rest().starts_with("((") {
            self.arithmetic("((").then_some(())?;
        } else {
            let variable = self.eat_while(is_name_char);
            self.assign(variable, None);
            self.skip_lines()?;
            if self.eat_word("in") {
                loop {
                    self.skip_blanks();
                    if matches!(self.peek(), None | Some(';' | '\n')) {
                        break;
                    }
                    self.word()?;
                }
            }
        }
        self.skip_blanks();
        self.eat(";");
        self.skip_lines()?;
        self.eat_word("do").then_some(())?;
        let before = self.loops;
        self.loops = before.saturating_add(1);
        self.block_until("done")?;
        self.loops = before;
        Some(())
    }

    fn cases(&mut self) -> Option<()> {
        self.skip_blanks();
        self.word()?;
        self.skip_lines()?;
        self.eat_word("in").then_some(())?;
        loop {
            self.skip_lines()?;
            if self.eat_word("esac") {
                return Some(());
            }
            self.eat("(");
            loop {
                self.skip_blanks();
                if self.eat(")") {
                    break;
                }
                if !self.eat("|") {
                    self.word()?;
                }
            }
            match self.block()? {
                "esac" => return self.eat("esac").then_some(()),
                closer @ (";;" | ";&") => {
                    self.eat(closer);
                    self.eat("&");
                }
                _ => return None,
            }
        }
    }

    fn function_body(&mut self) -> Option<()> {
        self.depth = self.depth.checked_add(1).filter(|&depth| depth <= MAX_DEPTH)?;
        self.skip_lines()?;
        self.ignoring(true, Self::command)?;
        self.depth = self.depth.saturating_sub(1);
        Some(())
    }

    /// The rest of `[[ ... ]]`, where `>` compares.
    fn condition(&mut self) -> Option<()> {
        loop {
            self.skip_lines()?;
            if self.eat_word("]]") {
                return Some(());
            }
            if matches!(self.peek()?, '<' | '>' | '(' | ')' | '&' | '|' | ';') {
                self.next();
            } else {
                self.word()?;
            }
        }
    }

    /// Skips `((...))` or `$((...))`, where `>` compares and `<<` shifts. Puts nothing past it when the
    /// parentheses turn out to be nested subshells.
    fn arithmetic(&mut self, opening: &str) -> bool {
        let start = self.at;
        self.eat(opening);
        let mut open = 2usize;
        let mut before = ' ';
        while let Some(c) = self.next() {
            match c {
                '(' => open = open.saturating_add(1),
                ')' => open = open.saturating_sub(1),
                _ => {}
            }
            if open == 0 && before == ')' {
                return true;
            }
            if open == 0 {
                break;
            }
            before = c;
        }
        self.at = start;
        false
    }

    fn simple_command(&mut self) -> Option<Outcome> {
        let mut name: Option<String> = None;
        let mut args = Vec::new();
        let mut assigned = Vec::new();
        let mut targets = Vec::new();
        let mut prints_errors = false;
        let start = self.at;
        let heredocs_before = self.heredocs.len();
        loop {
            self.skip_blanks();
            if self.redirect(&mut targets, &mut prints_errors)? {
                continue;
            }
            match self.peek() {
                None | Some('\n' | ';' | '&' | '|' | ')') => break,
                Some('(') => {
                    self.eat("()").then_some(())?;
                    self.function_body()?;
                    return (args.is_empty() && name.is_some()).then(Outcome::default);
                }
                Some(_) => {}
            }
            if name.as_deref().is_none_or(declares_variables)
                && let Some(variable) = self.assignment_target()
            {
                assigned.push((variable, self.assigned_value()?));
                continue;
            }
            let word = self.word()?;
            if name.is_none() {
                name = Some(word.text);
            } else {
                args.push(word);
            }
        }
        if self.at == start {
            return None;
        }

        // `X=1 cmd` sets `X` for that command only.
        if name.as_deref().is_none_or(declares_variables) {
            self.assign_all(assigned);
        }
        let name = name.unwrap_or_default();
        let name = name.rsplit('/').next().unwrap_or_default();
        let is_check = matches!(name, "[" | "test");
        if !is_check {
            self.write_output(targets, prints_errors);
        }
        let reads_heredoc = self.heredocs.len() > heredocs_before;
        self.run(name, args, reads_heredoc);
        Some(Outcome {
            is_check,
            prints_errors,
        })
    }

    /// Takes the effect of a command that isn't a redirect.
    fn run(&mut self, name: &str, args: Vec<Word>, reads_heredoc: bool) {
        if python::is_interpreter(name) {
            match python::code_argument(args.iter().map(|arg| arg.text.as_str())) {
                Some(python::Code::Stdin) if reads_heredoc => {
                    let scope = (self.ignored == 0).then(|| self.scope.clone());
                    if let Some(heredoc) = self.heredocs.last_mut() {
                        heredoc.python = scope;
                    }
                }
                Some(python::Code::Argument(index)) => {
                    if let Some(code) = args.get(index) {
                        self.python(&code.text, code.has_expansion);
                    }
                }
                Some(python::Code::Stdin) | None => {}
            }
            return;
        }
        let args: Vec<Value> = args.into_iter().map(|arg| arg.value).collect();
        match name {
            "cd" | "pushd" => {
                let is_option = |arg: &&Value| matches!(arg, Value::Known(a) if a.starts_with('-') && a != "-");
                self.scope.cwd = match args.iter().find(|arg| !is_option(arg)) {
                    Some(Value::Known(dir)) if dir != "-" && self.ignored == 0 && self.loops == 0 => {
                        absolute(dir, self.scope.cwd.as_deref())
                    }
                    _ => None,
                };
            }
            "popd" => self.scope.cwd = None,
            _ => {
                for path in written_by(name, &args) {
                    self.write(&path);
                }
            }
        }
    }

    /// The variable in `x=` or `x+=`, when an assignment comes next. Also reads the `=`.
    fn assignment_target(&mut self) -> Option<(&'a str, bool)> {
        let start = self.at;
        let name = self.eat_while(is_name_char);
        let appends = self.eat("+");
        if !name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit()) && self.eat("=") {
            return Some((name, appends));
        }
        self.at = start;
        None
    }

    fn assigned_value(&mut self) -> Option<Value> {
        if !self.eat("(") {
            let is_empty = self.peek().is_none_or(ends_word);
            return if is_empty {
                Some(Value::Known(String::new()))
            } else {
                Some(self.word()?.value)
            };
        }
        loop {
            self.skip_lines()?;
            if self.eat(")") {
                return Some(Value::Several);
            }
            self.word()?;
        }
    }

    fn assign_all(&mut self, assigned: Vec<((&'a str, bool), Value)>) {
        for ((variable, appends), value) in assigned {
            let value = match value {
                Value::Known(value) if !appends => Some(value),
                Value::Known(_) | Value::Opaque | Value::Several => None,
            };
            self.assign(variable, value);
        }
    }

    /// `None` when the value isn't known.
    fn assign(&mut self, variable: &str, value: Option<String>) {
        let vars = Rc::make_mut(&mut self.scope.vars);
        match value {
            Some(value)
                if self.ignored == 0
                    && self.loops == 0
                    && vars.len() < MAX_VARIABLES
                    && value.len() <= MAX_PATH_BYTES =>
            {
                vars.insert(variable.to_string(), value)
            }
            _ => vars.remove(variable),
        };
    }

    /// Reads a redirect, if one comes next. Files that take the output go to `targets`.
    fn redirect(&mut self, targets: &mut Vec<Value>, prints_errors: &mut bool) -> Option<bool> {
        let start = self.at;
        let descriptor = self.eat_while(|c| c.is_ascii_digit());
        if self.eat("&>") {
            self.eat(">");
            *prints_errors = true;
            self.skip_blanks();
            self.word()?;
            return Some(true);
        }
        let Some(operator) = ["<<<", "<<-", "<<", "<&", "<>", "<", ">>", ">|", ">&", ">"]
            .into_iter()
            .find(|operator| self.rest().starts_with(operator))
        else {
            self.at = start;
            return Some(false);
        };
        // `<(...)` and `>(...)` are words.
        if self.rest().starts_with("<(") || self.rest().starts_with(">(") {
            self.at = start;
            return Some(false);
        }
        self.eat(operator);
        self.skip_blanks();
        let word_start = self.at;
        let word = self.word()?;
        match operator {
            "<<" | "<<-" => {
                let written = self.source.get(word_start..self.at).unwrap_or_default();
                self.heredocs.push(Heredoc {
                    delimiter: word.text,
                    strips_tabs: operator == "<<-",
                    expands: !written.contains(['"', '\'', '\\']),
                    python: None,
                });
            }
            ">" | ">>" | ">|" if matches!(descriptor, "" | "1") => targets.push(word.value),
            ">&" => *prints_errors |= descriptor == "2" && word.text == "1",
            _ => {}
        }
        Some(true)
    }

    fn write_output(&mut self, targets: Vec<Value>, prints_errors: bool) {
        for target in targets {
            if let Value::Known(path) = target
                && !prints_errors
            {
                self.write(&path);
            }
        }
    }

    /// `expands` is whether the shell substitutes `$x` in the code before Python sees it.
    fn python(&mut self, code: &str, expands: bool) {
        for path in python::written_paths(code) {
            if !(expands && path.contains(['$', '`'])) {
                self.write(&path);
            }
        }
    }

    fn write(&mut self, path: &str) {
        if self.ignored > 0 || path.ends_with('/') || path.contains(REDACTED_MARKER) {
            return;
        }
        let Some(path) = absolute(path, self.scope.cwd.as_deref()) else {
            return;
        };
        if ["/dev", "/proc", "/sys"].iter().any(|dir| path.starts_with(dir)) {
            return;
        }
        self.written.insert(path.to_string_lossy().into_owned());
    }

    fn word(&mut self) -> Option<Word> {
        let start = self.at;
        let mut word = WordReader::default();
        if self.eat("~") {
            word.text.push('~');
            match self.scope.vars.get(HOME) {
                Some(home) if self.peek().is_none_or(|c| c == '/' || ends_word(c)) => word.value.push_str(home),
                _ => word.splits = true,
            }
        }
        while let Some(c) = self.peek() {
            match c {
                '<' | '>' if self.at == start => {
                    // `<(...)`, because `redirect` has taken everything else.
                    self.next();
                    self.eat("(").then_some(())?;
                    self.subshell(|shell| shell.block_until(")"))?;
                    word.splits = true;
                }
                _ if ends_word(c) => break,
                '\'' => {
                    self.next();
                    word.push_str(self.eat_while(|c| c != '\''));
                    self.eat("'").then_some(())?;
                }
                '"' => {
                    self.next();
                    self.double_quoted(&mut word)?;
                }
                '$' | '`' => self.expansion(&mut word, false)?,
                '\\' => {
                    self.next();
                    let escaped = self.next()?;
                    if escaped != '\n' {
                        word.push(escaped);
                    }
                }
                _ => {
                    word.splits |= matches!(c, '*' | '?' | '[' | '{');
                    word.push(c);
                    self.next();
                }
            }
        }
        (self.at > start).then(|| word.finish())
    }

    fn double_quoted(&mut self, word: &mut WordReader) -> Option<()> {
        loop {
            match self.peek()? {
                '"' => {
                    self.next();
                    return Some(());
                }
                '\\' => {
                    self.next();
                    match self.next()? {
                        '\n' => {}
                        c @ ('"' | '\\' | '$' | '`') => word.push(c),
                        c => {
                            word.push('\\');
                            word.push(c);
                        }
                    }
                }
                '$' | '`' => self.expansion(word, true)?,
                c => {
                    self.next();
                    word.push(c);
                }
            }
        }
    }

    /// Reads what `$` or a backtick starts.
    fn expansion(&mut self, word: &mut WordReader, quoted: bool) -> Option<()> {
        let start = self.at;
        let mut name = "";
        if self.eat("`") {
            while self.peek()? != '`' {
                if self.next() == Some('\\') {
                    self.next();
                }
            }
            self.next();
        } else if self.rest().starts_with("$((") && self.arithmetic("$((") {
        } else if self.eat("$(") {
            self.subshell(|shell| shell.block_until(")"))?;
        } else if self.eat("${") {
            name = self.eat_while(is_name_char);
            if !self.eat("}") {
                name = "";
                self.parameter(quoted)?;
            }
        } else if !quoted && self.eat("$'") {
            while self.peek()? != '\'' {
                if self.next() == Some('\\') {
                    self.next();
                }
            }
            self.next();
        } else if !quoted && self.rest().starts_with("$\"") {
            // The quotes come next.
            self.next();
            return Some(());
        } else {
            self.eat("$");
            name = self.eat_while(is_name_char);
            if name.is_empty() && !self.eat_special_parameter() {
                word.push('$');
                return Some(());
            }
        }
        word.text.push_str(self.source.get(start..self.at).unwrap_or_default());
        word.has_expansion = true;
        match self.scope.vars.get(name) {
            // Unquoted, the shell would split or expand a value with one of these.
            Some(value)
                if word.value.len() <= MAX_PATH_BYTES
                    && (quoted || !value.contains([' ', '\t', '\n', '*', '?', '['])) =>
            {
                word.value.push_str(value);
            }
            _ => {
                word.is_unknown = true;
                // `"$@"` is several words, and `"$(...)"` or `"$x"` is one.
                word.splits |= !quoted || self.source.get(start..self.at) == Some("$@");
            }
        }
        Some(())
    }

    fn eat_special_parameter(&mut self) -> bool {
        let is_special = matches!(self.peek(), Some('@' | '*' | '#' | '?' | '-' | '$' | '!'));
        if is_special {
            self.next();
        }
        is_special
    }

    /// The rest of `${x...}` after its name.
    fn parameter(&mut self, quoted: bool) -> Option<()> {
        self.depth = self.depth.checked_add(1).filter(|&depth| depth <= MAX_DEPTH)?;
        let mut ignored = WordReader::default();
        loop {
            match self.peek()? {
                '}' => {
                    self.next();
                    self.depth = self.depth.saturating_sub(1);
                    return Some(());
                }
                '\\' => {
                    self.next();
                    self.next()?;
                }
                '\'' if !quoted => {
                    self.next();
                    self.eat_while(|c| c != '\'');
                    self.next()?;
                }
                '"' => {
                    self.next();
                    self.double_quoted(&mut ignored)?;
                }
                '$' | '`' => self.expansion(&mut ignored, quoted)?,
                _ => {
                    self.next();
                }
            }
        }
    }
}

#[derive(Default)]
struct WordReader {
    value: String,
    text: String,
    has_expansion: bool,
    is_unknown: bool,
    splits: bool,
}

impl WordReader {
    fn push(&mut self, c: char) {
        self.value.push(c);
        self.text.push(c);
    }

    fn push_str(&mut self, text: &str) {
        self.value.push_str(text);
        self.text.push_str(text);
    }

    fn finish(self) -> Word {
        Word {
            value: match (self.splits, self.is_unknown) {
                (true, _) => Value::Several,
                (false, true) => Value::Opaque,
                (false, false) => Value::Known(self.value),
            },
            text: self.text,
            has_expansion: self.has_expansion,
        }
    }
}

fn ends_word(c: char) -> bool {
    c.is_ascii_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')')
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn declares_variables(command: &str) -> bool {
    matches!(command, "export" | "local" | "declare" | "readonly" | "typeset")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(command: &str) -> Vec<String> {
        written_files(command, Some(Path::new("/home/me/repo")))
            .into_iter()
            .collect()
    }

    #[test]
    fn finds_the_files_that_common_write_forms_change() {
        for (command, files) in [
            (
                "cat > src/a.rs <<'EOF'\nfn a() {}\nEOF",
                &["/home/me/repo/src/a.rs"][..],
            ),
            ("cat <<EOF >> a.txt\n$x\nEOF", &["/home/me/repo/a.txt"]),
            (
                "echo 'a > b' >a.txt; printf x 1>| b.txt",
                &["/home/me/repo/a.txt", "/home/me/repo/b.txt"],
            ),
            ("jq . a.json > b.json 2>/dev/null", &["/home/me/repo/b.json"]),
            ("{ date; cat a; } > b.txt", &["/home/me/repo/b.txt"]),
            (
                "jq . a.json | tee -a b.json c.json | head",
                &["/home/me/repo/b.json", "/home/me/repo/c.json"],
            ),
            (
                "sed -i 's/a/b/' x.rs y.rs",
                &["/home/me/repo/x.rs", "/home/me/repo/y.rs"],
            ),
            ("sed -i.bak -e 's/a/b/' -e \"s/$x/c/\" x.rs", &["/home/me/repo/x.rs"]),
            ("sed -Ei '' \"s/a$/b/\" x.rs", &["/home/me/repo/x.rs"]),
            ("perl -0pi -e 's/a/b/' x.rs", &["/home/me/repo/x.rs"]),
            (
                "cp a.rs /tmp/b.rs && mv -f x.md y.md docs/",
                &["/home/me/repo/docs/x.md", "/home/me/repo/docs/y.md", "/tmp/b.rs"],
            ),
            (
                "for f in a b; do echo $f >> list.txt; done",
                &["/home/me/repo/list.txt"],
            ),
            ("echo x > 'a b'\\ \"c\".txt", &["/home/me/repo/a b c.txt"]),
        ] {
            assert_eq!(written(command), files, "{command}");
        }
    }

    #[test]
    fn finds_the_files_that_inline_python_writes() {
        for command in [
            "python3 - <<'EOF'\np = 'a.py'\ns = open(p).read()\nopen(p, 'w').write(s)\nEOF",
            "python3 -I - <<'EOF' && echo done\nfrom pathlib import Path\nPath('a.py').write_text('x')\nEOF",
            "python3 -c 'import pathlib; p = pathlib.Path(\"a.py\"); p.write_bytes(b\"\")'",
            "python3 -c \"with open('a.py', mode='a') as f: f.write('x')\"",
            "python3 - <<'EOF'\nroot = Path('.')\n(root / 'a.py').write_text('x')\nEOF",
        ] {
            assert_eq!(written(command), ["/home/me/repo/a.py"], "{command}");
        }
    }

    #[test]
    fn skips_what_only_looks_like_a_write() {
        for command in [
            "cat a.txt 2>&1 >&2 2>errors.txt < in.txt",
            "make > /dev/null",
            "[[ $a > b ]] || [ a \\> b ]; (( a > b )); echo $((a > b))",
            "awk '$1 > 3 { print > \"x.txt\" }' a.txt # > b.txt",
            "sed -n 's/a/b/p' x.rs; sed 's/-i/b/' x.rs",
            "python3 a.py <<'EOF'\nopen('x.txt', 'w')\nEOF",
            "python3 - <<'EOF'\nopen('x.txt')\nprint(\"open('y.txt', 'w')\")  # open('z.txt', 'w')\nEOF",
            "ssh host 'cat > a.txt'",
            "echo 'unfinished > a.txt",
            "cat <<'EOF'\n\\ && echo x > a.txt\nEOF\ntrue",
        ] {
            assert_eq!(written(command), [""; 0], "{command}");
        }
    }

    #[test]
    fn skips_a_target_that_the_text_does_not_settle() {
        for command in [
            "echo x > $file",
            "echo x > \"$dir/a.txt\"",
            "echo x > a$n.txt",
            "echo x > $(date).txt",
            "echo x > *.txt",
            "echo x > ~other/a.txt",
            "cd \"$dir\" && echo x > a.txt",
            "sed -i $options s/a/b/ x.rs",
            "cp a.rs backup; cp -r a.d b.d; mv old.d new",
            "python3 - <<EOF\nopen('$dir/a.txt', 'w')\nEOF",
            "python3 - <<'EOF'\np = 'a.txt'\nfor p in names: pass\nopen(p, 'w')\nEOF",
            "python3 - <<'EOF'\nopen(f'{x}.txt', 'w')\nos.chdir('/x')\nopen('a.txt', 'w')\nEOF",
        ] {
            assert_eq!(written(command), [""; 0], "{command}");
        }
    }

    #[test]
    fn skips_a_write_that_may_not_have_run() {
        for command in [
            "make || echo failed > a.txt",
            "[ -f b.txt ] && echo x > a.txt; true",
            "test -f b.txt && make && echo x > a.txt; true",
            "if make; then echo x > a.txt; fi",
            "case $x in a) echo x > a.txt ;; esac",
            "write() { echo x > a.txt; }",
            "python3 - <<'EOF'\nif x:\n    open('a.txt', 'w')\nif y: z(); open('b.txt', 'w')\nEOF",
        ] {
            assert_eq!(written(command), [""; 0], "{command}");
        }
    }

    #[test]
    fn a_log_is_not_an_edit() {
        for command in [
            "cargo test > test.log 2>&1",
            "cargo test &> test.log",
            "cargo test 2>&1 | tee test.log",
            "cargo test 2>&1 | grep FAILED > failures.txt",
        ] {
            assert_eq!(written(command), [""; 0], "{command}");
        }
    }

    #[test]
    fn follows_the_working_directory_and_variables() {
        for (command, files) in [
            ("cd src && echo x > a.rs", &["/home/me/repo/src/a.rs"][..]),
            ("cd /srv; echo x > ../a.rs", &["/a.rs"]),
            ("cd ~/other && echo x > a.rs", &["/home/me/other/a.rs"]),
            ("(cd src && make); echo x > a.rs", &["/home/me/repo/a.rs"]),
            (
                "cd src && python3 - <<'EOF'\nopen('a.py', 'w')\nEOF",
                &["/home/me/repo/src/a.py"],
            ),
            ("D=/tmp/x F=a; echo x > \"$D/${F}.txt\"", &["/tmp/x/a.txt"]),
            ("D=/tmp/x; D=$(mktemp -d); echo x > $D/a.txt", &[]),
            ("D=/tmp/x; if make; then D=/tmp/y; fi; echo x > $D/a.txt", &[]),
        ] {
            assert_eq!(written(command), files, "{command}");
        }
        assert!(written_files("echo x > a.txt", None).is_empty());
        assert_eq!(written_files("echo x > /a.txt", None).len(), 1);
    }

    #[test]
    fn gives_up_on_a_command_built_to_exhaust_it() {
        for command in [
            format!("{}echo x > a.txt{}", "(".repeat(20_000), ")".repeat(20_000)),
            format!("echo {} > a.txt", "\"${x:-".repeat(20_000)),
            format!("x=abcdefgh; {} echo x > $x", "x=$x$x; ".repeat(64)),
            format!(
                "python3 - <<'EOF'\np = 'abcdefgh'\n{}open(p, 'w')\nEOF",
                "p = p + p\n".repeat(64)
            ),
        ] {
            assert_eq!(written(&command), [""; 0]);
        }
    }

    #[test]
    fn a_secret_in_a_variable_never_becomes_a_path() {
        for command in [
            "API_KEY=abcdefgh12345678; echo x > \"/tmp/$API_KEY\"",
            "python3 - <<'EOF'\npassword = 'abcdefgh12345678'\nopen(password, 'w')\nEOF",
        ] {
            assert_eq!(written(command), [""; 0], "{command}");
        }
    }
}
