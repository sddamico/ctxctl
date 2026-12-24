//! What each crate may depend on, and what it may not do itself.
//!
//! The dependency rules are read from Cargo, and `api.rs` reads what `ctxctl-app` lets its callers see. The
//! rest become each crate's `clippy.toml`, which clippy reads in place of the root's.

mod api;
mod std_functions;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

use std_functions::{StdFunctions, Toolchain};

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
    /// Reading redacted text as a plain string, which can then reach a model without its frame.
    UnframedText,
    /// Building text out of parts.
    Wording,
}

const TAKE_IT: &str = "this crate is pure; take the value as an argument";
const NO_IO: &str = "the frontend does no I/O of its own; call `ctxctl-app`";
const FRONTEND_ONLY: &str = "the frontend owns stdin, stdout and stderr; take or return the value";
const REDACTED_ONLY: &str = "text leaves `ctxctl-store` redacted; read it through the archive";
const FRAMED_ONLY: &str = "only a `Framed` tells the model that this text is untrusted; make one in `mcp/frame.rs`";
const TYPED_ONLY: &str = "the frontend words what people and models read; return a type, or an error with a `thiserror` \
                          message. For a path or a key, `#[expect]` this";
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
        uses: &["serde", "thiserror"],
        tests_use: &["proptest", "serde_json"],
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
            (Effect::Wording, TYPED_ONLY),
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
        tests_use: &["proptest", "tempfile", "tiny_http"],
        known_crossings: &[],
        denies: &[
            (Effect::Files, NO_IO),
            (Effect::Env, NO_IO),
            (Effect::Processes, NO_IO),
            (Effect::Network, NO_IO),
            (Effect::RawText, REDACTED_ONLY),
            (Effect::UnframedText, FRAMED_ONLY),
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
            "syn",
            "tempfile",
            "toml",
        ],
        tests_use: &[],
        known_crossings: &[],
        denies: &[],
        except: &[],
    },
];

/// The backend's only entry, and the one crate below it whose types its callers can use too.
const BACKEND: &str = "ctxctl-app";
const SHARED_TYPES: &str = "ctxctl-domain";

/// Checks what the crates depend on, and writes or checks the list of std's functions and the crates'
/// `clippy.toml` files that are made from it.
pub fn run(root: &Path, check: bool) -> Result<(), String> {
    let packages = workspace_packages(root)?;
    let mut problems = Vec::new();
    for package in &packages {
        match LAYERS.iter().find(|layer| layer.name == package.name) {
            Some(layer) => {
                problems.extend(package.problems(layer));
                if layer.name == BACKEND {
                    let internal: Vec<&str> = layer.uses.iter().copied().filter(|p| *p != SHARED_TYPES).collect();
                    problems.extend(api::problems(&root.join(&package.dir).join("src"), &internal)?);
                }
            }
            None => problems.push(format!("{} has no entry in LAYERS (xtask/src/layers.rs)", package.name)),
        }
    }
    for layer in LAYERS {
        if !packages.iter().any(|package| package.name == layer.name) {
            problems.push(format!("LAYERS names {}, which is not in the workspace", layer.name));
        }
    }
    let pinned = Toolchain::pinned(root)?;
    let std = if check {
        StdFunctions::read(root)?
    } else {
        StdFunctions::document(&pinned)?
    };
    if std.toolchain != pinned {
        return Err(format!(
            "std's functions come from {:?}, but rust-toolchain.toml pins {pinned:?}: run `cargo run -p xtask -- \
             layers` with the pinned toolchain",
            std.toolchain
        ));
    }
    let mut files = clippy_files(root, &packages, &std)?;
    files.insert(std_functions::FILE.to_string(), std.to_json());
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
    manifest: toml::Table,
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
        let lints = self.manifest.get("lints").and_then(|lints| lints.get("workspace"));
        if lints.and_then(toml::Value::as_bool) != Some(true) {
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
    let manifest = fs::read_to_string(manifest_path).map_err(|e| format!("{}: {e}", manifest_path.display()))?;
    let dependencies = package.get("dependencies").and_then(Value::as_array);
    Ok(Package {
        name: field(package, "name")?.to_string(),
        dir: dir.strip_prefix(root).unwrap_or(dir).to_string_lossy().into_owned(),
        manifest: manifest
            .parse()
            .map_err(|e| format!("{}: {e}", manifest_path.display()))?,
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
    text.ok_or_else(|| format!("no `{name}` in the JSON"))
}

/// The `clippy.toml` of each crate that has a layer's limits: the root's settings, then what the layer denies.
fn clippy_files(root: &Path, packages: &[Package], std: &StdFunctions) -> Result<BTreeMap<String, String>, String> {
    let settings = fs::read_to_string(root.join("clippy.toml")).map_err(|e| format!("clippy.toml: {e}"))?;
    let settings = settings
        .trim_end()
        .strip_suffix(']')
        .ok_or("the root clippy.toml must end with its disallowed-methods list")?;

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
             {settings}{}]\n",
            layer.denied(|effect| effect.functions(std))
        );
        let macros = layer.denied(Effect::macros);
        if !macros.is_empty() {
            text.push_str(&format!("disallowed-macros = [\n{macros}]\n"));
        }
        files.insert(format!("{}/clippy.toml", package.dir), text);
    }
    Ok(files)
}

