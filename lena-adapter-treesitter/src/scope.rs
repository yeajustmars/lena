// lena-adapter-treesitter/src/scope.rs

//! What names mean in a TypeScript or JavaScript file: its imports, its exports, and which
//! definition a call refers to because of them.

use std::collections::{HashMap, HashSet};

use tree_sitter::Node;

use crate::{SymbolTable, derive_logical_module, resolve_by_name};

/// File extensions an import may spell out.
const EXTENSIONS: [&str; 8] = ["ts", "tsx", "js", "jsx", "mts", "mjs", "cts", "cjs"];
/// The name a default export goes by.
const DEFAULT: &str = "default";

/// What a call is made on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Receiver {
    /// Nothing: `run()`.
    None,
    /// `this.run()`, inside the class if there is one.
    This(Option<String>),
    /// `cart.run()`.
    Name(String),
    /// Any other expression: `carts[0].run()`.
    Other,
}

/// Where an imported or re-exported name comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    /// A file of the project, as a logical module; it may turn out not to exist.
    File(String),
    /// A package, or another name for a file (`@/api`): the two look the same from here.
    Package,
    /// Part of the runtime: `node:fs`.
    Runtime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Import {
    /// One export, by the name it has in its file.
    One(Source, String),
    /// All exports: `import * as api`.
    All(Source),
}

/// The imports and exports of one file.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    imports: HashMap<String, Import>,
    /// Exported names that differ from the local name, or come from another file.
    exports: HashMap<String, Import>,
    renamed: HashMap<String, String>,
    /// `export * from`.
    export_all: Vec<Source>,
    /// Whether it has any import or export. Files without them share one global scope.
    is_module: bool,
}

/// Whether calls in this language are resolved through imports.
#[must_use]
pub fn follows_imports(lang_tag: &str) -> bool {
    matches!(lang_tag, "typescript" | "javascript")
}

fn text(node: Node<'_>, code: &str) -> String {
    node.utf8_text(code.as_bytes())
        .unwrap_or_default()
        .to_string()
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    node.named_children(&mut node.walk()).collect()
}

/// The file or package a statement imports from, seen from `rel_path`.
///
/// Example: `../api.ts` in `src/ui/main.ts` is the module `src/api`.
fn source_of(statement: Node<'_>, code: &str, rel_path: &str) -> Option<Source> {
    let quoted = text(statement.child_by_field_name("source")?, code);
    let path = quoted.trim_matches(['"', '\'', '`']);
    if path.starts_with("node:") {
        return Some(Source::Runtime);
    }
    if !path.starts_with('.') {
        return Some(Source::Package);
    }
    let normalized = rel_path.replace('\\', "/");
    let mut parts: Vec<&str> = normalized.trim_start_matches("./").split('/').collect();
    parts.pop();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                // Out of the project: nothing there can be known.
                if parts.pop().is_none() {
                    return Some(Source::Runtime);
                }
            }
            _ => parts.push(part),
        }
    }
    let file = parts.join("/");
    let spelled_out = file
        .rsplit_once('.')
        .is_some_and(|(_, ext)| EXTENSIONS.contains(&ext));
    Some(Source::File(if spelled_out {
        derive_logical_module(&file)
    } else {
        file
    }))
}

/// The two names of `a as b`; the same one twice without `as`.
fn names(specifier: Node<'_>, code: &str) -> Option<(String, String)> {
    let name = text(specifier.child_by_field_name("name")?, code);
    let alias = specifier
        .child_by_field_name("alias")
        .map_or_else(|| name.clone(), |a| text(a, code));
    Some((name, alias))
}

impl Scope {
    /// Reads the imports and exports of a file.
    #[must_use]
    pub fn read(root: Node<'_>, code: &str, rel_path: &str) -> Scope {
        let mut scope = Scope::default();
        for statement in children(root) {
            match statement.kind() {
                "import_statement" => {
                    scope.is_module = true;
                    if let Some(source) = source_of(statement, code, rel_path) {
                        scope.read_import(statement, code, &source);
                    }
                }
                "export_statement" => {
                    scope.is_module = true;
                    let source = source_of(statement, code, rel_path);
                    scope.read_export(statement, code, source);
                }
                _ => {}
            }
        }
        scope
    }

    fn read_import(&mut self, statement: Node<'_>, code: &str, source: &Source) {
        let clauses = children(statement)
            .into_iter()
            .filter(|n| n.kind() == "import_clause");
        for part in clauses.flat_map(children) {
            match part.kind() {
                "identifier" => {
                    let import = Import::One(source.clone(), DEFAULT.to_string());
                    self.imports.insert(text(part, code), import);
                }
                "namespace_import" => {
                    for name in children(part) {
                        let import = Import::All(source.clone());
                        self.imports.insert(text(name, code), import);
                    }
                }
                "named_imports" => {
                    for (name, alias) in children(part).iter().filter_map(|n| names(*n, code)) {
                        self.imports
                            .insert(alias, Import::One(source.clone(), name));
                    }
                }
                _ => {}
            }
        }
    }

