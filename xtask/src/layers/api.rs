//! What `ctxctl-app`'s public signatures may name.
//!
//! The crates that call it can't depend on the store or the parsers, so a type of theirs in a signature is one
//! that no caller can use, and untyped JSON is one that no caller can check. A macro's output isn't read.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use syn::visit::{self, Visit};
use syn::{Attribute, Ident, ImplItem, Item, Type, UseTree, Visibility};

/// `crate::session::BoundSession` is `["crate", "session", "BoundSession"]`.
type Name = Vec<String>;

/// The public signatures in `src` that name a type from one of the `internal` packages, or borrow a session.
pub fn problems(src: &Path, internal: &[&str]) -> Result<Vec<String>, String> {
    let mut modules = Vec::new();
    read_modules(src, vec!["crate".into()], parse(&[src.join("lib.rs")])?, &mut modules)?;

    let mut names = Names {
        internal: internal.iter().map(|package| package.replace('-', "_")).collect(),
        modules: modules.iter().map(|module| module.name.clone()).collect(),
        stand_for: BTreeMap::new(),
    };
    let mut problems = Vec::new();
    for module in &modules {
        for (name, target) in module.items.iter().flat_map(other_names) {
            if name == "*" {
                let glob = target.join("::");
                problems.push(format!(
                    "ctxctl-app imports `{glob}::*`: name each import, so its source shows"
                ));
            } else if target != [name.as_str()] {
                names
                    .stand_for
                    .entry(child(&module.name, &name))
                    .or_default()
                    .push(target);
            }
        }
    }
    for module in &modules {
        let mut signatures = Signatures {
            names: &names,
            module: &module.name,
            of: module.name.clone(),
            problems: &mut problems,
        };
        module.items.iter().for_each(|item| signatures.visit_item(item));
    }
    Ok(problems)
}

struct Module {
    name: Name,
    /// Without those that only tests have.
    items: Vec<Item>,
}

/// Adds a module and those in it. `dir` is where the files of those in it are.
fn read_modules(dir: &Path, name: Name, mut items: Vec<Item>, found: &mut Vec<Module>) -> Result<(), String> {
    items.retain(|item| !parts(item).attributes.iter().any(is_cfg_test));
    for item in &items {
        if let Item::Mod(module) = item {
            let ident = module.ident.to_string();
            let dir = dir.join(&ident);
            let items = match &module.content {
                Some((_, items)) => items.clone(),
                None => parse(&[dir.with_extension("rs"), dir.join("mod.rs")])?,
            };
            read_modules(&dir, child(&name, &ident), items, found)?;
        }
    }
    found.push(Module { name, items });
    Ok(())
}

/// The items of the first of these files that exists.
fn parse(files: &[PathBuf]) -> Result<Vec<Item>, String> {
    let file = files.iter().find(|file| file.exists());
    let file = file.ok_or_else(|| format!("no file for a module: {files:?}"))?;
    let text = fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let parsed = syn::parse_file(&text).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(parsed.items)
}

struct Parts<'a> {
    attributes: &'a [Attribute],
    visibility: Option<&'a Visibility>,
    name: Option<&'a Ident>,
}

fn parts(item: &Item) -> Parts<'_> {
    let (attributes, visibility, name): (&[Attribute], _, _) = match item {
        Item::Const(item) => (&item.attrs, Some(&item.vis), Some(&item.ident)),
        Item::Enum(item) => (&item.attrs, Some(&item.vis), Some(&item.ident)),
        Item::ExternCrate(item) => (&item.attrs, Some(&item.vis), Some(&item.ident)),
        Item::Fn(item) => (&item.attrs, Some(&item.vis), Some(&item.sig.ident)),
        Item::ForeignMod(item) => (&item.attrs, None, None),
        Item::Impl(item) => (&item.attrs, None, None),
        Item::Macro(item) => (&item.attrs, None, item.ident.as_ref()),
        Item::Mod(item) => (&item.attrs, Some(&item.vis), Some(&item.ident)),
        Item::Static(item) => (&item.attrs, Some(&item.vis), Some(&item.ident)),
        Item::Struct(item) => (&item.attrs, Some(&item.vis), Some(&item.ident)),
        Item::Trait(item) => (&item.attrs, Some(&item.vis), Some(&item.ident)),
        Item::TraitAlias(item) => (&item.attrs, Some(&item.vis), Some(&item.ident)),
        Item::Type(item) => (&item.attrs, Some(&item.vis), Some(&item.ident)),
        Item::Union(item) => (&item.attrs, Some(&item.vis), Some(&item.ident)),
        Item::Use(item) => (&item.attrs, Some(&item.vis), None),
        Item::Verbatim(_) | _ => (&[], None, None),
    };
    Parts {
        attributes,
        visibility,
        name,
    }
}

