//! The functions of std that reach outside the program, listed in `xtask/std-functions.json`.
//!
//! Only `cargo run -p xtask -- layers` asks rustdoc for them, and for every target that a release is built
//! for. The checks read the file, so they need no rustdoc and find the same functions on every machine.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

pub const FILE: &str = "xtask/std-functions.json";

/// The modules of std with functions that reach outside the program.
const MODULES: &[&str] = &[
    "env",
    "fs",
    "net",
    "os/unix/fs",
    "os/unix/net",
    "os/unix/process",
    "path",
    "process",
];

/// What `rust-toolchain.toml` pins, and so what the list has to come from.
#[derive(Debug, PartialEq)]
pub struct Toolchain {
    version: String,
    targets: Vec<String>,
}

impl Toolchain {
    pub fn pinned(root: &Path) -> Result<Self, String> {
        let file = "rust-toolchain.toml";
        let text = fs::read_to_string(root.join(file)).map_err(|e| format!("{file}: {e}"))?;
        let table: toml::Table = text.parse().map_err(|e| format!("{file}: {e}"))?;
        let toolchain = table.get("toolchain");
        let version = toolchain.and_then(|t| t.get("channel")?.as_str());
        let targets = toolchain.and_then(|t| t.get("targets")?.as_array());
        let (version, targets) = version
            .zip(targets)
            .ok_or(format!("{file} has no channel or no targets"))?;
        Ok(Self {
            version: version.to_string(),
            targets: targets
                .iter()
                .filter_map(|target| target.as_str().map(str::to_string))
                .collect(),
        })
    }
}

pub struct StdFunctions {
    pub toolchain: Toolchain,
    paths: BTreeSet<String>,
}

impl StdFunctions {
    pub fn read(root: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(root.join(FILE)).map_err(|e| format!("{FILE}: {e}"))?;
        let list: Value = serde_json::from_str(&text).map_err(|e| format!("{FILE}: {e}"))?;
        let strings = |name: &str| -> Result<Vec<String>, String> {
            let values = list
                .get(name)
                .and_then(Value::as_array)
                .ok_or(format!("{FILE} has no `{name}`"))?;
            Ok(values.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        };
        Ok(Self {
            toolchain: Toolchain {
                version: super::field(&list, "toolchain")?.to_string(),
                targets: strings("targets")?,
            },
            paths: strings("functions")?.into_iter().collect(),
        })
    }

    pub fn to_json(&self) -> String {
        let Toolchain { version, targets } = &self.toolchain;
        let list = json!({ "toolchain": version, "targets": targets, "functions": self.paths });
        format!("{list:#}\n")
    }

    /// The functions of one module, and those of its types.
    pub fn in_module(&self, module: &str) -> impl Iterator<Item = &String> {
        let module = format!("std::{}::", module.replace('/', "::"));
        self.paths.iter().filter(move |path| path.starts_with(&module))
    }

    /// Has rustdoc describe the std that the running toolchain links for each pinned target. It reads the
    /// compiled std, so it needs neither its source nor its documentation installed.
    pub fn document(pinned: &Toolchain) -> Result<Self, String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let source = dir.path().join("lib.rs");
        fs::write(
            &source,
            "#[doc(inline)] pub use std::{env, fs, net, os, path, process};",
        )
        .map_err(|e| e.to_string())?;

        let mut paths = BTreeSet::new();
        for target in &pinned.targets {
            let docs = dir.path().join(target);
            rustdoc(|command| {
                command
                    .args(["--edition=2024", "--crate-name=std_io", "--target", target, "--out-dir"])
                    .arg(&docs)
                    .arg(&source)
            })?;
            for module in MODULES {
                let found = entry_points(&docs, module)?;
                if found.is_empty() {
                    return Err(format!("found no functions in rustdoc's pages for std's {module}"));
                }
                paths.extend(found);
            }
        }
        // `rustdoc 1.100.1 (20ddd0171 2026-11-25)`
        let version = rustdoc(|command| command.arg("--version"))?;
        Ok(Self {
            toolchain: Toolchain {
                version: version.split_whitespace().nth(1).unwrap_or_default().to_string(),
                targets: pinned.targets.clone(),
            },
            paths,
        })
    }
}

fn rustdoc(arguments: impl FnOnce(&mut Command) -> &mut Command) -> Result<String, String> {
    let mut command = Command::new(Path::new(env!("CARGO")).with_file_name("rustdoc"));
    let out = arguments(&mut command).output().map_err(|e| format!("rustdoc: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!("rustdoc: {}", String::from_utf8_lossy(&out.stderr)))
    }
}

/// The stable functions in a module of std that can be called without a value from that module.
fn entry_points(docs: &Path, module: &str) -> Result<Vec<String>, String> {
    let pages = docs.join("std_io").join(module);
    let std_path = format!("std::{}", module.replace('/', "::"));
    let mut found = Vec::new();
    for page in fs::read_dir(&pages).map_err(|e| format!("{}: {e}", pages.display()))? {
        let page = page.map_err(|e| e.to_string())?.path();
        let name = page.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let html = || fs::read_to_string(&page).map_err(|e| format!("{}: {e}", page.display()));
        match name.split('.').collect::<Vec<_>>().as_slice() {
            ["fn", function, "html"] if !is_unstable(&html()?) => found.push(format!("{std_path}::{function}")),
            ["struct" | "enum", ty, "html"] => {
                let ty = format!("{std_path}::{ty}");
                // Any program can make a `Path`, so its methods are entry points too.
                let starts =
                    |method: &Method| method.takes_no_self() || (ty == "std::path::Path" && method.returns_io_error());
                found.extend(
                    methods(&html()?)
                        .filter(starts)
                        .map(|method| format!("{ty}::{}", method.name)),
                );
            }
            _ => {}
        }
    }
    Ok(found)
}

struct Method {
    name: String,
    /// The rest of the declaration without its spaces, such as `<P>(path:P)->Result<File,Error>whereP:AsRef<Path>,`.
    signature: String,
}

impl Method {
    fn takes_no_self(&self) -> bool {
        let first = self.signature.split_once('(').map_or("", |(_, arguments)| arguments);
        let first = first.split([',', ')']).next().unwrap_or_default();
        !first.ends_with("self") && !first.starts_with("self:")
    }

    /// Only the operating system fails with an `io::Error`.
    fn returns_io_error(&self) -> bool {
        let returned = self.signature.split_once("->").map_or("", |(_, returned)| returned);
        returned.starts_with("Result<") && returned.contains(",Error>")
    }
}

/// The stable public methods on a type's page.
fn methods(page: &str) -> impl Iterator<Item = Method> {
    page.split("<h4 class=\"code-header\">").skip(1).filter_map(|section| {
        let (declaration, after) = section.split_once("</h4>")?;
        let declaration = without_tags(declaration);
        let (_, declaration) = declaration.strip_prefix("pub ")?.split_once("fn ")?;
        let (name, signature) = declaration.split_at(declaration.find(['<', '('])?);
        (!is_unstable(after)).then(|| Method {
            name: name.to_string(),
            signature: signature.split_whitespace().collect(),
        })
    })
}

fn is_unstable(html: &str) -> bool {
    html.contains("class=\"stab unstable\"")
}

fn without_tags(html: &str) -> String {
    let text: String = html
        .split('<')
        .map(|piece| piece.split_once('>').map_or(piece, |(_, text)| text))
        .collect();
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}
