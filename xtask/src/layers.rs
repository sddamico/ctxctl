//! What each crate may depend on, and what it may not do itself.
//!
//! The dependency rules are read from Cargo. The rest become each crate's `clippy.toml`, which clippy
//! reads in place of the root's.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

struct Layer {
    name: &'static str,
    /// The packages its code may use, from this workspace and outside it.
    uses: &'static [&'static str],
    /// What only its tests may use as well.
    tests_use: &'static [&'static str],
    /// Dependencies that it still has and shouldn't. The check fails once one is gone, so its entry goes too.
    known_crossings: &'static [&'static str],
    /// What its code may not do, and what clippy says to whoever tries. A crate that denies nothing keeps
    /// the root's `clippy.toml`.
    denies: &'static [(Effect, &'static str)],
    /// Functions it may call all the same.
    except: &'static [&'static str],
}

enum Effect {
    Files,
    Env,
    Processes,
    Network,
    Stdio,
    Time,
    /// Reading a transcript's text before it is redacted.
    RawText,
}

const TAKE_IT: &str = "this crate is pure; take the value as an argument";
const NO_IO: &str = "the frontend does no I/O of its own; call `ctxctl-app`";
const FRONTEND_ONLY: &str = "the frontend owns stdin, stdout and stderr; take or return the value";
const REDACTED_ONLY: &str = "text leaves `ctxctl-store` redacted; read it through the archive";
const NO_NETWORK: &str = "ctxctl doesn't use the network";

const PURE: &[(Effect, &str)] = &[
    (Effect::Files, TAKE_IT),
    (Effect::Env, TAKE_IT),
    (Effect::Processes, TAKE_IT),
    (Effect::Network, TAKE_IT),
    (Effect::Stdio, TAKE_IT),
    (Effect::Time, TAKE_IT),
];

const LAYERS: &[Layer] = &[
    Layer {
        name: "ctxctl-domain",
        uses: &["serde", "serde_json", "thiserror"],
        tests_use: &["proptest"],
        known_crossings: &[],
        denies: PURE,
        except: &[],
    },
    Layer {
        name: "ctxctl-transcript",
        uses: &["ctxctl-domain", "serde_json", "thiserror"],
        tests_use: &["proptest"],
        known_crossings: &[],
        denies: PURE,
        except: &[],
    },
    Layer {
        name: "ctxctl-store",
        uses: &[
            "ctxctl-domain",
            "ctxctl-transcript",
            "rusqlite",
            "serde_json",
            "thiserror",
        ],
        tests_use: &["proptest", "serde", "tempfile"],
        known_crossings: &[],
        denies: &[
            (
                Effect::Env,
                "`ctxctl-app` reads the environment; take the value as an argument",
            ),
            (Effect::Processes, "the store only reads and writes files"),
            (Effect::Network, NO_NETWORK),
            (Effect::Stdio, FRONTEND_ONLY),
        ],
        except: &[],
    },
    Layer {
        name: "ctxctl-app",
        uses: &[
            "ctxctl-domain",
            "ctxctl-store",
            "ctxctl-transcript",
            "serde_json",
            "thiserror",
            "toml",
        ],
        tests_use: &["tempfile"],
        known_crossings: &[],
        denies: &[
            (
                Effect::Env,
                "only `config.rs` reads the environment; take the value from `AppConfig`",
            ),
            (Effect::Network, NO_NETWORK),
            (Effect::Stdio, FRONTEND_ONLY),
            (Effect::RawText, REDACTED_ONLY),
        ],
        except: &[],
    },
    Layer {
        name: "ctxctl-render",
        uses: &["ctxctl-domain"],
        tests_use: &[],
        known_crossings: &[],
        denies: PURE,
        except: &[],
    },
    Layer {
        name: "ctxctl",
        uses: &[
            "clap",
            "ctxctl-app",
            "ctxctl-domain",
            "ctxctl-render",
            "serde",
            "serde_json",
        ],
        tests_use: &["tempfile", "tiny_http"],
        known_crossings: &["ctxctl-transcript"],
        denies: &[
            (Effect::Files, NO_IO),
            (Effect::Env, NO_IO),
            (Effect::Processes, NO_IO),
            (Effect::Network, NO_IO),
            (Effect::RawText, REDACTED_ONLY),
        ],
        except: &["std::env::args", "std::env::args_os", "std::process::exit"],
    },
    Layer {
        name: "ctxctl-eval",
        uses: &[
            "clap",
            "ctxctl-app",
            "ctxctl-domain",
            "ctxctl-render",
            "serde",
            "serde_json",
            "tempfile",
        ],
        tests_use: &[],
        known_crossings: &["ctxctl-store", "ctxctl-transcript"],
        denies: &[],
        except: &[],
    },
    Layer {
        name: "xtask",
        // `compare` reads the archives of two builds, and can't link the old one's schema.
        uses: &[
            "clap",
            "ctxctl-app",
            "ctxctl-domain",
            "rusqlite",
            "serde_json",
            "tempfile",
        ],
        tests_use: &[],
        known_crossings: &[],
        denies: &[],
        except: &[],
    },
];