fn is_public(visibility: &Visibility) -> bool {
    matches!(visibility, Visibility::Public(_))
}

fn child(module: &[String], name: &str) -> Name {
    [module, &[name.to_string()]].concat()
}

fn is_cfg_test(attribute: &Attribute) -> bool {
    attribute.path().is_ident("cfg")
        && attribute
            .parse_args::<syn::Path>()
            .is_ok_and(|cfg| cfg.is_ident("test"))
}

/// Names that an item gives to something else: an import's, or a type alias's for each type in it.
fn other_names(item: &Item) -> Vec<(String, Name)> {
    let mut names = Vec::new();
    if let Item::Use(import) = item {
        add_imports(&import.tree, &[], &mut names);
    } else if let Item::ExternCrate(import) = item {
        let name = import.rename.as_ref().map_or(&import.ident, |(_, name)| name);
        names.push((name.to_string(), vec![import.ident.to_string()]));
    } else if let Item::Type(alias) = item {
        let mut paths = Paths(Vec::new());
        paths.visit_type(&alias.ty);
        names.extend(paths.0.into_iter().map(|path| (alias.ident.to_string(), path)));
    }
    names
}

fn add_imports(tree: &UseTree, prefix: &[String], names: &mut Vec<(String, Name)>) {
    // `use a::b::{self}` imports `a::b`.
    let path_to = |ident: &Ident| {
        if ident == "self" {
            prefix.to_vec()
        } else {
            child(prefix, &ident.to_string())
        }
    };
    match tree {
        UseTree::Path(path) => add_imports(&path.tree, &child(prefix, &path.ident.to_string()), names),
        UseTree::Name(import) => {
            let path = path_to(&import.ident);
            names.extend(path.last().cloned().map(|name| (name, path)));
        }
        UseTree::Rename(import) => names.push((import.rename.to_string(), path_to(&import.ident))),
        UseTree::Glob(_) => names.push(("*".into(), prefix.to_vec())),
        UseTree::Group(group) => group.items.iter().for_each(|tree| add_imports(tree, prefix, names)),
    }
}

struct Paths(Vec<Name>);

impl Visit<'_> for Paths {
    fn visit_path(&mut self, path: &syn::Path) {
        self.0.push(segments(path));
        visit::visit_path(self, path);
    }
}

fn segments(path: &syn::Path) -> Name {
    path.segments.iter().map(|segment| segment.ident.to_string()).collect()
}

struct Names {
    internal: BTreeSet<String>,
    modules: BTreeSet<Name>,
    stand_for: BTreeMap<Name, Vec<Name>>,
}

impl Names {
    /// The internal package that a path in `module` leads to, through any imports and aliases on the way.
    fn internal_source(&self, mut module: &[String], mut path: &[String]) -> Option<&str> {
        while let Some((first, rest)) = path.split_first() {
            module = match first.as_str() {
                "crate" => module.get(..1)?,
                "super" => module.split_last()?.1,
                "self" => module,
                _ => break,
            };
            path = rest;
        }
        let full = [module, path].concat();
        for end in module.len()..full.len() {
            let (parent, rest) = full.split_at(end);
            let (name, rest) = rest.split_first()?;
            let name = child(parent, name);
            // `use diagnose::diagnose` gives a function the name of the module it is in.
            if !rest.is_empty() && self.modules.contains(&name) {
                continue;
            }
            if let Some(targets) = self.stand_for.get(&name) {
                let mut targets = targets.iter().map(|target| [target, rest].concat());
                return targets.find_map(|target| self.internal_source(parent, &target));
            }
        }
        self.internal.get(path.first()?).map(String::as_str)
    }
}