    fn read_export(&mut self, statement: Node<'_>, code: &str, source: Option<Source>) {
        let parts = children(statement);
        let clause = parts.iter().find(|n| n.kind() == "export_clause");
        if let Some(clause) = clause {
            for (name, alias) in children(*clause).iter().filter_map(|n| names(*n, code)) {
                match &source {
                    Some(from) => {
                        self.exports.insert(alias, Import::One(from.clone(), name));
                    }
                    None => {
                        self.renamed.insert(alias, name);
                    }
                }
            }
            return;
        }
        if let Some(from) = source {
            if let Some(all) = parts.iter().find(|n| n.kind() == "namespace_export") {
                for name in children(*all) {
                    self.exports
                        .insert(text(name, code), Import::All(from.clone()));
                }
            } else {
                self.export_all.push(from);
            }
            return;
        }
        let is_default = statement
            .children(&mut statement.walk())
            .any(|n| n.kind() == DEFAULT);
        if is_default {
            let named = statement
                .child_by_field_name("declaration")
                .and_then(|d| d.child_by_field_name("name"))
                .or_else(|| {
                    statement
                        .child_by_field_name("value")
                        .filter(|v| v.kind() == "identifier")
                });
            if let Some(name) = named {
                self.renamed.insert(DEFAULT.to_string(), text(name, code));
            }
        }
    }
}

/// Finds definitions for the calls of one file.
struct Finder<'a> {
    module: &'a str,
    lang_tag: &'a str,
    table: &'a SymbolTable,
}

impl Finder<'_> {
    /// The definition `path` (a name, or `Class::method`) in a module, if it is there.
    fn defined(&self, module: &str, path: &str) -> Option<String> {
        let fqsn = format!("{}:{module}::{path}", self.lang_tag);
        self.table.fqsns.contains(&fqsn).then_some(fqsn)
    }

    /// What a module exports as `name`, followed to the file that defines it. `inside` is
    /// a method if `name` is a class.
    fn exported(
        &self,
        module: &str,
        name: &str,
        inside: Option<&str>,
        seen: &mut HashSet<(String, String)>,
    ) -> Option<String> {
        if !seen.insert((module.to_string(), name.to_string())) {
            return None;
        }
        let index = format!("{module}/index");
        [module, index.as_str()].into_iter().find_map(|m| {
            let scope = self.table.scopes.get(m);
            let local = scope.and_then(|s| s.renamed.get(name)).map_or(name, |l| l);
            let path = inside.map_or_else(|| local.to_string(), |i| format!("{local}::{i}"));
            if let Some(found) = self.defined(m, &path) {
                return Some(found);
            }
            let scope = scope?;
            let passed_on = scope.exports.get(name).or_else(|| scope.imports.get(local));
            if let Some(Import::One(Source::File(from), original)) = passed_on {
                return self.exported(from, original, inside, seen);
            }
            // `export *` leaves out the default export.
            scope.export_all.iter().find_map(|from| match from {
                Source::File(from) if name != DEFAULT => self.exported(from, name, inside, seen),
                _ => None,
            })
        })
    }

    /// The one method, or function in an object, of that name; one in the same file if there
    /// are several.
    fn method(&self, name: &str) -> Option<String> {
        let all = self.table.global_symbols.get(name)?;
        let methods: Vec<&String> = all
            .iter()
            .filter(|f| self.table.on_objects.contains(*f))
            .collect();
        let here = format!("{}:{}::", self.lang_tag, self.module);
        match methods.as_slice() {
            [one] => Some((*one).clone()),
            many => many
                .iter()
                .find(|f| f.starts_with(&here))
                .map(|f| (*f).clone()),
        }
    }

    /// The only definition of that name in the project.
    fn only(&self, name: &str) -> Option<String> {
        match self.table.global_symbols.get(name)?.as_slice() {
            [one] => Some(one.clone()),
            _ => None,
        }
    }

    fn plain(&self, scope: &Scope, name: &str) -> Option<String> {
        if let Some(found) = self.defined(self.module, name) {
            return Some(found);
        }
        match scope.imports.get(name)? {
            Import::One(Source::File(from), original) => {
                self.exported(from, original, None, &mut HashSet::new())
            }
            Import::One(Source::Package, original) => {
                self.only(if original == DEFAULT { name } else { original })
            }
            Import::One(Source::Runtime, _) | Import::All(_) => None,
        }
    }

    fn on_name(&self, scope: &Scope, object: &str, name: &str) -> Option<String> {
        if let Some(found) = self.defined(self.module, &format!("{object}::{name}")) {
            return Some(found);
        }
        match scope.imports.get(object) {
            Some(Import::All(Source::File(from))) => {
                self.exported(from, name, None, &mut HashSet::new())
            }
            Some(Import::All(Source::Package)) => self.only(name),
            Some(Import::All(Source::Runtime) | Import::One(Source::Runtime, _)) => None,
            Some(Import::One(Source::File(from), class)) => self
                .exported(from, class, Some(name), &mut HashSet::new())
                .or_else(|| self.method(name)),
            Some(Import::One(Source::Package, _)) | None => self.method(name),
        }
    }
}

/// The definition a call refers to, and whether it is outside the project.
///
/// Example: `get()` after `import { get } from './api'` in `src/main.ts` is
/// `typescript:src/api::get`, however many other files define a `get`.
#[must_use]
pub fn resolve(
    name: &str,
    receiver: &Receiver,
    module: &str,
    lang_tag: &str,
    table: &SymbolTable,
) -> (String, bool) {
    let Some(scope) = table.scopes.get(module).filter(|s| s.is_module) else {
        return resolve_by_name(name, module, lang_tag, table);
    };
    let finder = Finder {
        module,
        lang_tag,
        table,
    };
    let found = match receiver {
        Receiver::None => finder.plain(scope, name),
        Receiver::This(class) => class
            .as_ref()
            .and_then(|c| finder.defined(module, &format!("{c}::{name}")))
            .or_else(|| finder.method(name)),
        Receiver::Name(object) => finder.on_name(scope, object, name),
        Receiver::Other => finder.method(name),
    };
    found.map_or_else(
        || (format!("{lang_tag}:external::{name}"), true),
        |fqsn| (fqsn, false),
    )
}