/// Checks what the crates depend on, and writes or checks their `clippy.toml` files.
pub fn run(root: &Path, check: bool) -> Result<(), String> {
    let packages = workspace_packages(root)?;
    let mut problems = Vec::new();
    for package in &packages {
        match LAYERS.iter().find(|layer| layer.name == package.name) {
            Some(layer) => problems.extend(package.problems(layer)),
            None => problems.push(format!("{} has no entry in LAYERS (xtask/src/layers.rs)", package.name)),
        }
    }
    for layer in LAYERS {
        if !packages.iter().any(|package| package.name == layer.name) {
            problems.push(format!("LAYERS names {}, which is not in the workspace", layer.name));
        }
    }
    let files = clippy_files(root, &packages)?;
    problems.extend(crate::write_or_check(root, &files, check, "layers").err());
    if problems.is_empty() {
        println!("xtask layers: {} crates keep to their layers", packages.len());
        Ok(())
    } else {
        Err(format!("\n  - {}", problems.join("\n  - ")))
    }
}

struct Package {
    name: String,
    /// Relative to the root.
    dir: String,
    manifest: String,
    has_clippy_file: bool,
    dependencies: Vec<Dependency>,
}

struct Dependency {
    /// The package's own name, whatever the manifest calls it.
    package: String,
    only_in_tests: bool,
}

impl Package {
    fn problems(&self, layer: &Layer) -> Vec<String> {
        let name = &self.name;
        let mut problems = Vec::new();
        for Dependency { package, only_in_tests } in &self.dependencies {
            let listed = |list: &[&str]| list.contains(&package.as_str());
            if !(listed(layer.uses) || listed(layer.known_crossings) || (*only_in_tests && listed(layer.tests_use))) {
                let where_from = if *only_in_tests { " in its tests" } else { "" };
                problems.push(format!("{name} may not depend on {package}{where_from}"));
            }
        }
        for crossing in layer.known_crossings {
            if !self.dependencies.iter().any(|d| d.package == *crossing) {
                problems.push(format!(
                    "{name} no longer depends on {crossing}: remove it from known_crossings"
                ));
            }
        }
        if !self.manifest.contains("\n[lints]\nworkspace = true\n") {
            problems.push(format!("{name} doesn't take the workspace's lints"));
        }
        if self.has_clippy_file && layer.denies.is_empty() {
            problems.push(format!("{name} has a clippy file that hides the root's"));
        }
        problems
    }
}

/// Cargo's own reading of the manifests, so inherited, renamed, build and target dependencies all count.
fn workspace_packages(root: &Path) -> Result<Vec<Package>, String> {
    let out = Command::new(env!("CARGO"))
        .args(["metadata", "--no-deps", "--offline", "--format-version", "1"])
        .current_dir(root)
        .output()
        .map_err(|e| format!("cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(format!("cargo metadata: {}", String::from_utf8_lossy(&out.stderr)));
    }
    let metadata: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("cargo metadata: {e}"))?;
    let root = field(&metadata, "workspace_root")?;
    let packages = metadata.get("packages").and_then(Value::as_array).into_iter().flatten();
    packages.map(|package| read_package(Path::new(root), package)).collect()
}