impl Layer {
    /// The entries of a clippy list, for what `paths` says each denied effect needs.
    fn denied(&self, paths: impl Fn(&Effect) -> BTreeSet<String>) -> String {
        let entries = self.denies.iter().flat_map(|(effect, reason)| {
            paths(effect)
                .into_iter()
                .filter(|path| !self.except.contains(&path.as_str()))
                .map(move |path| format!("    {{ path = \"{path}\", reason = \"{reason}\" }},\n"))
        });
        entries.collect()
    }
}

impl Effect {
    /// The functions that a program needs to have this effect. A file, a process or a socket comes
    /// from one of these, so what can be done with it afterwards isn't listed.
    fn functions(&self, std: &StdFunctions) -> BTreeSet<String> {
        let (modules, others): (&[&str], &[&str]) = match self {
            Self::Files => (&["fs", "path", "os/unix/fs"], YES_OR_NO_ABOUT_A_FILE),
            Self::Env => (&["env"], &[]),
            Self::Processes => (&["process", "os/unix/process"], &[]),
            Self::Network => (&["net", "os/unix/net"], &["std::net::ToSocketAddrs::to_socket_addrs"]),
            Self::Stdio => (&[], &["std::io::stderr", "std::io::stdin", "std::io::stdout"]),
            Self::Time => (&[], &["std::time::Instant::now"]),
            Self::RawText => (&[], &["ctxctl_transcript::parse_line"]),
            Self::UnframedText => (
                &[],
                &[
                    "ctxctl_domain::RedactedText::as_str",
                    "ctxctl_domain::RedactedText::into_inner",
                ],
            ),
            // What `write!` calls on a `String`. The macro itself can't be denied, because `thiserror` uses it.
            Self::Wording => (&[], &["std::fmt::Write::write_fmt"]),
        };
        let is_harmless = |path: &str| {
            let ty = path.rsplit_once("::").map_or("", |(ty, _)| ty);
            HARMLESS.contains(&path) || HARMLESS.contains(&ty)
        };
        let from_std = modules.iter().flat_map(|module| std.in_module(module));
        from_std
            .filter(|path| !is_harmless(path))
            .cloned()
            .chain(others.iter().map(ToString::to_string))
            .collect()
    }

    fn macros(&self) -> BTreeSet<String> {
        let macros: &[&str] = match self {
            Self::Wording => &["std::format"],
            Self::Files
            | Self::Env
            | Self::Processes
            | Self::Network
            | Self::Stdio
            | Self::Time
            | Self::RawText
            | Self::UnframedText => &[],
        };
        macros.iter().map(ToString::to_string).collect()
    }
}

/// The methods of `Path` that ask the operating system and hide its error in a `bool`. The list of std's
/// functions leaves them out, because their signatures are those of `is_absolute` and `has_root`.
const YES_OR_NO_ABOUT_A_FILE: &[&str] = &[
    "std::path::Path::exists",
    "std::path::Path::is_dir",
    "std::path::Path::is_file",
    "std::path::Path::is_symlink",
];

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
    "std::path::Path::new",
    "std::path::PathBuf",
    "std::path::is_separator",
    "std::process::Stdio",
];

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