/// Goes through the parts of a module that other crates can see.
struct Signatures<'a> {
    names: &'a Names,
    module: &'a [String],
    /// Whose signature this is.
    of: Name,
    problems: &'a mut Vec<String>,
}

impl Signatures<'_> {
    fn check(&mut self, path: &[String]) {
        if let Some(package) = self.names.internal_source(self.module, path) {
            self.problems.push(format!(
                "ctxctl-app's public `{}` names `{}` from `{package}`: use a type of its own or of `ctxctl-domain`",
                self.of.join("::"),
                path.join("::"),
            ));
        }
    }
}

impl<'a> Visit<'a> for Signatures<'_> {
    fn visit_item(&mut self, item: &'a Item) {
        // The modules in this one are visited by themselves.
        let parts = parts(item);
        if matches!(item, Item::Mod(_)) || parts.visibility.is_some_and(|visibility| !is_public(visibility)) {
            return;
        }
        if matches!(item, Item::Use(_) | Item::ExternCrate(_)) {
            for (name, target) in other_names(item) {
                self.of = child(self.module, &name);
                self.check(&target);
            }
            return;
        }
        if let Some(name) = parts.name {
            self.of = child(self.module, &name.to_string());
        }
        visit::visit_item(self, item);
    }

    fn visit_item_struct(&mut self, item: &'a syn::ItemStruct) {
        self.visit_generics(&item.generics);
        let fields = item.fields.iter().filter(|field| is_public(&field.vis));
        fields.for_each(|field| self.visit_type(&field.ty));
    }

    fn visit_item_impl(&mut self, item: &'a syn::ItemImpl) {
        let mut paths = Paths(Vec::new());
        paths.visit_type(&item.self_ty);
        let owner = [self.module, paths.0.first().map_or(&[], Vec::as_slice)].concat();
        for member in &item.items {
            // A trait decides the rest of what its impl says.
            if let ImplItem::Type(ty) = member {
                self.of = child(&owner, &ty.ident.to_string());
                self.visit_type(&ty.ty);
            } else if let ImplItem::Fn(function) = member
                && is_public(&function.vis)
            {
                self.of = child(&owner, &function.sig.ident.to_string());
                self.visit_signature(&function.sig);
            } else if let ImplItem::Const(constant) = member
                && is_public(&constant.vis)
            {
                self.of = child(&owner, &constant.ident.to_string());
                self.visit_type(&constant.ty);
            }
        }
    }

    fn visit_path(&mut self, path: &'a syn::Path) {
        self.check(&segments(path));
        visit::visit_path(self, path);
    }

    fn visit_type_reference(&mut self, reference: &'a syn::TypeReference) {
        if let Type::Path(ty) = &*reference.elem
            && ty
                .path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "BoundSession")
        {
            self.problems.push(format!(
                "ctxctl-app's public `{}` borrows a `BoundSession`: take it by value, so that a handler can't run two \
                 use cases on one",
                self.of.join("::"),
            ));
        }
        visit::visit_type_reference(self, reference);
    }

    // Not part of a signature.
    fn visit_attribute(&mut self, _: &'a Attribute) {}
    fn visit_block(&mut self, _: &'a syn::Block) {}
    fn visit_expr(&mut self, _: &'a syn::Expr) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The problems of an app whose files are these.
    fn problems_of(files: &[(&str, &str)]) -> Vec<String> {
        let src = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = src.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        problems(src.path(), &["ctxctl-store", "serde_json"]).unwrap()
    }

    #[test]
    fn an_internal_type_is_found_wherever_a_signature_names_it() {
        for (signature, of) in [
            ("pub fn f(_: ctxctl_store::Row) {}", "crate::f"),
            ("use ctxctl_store::Row; pub fn f() -> Vec<Option<Row>> {}", "crate::f"),
            ("use ctxctl_store::{Row as Mine}; pub fn f(_: &Mine) {}", "crate::f"),
            ("use ctxctl_store as s; pub fn f(_: s::Row) {}", "crate::f"),
            ("use serde_json::{self, Value}; pub fn f(_: Value) {}", "crate::f"),
            ("extern crate serde_json as j; pub fn f(_: j::Value) {}", "crate::f"),
            ("pub fn f(_: impl Iterator<Item = ctxctl_store::Row>) {}", "crate::f"),
            ("pub fn f<T>() where T: ctxctl_store::Read {}", "crate::f"),
            ("type Rows = Vec<ctxctl_store::Row>; pub fn f() -> Rows {}", "crate::f"),
            ("pub type Rows = Vec<ctxctl_store::Row>;", "crate::Rows"),
            ("pub use ctxctl_store::{Row as Mine};", "crate::Mine"),
            ("use ctxctl_store::Row; pub use Row as Mine;", "crate::Mine"),
            ("pub struct S { a: u8, pub b: ctxctl_store::Row }", "crate::S"),
            ("pub enum E { A, B(#[source] ctxctl_store::Row) }", "crate::E"),
            ("pub trait T { fn f(&self) -> ctxctl_store::Row; }", "crate::T"),
            (
                "struct S; impl S { pub fn f(&self) -> ctxctl_store::Row {} }",
                "crate::S::f",
            ),
            (
                "struct S; impl Iterator for S { type Item = ctxctl_store::Row; }",
                "crate::S::Item",
            ),
            ("pub const C: Option<ctxctl_store::Row> = None;", "crate::C"),
            (
                "mod m { use super::Row; pub fn f(_: Row) {} } use ctxctl_store::Row;",
                "crate::m::f",
            ),
        ] {
            let found = problems_of(&[("lib.rs", signature)]);
            assert_eq!(found.len(), 1, "{signature}: {found:?}");
            assert!(found[0].contains(&format!("`{of}` names")), "{signature}: {found:?}");
        }
    }

    #[test]
    fn an_import_is_followed_from_file_to_file() {
        let found = problems_of(&[
            ("lib.rs", "mod a; mod b; pub use b::b;"),
            ("a.rs", "pub(crate) use ctxctl_store::Row as Mine;"),
            ("b/mod.rs", "mod c; pub fn b() {}"),
            (
                "b/c.rs",
                "use crate::a::{self, Mine}; pub fn f(_: Mine) {} pub fn g(_: a::Mine) {}",
            ),
        ]);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found.iter().all(|problem| problem.contains("`crate::b::c::")),
            "{found:?}"
        );
    }

    #[test]
    fn what_other_crates_cannot_see_may_name_anything() {
        let found = problems_of(&[(
            "lib.rs",
            "use ctxctl_store::Row;
            pub struct S(Row);
            pub(crate) fn f(_: Row) {}
            impl S { fn g(_: Row) {} pub(crate) fn h(_: Row) {} pub fn i() { let _: Row; } }
            impl From<Row> for S { fn from(row: Row) -> Self {} }
            #[cfg(test)] mod tests { use super::*; pub fn j(_: Row) {} }",
        )]);
        assert_eq!(found, [""; 0]);
    }

    #[test]
    fn a_glob_and_a_borrowed_session_are_problems() {
        let found = problems_of(&[(
            "lib.rs",
            "use ctxctl_store::*; impl CtxApp { pub fn read(&self, session: &BoundSession) {} }",
        )]);
        assert!(found[0].contains("`ctxctl_store::*`"), "{found:?}");
        assert!(found[1].contains("`crate::CtxApp::read` borrows"), "{found:?}");
        assert_eq!(found.len(), 2, "{found:?}");
    }
}