fn read_package(root: &Path, package: &Value) -> Result<Package, String> {
    let manifest_path = Path::new(field(package, "manifest_path")?);
    let dir = manifest_path.parent().unwrap_or(root);
    let dependencies = package.get("dependencies").and_then(Value::as_array);
    Ok(Package {
        name: field(package, "name")?.to_string(),
        dir: dir.strip_prefix(root).unwrap_or(dir).to_string_lossy().into_owned(),
        manifest: fs::read_to_string(manifest_path).map_err(|e| format!("{}: {e}", manifest_path.display()))?,
        has_clippy_file: ["clippy.toml", ".clippy.toml"]
            .iter()
            .any(|file| dir.join(file).exists()),
        dependencies: dependencies
            .into_iter()
            .flatten()
            .map(|dependency| {
                Ok(Dependency {
                    package: field(dependency, "name")?.to_string(),
                    only_in_tests: dependency.get("kind").and_then(Value::as_str) == Some("dev"),
                })
            })
            .collect::<Result<_, String>>()?,
    })
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, String> {
    let text = value.get(name).and_then(Value::as_str);
    text.ok_or_else(|| format!("cargo metadata has no `{name}`"))
}

/// The `clippy.toml` of each crate that has a layer's limits: the root's settings, then what the layer denies.
fn clippy_files(root: &Path, packages: &[Package]) -> Result<BTreeMap<String, String>, String> {
    let settings = fs::read_to_string(root.join("clippy.toml")).map_err(|e| format!("clippy.toml: {e}"))?;
    let settings = settings
        .trim_end()
        .strip_suffix(']')
        .ok_or("the root clippy.toml must end with its disallowed-methods list")?;
    let docs = tempfile::tempdir().map_err(|e| e.to_string())?;
    document_std(docs.path())?;

    let mut files = BTreeMap::new();
    for layer in LAYERS {
        let Some(package) = packages.iter().find(|package| package.name == layer.name) else {
            continue;
        };
        if layer.denies.is_empty() {
            continue;
        }
        let mut text = format!(
            "# Generated by `cargo run -p xtask -- layers`. Change LAYERS in xtask/src/layers.rs or the root\n\
             # clippy.toml, whose settings are repeated here because clippy reads only the nearest file.\n\
             {settings}"
        );
        for (effect, reason) in layer.denies {
            for path in effect.functions(docs.path())? {
                if !layer.except.contains(&path.as_str()) {
                    text.push_str(&format!("    {{ path = \"{path}\", reason = \"{reason}\" }},\n"));
                }
            }
        }
        text.push_str("]\n");
        files.insert(format!("{}/clippy.toml", package.dir), text);
    }
    Ok(files)
}

impl Effect {
    /// The functions that a program needs to have this effect. A file, a process or a socket comes
    /// from one of these, so what can be done with it afterwards isn't listed.
    fn functions(&self, docs: &Path) -> Result<BTreeSet<String>, String> {
        let (modules, others): (&[&str], &[&str]) = match self {
            Self::Files => (&["fs", "path", "os/unix/fs"], &[]),
            Self::Env => (&["env"], &[]),
            Self::Processes => (&["process", "os/unix/process"], &[]),
            Self::Network => (&["net", "os/unix/net"], &["std::net::ToSocketAddrs::to_socket_addrs"]),
            Self::Stdio => (&[], &["std::io::stderr", "std::io::stdin", "std::io::stdout"]),
            Self::Time => (&[], &["std::time::Instant::now"]),
            Self::RawText => (&[], &["ctxctl_transcript::parse_line"]),
        };
        let mut functions: BTreeSet<String> = others.iter().map(ToString::to_string).collect();
        for module in modules {
            let found = entry_points(docs, module)?;
            if found.is_empty() {
                return Err(format!("found no functions in rustdoc's pages for std's {module}"));
            }
            functions.extend(found);
        }
        Ok(functions)
    }
}

/// Functions and types in the modules above that touch nothing outside the program.
const HARMLESS: &[&str] = &[
    "std::env::join_paths",
    "std::env::split_paths",
    "std::fs::FileTimes",
    "std::net::IpAddr",
    "std::net::Ipv4Addr",
    "std::net::Ipv6Addr",
    "std::net::SocketAddr",
    "std::net::SocketAddrV4",
    "std::net::SocketAddrV6",
    "std::os::unix::net::SocketAddr",
    "std::path::Path::ends_with",
    "std::path::Path::has_root",
    "std::path::Path::is_absolute",
    "std::path::Path::is_empty",
    "std::path::Path::is_relative",
    "std::path::Path::new",
    "std::path::Path::starts_with",
    "std::path::PathBuf",
    "std::path::is_separator",
    "std::process::Stdio",
];

/// Has rustdoc describe the std that this toolchain links, so the lists follow a toolchain upgrade. It
/// reads the compiled std, so it needs neither its source nor its documentation installed.
fn document_std(dir: &Path) -> Result<(), String> {
    let source = dir.join("lib.rs");
    fs::write(
        &source,
        "#[doc(inline)] pub use std::{env, fs, net, os, path, process};",
    )
    .map_err(|e| e.to_string())?;
    let out = Command::new(Path::new(env!("CARGO")).with_file_name("rustdoc"))
        .args(["--edition=2024", "--crate-name=std_io", "--out-dir"])
        .arg(dir)
        .arg(source)
        .output()
        .map_err(|e| format!("rustdoc: {e}"))?;
    if out.status.success() {
        Ok(())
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
                let starts =
                    |method: &Method| method.takes_no_self() || (ty == "std::path::Path" && method.asks_the_os());
                found.extend(
                    methods(&html()?)
                        .filter(starts)
                        .map(|method| format!("{ty}::{}", method.name)),
                );
            }
            _ => {}
        }
    }
    found.retain(|path| {
        let ty = path.rsplit_once("::").map_or("", |(ty, _)| ty);
        !HARMLESS.contains(&path.as_str()) && !HARMLESS.contains(&ty)
    });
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

    /// Only the operating system fails with an `io::Error`. A yes or no can hide one.
    fn asks_the_os(&self) -> bool {
        let returned = self.signature.split_once("->").map_or("", |(_, returned)| returned);
        returned.starts_with("bool") || (returned.starts_with("Result<") && returned.contains(",Error>"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_crate_keeps_to_its_layer() {
        let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));
        if let Err(problems) = run(root, true) {
            panic!("{problems}");
        }
    }
}
