//! Tree-sitter language registry and code-outline extraction.
//!
//! syntect (see [`crate::highlight`]) handles syntax *highlighting*; this module
//! adds tree-sitter *alongside* it, purely for STRUCTURE — a parse tree syntect
//! can't give. A file's extension maps to a grammar plus a hand-written
//! `@definition.<kind>` query (functions / classes / structs / …). Running the
//! query over the file's head text yields a flat [`OutlineItem`] list the
//! outline overlay renders and jumps from.
//!
//! The five supported languages (rust, python, javascript, typescript, go) are
//! C-compiled grammar crates; the set is kept small on purpose to bound build
//! time and binary size.

use std::path::Path;

use tree_sitter::{Language, Parser, Query, QueryCursor, StreamingIterator as _};

/// The kind of a definition surfaced in the outline. Derived from the capture
/// name suffix (`@definition.function` → [`OutlineKind::Function`]); an
/// unrecognised suffix falls back to [`OutlineKind::Other`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OutlineKind {
    Function,
    Method,
    Class,
    Struct,
    Enum,
    Trait,
    Interface,
    Impl,
    Module,
    Constant,
    Type,
    Other,
}

impl OutlineKind {
    /// Map a `@definition.<suffix>` capture name's suffix to a kind.
    fn from_suffix(suffix: &str) -> Self {
        match suffix {
            "function" => OutlineKind::Function,
            "method" => OutlineKind::Method,
            "class" => OutlineKind::Class,
            "struct" => OutlineKind::Struct,
            "enum" => OutlineKind::Enum,
            "trait" => OutlineKind::Trait,
            "interface" => OutlineKind::Interface,
            "impl" => OutlineKind::Impl,
            "module" => OutlineKind::Module,
            "constant" => OutlineKind::Constant,
            "type" => OutlineKind::Type,
            _ => OutlineKind::Other,
        }
    }

    /// A short, fixed-width-ish label shown in the outline gutter.
    pub(crate) fn label(self) -> &'static str {
        match self {
            OutlineKind::Function => "fn",
            OutlineKind::Method => "fn",
            OutlineKind::Class => "class",
            OutlineKind::Struct => "struct",
            OutlineKind::Enum => "enum",
            OutlineKind::Trait => "trait",
            OutlineKind::Interface => "iface",
            OutlineKind::Impl => "impl",
            OutlineKind::Module => "mod",
            OutlineKind::Constant => "const",
            OutlineKind::Type => "type",
            OutlineKind::Other => "def",
        }
    }
}

/// One symbol in a file's outline: its display name, its kind, and the 0-based
/// line (the defining node's start row) the outline jumps to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OutlineItem {
    pub(crate) name: String,
    pub(crate) kind: OutlineKind,
    /// 0-based start row of the definition node, for line→display-row mapping.
    pub(crate) line: usize,
}

/// A supported language: its tree-sitter grammar and the `@name` /
/// `@definition.<kind>` query that locates top-level definitions.
struct LanguageSpec {
    language: fn() -> Language,
    query: &'static str,
}

/// Resolve a file path to its [`LanguageSpec`] by extension, or `None` for an
/// unsupported / extension-less path.
fn spec_for_path(path: &Path) -> Option<&'static LanguageSpec> {
    let ext = path.extension().and_then(|e| e.to_str())?;
    let spec = match ext {
        "rs" => &RUST,
        "py" | "pyi" => &PYTHON,
        "js" | "jsx" | "mjs" | "cjs" => &JAVASCRIPT,
        "ts" => &TYPESCRIPT,
        "tsx" => &TSX,
        "go" => &GO,
        _ => return None,
    };
    Some(spec)
}

/// Whether `path`'s extension maps to a supported grammar.
pub(crate) fn is_supported_path(path: &Path) -> bool {
    spec_for_path(path).is_some()
}

/// Extract the code outline for `source` given its file `path`. Returns an
/// empty vec for unsupported languages, parse failures, or files with no
/// definitions — callers treat "no outline" uniformly.
///
/// Pure and side-effect-free: it builds a fresh parser/query per call (cheap
/// relative to the diff build) so it is trivially testable and thread-safe.
pub(crate) fn extract_outline(path: &Path, source: &str) -> Vec<OutlineItem> {
    let Some(spec) = spec_for_path(path) else {
        return Vec::new();
    };
    let language = (spec.language)();

    let Ok(query) = Query::new(&language, spec.query) else {
        return Vec::new();
    };

    let mut parser = Parser::new();
    if parser.set_language(&language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };

    let bytes = source.as_bytes();
    let capture_names = query.capture_names();
    let mut items = Vec::new();

    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&query, tree.root_node(), bytes);
    while let Some(m) = matches.next() {
        // Each match carries a `@name` capture (the identifier) and a
        // `@definition.<kind>` capture (the whole node). The kind comes from
        // the definition capture's suffix; the name + jump line from `@name`.
        let mut name: Option<String> = None;
        let mut kind: Option<OutlineKind> = None;
        let mut line: Option<usize> = None;

        for capture in m.captures {
            let capture_name = capture_names[capture.index as usize];
            if capture_name == "name" {
                if let Ok(text) = capture.node.utf8_text(bytes) {
                    name = Some(text.to_string());
                    // Default the jump line to the name node; overridden by the
                    // definition node below when present (a definition spanning
                    // decorators/attributes starts earlier, but the name row is
                    // the readable target).
                    line.get_or_insert(capture.node.start_position().row);
                }
            } else if let Some(suffix) = capture_name.strip_prefix("definition.") {
                kind = Some(OutlineKind::from_suffix(suffix));
                line = Some(capture.node.start_position().row);
            }
        }

        if let (Some(name), Some(kind), Some(line)) = (name, kind, line) {
            items.push(OutlineItem { name, kind, line });
        }
    }

    // Query matches arrive in node order but nesting can interleave; sort by
    // line so the outline reads top-to-bottom and binary jumps stay monotone.
    // A node can match two rules (e.g. Go's specific `struct` rule and the
    // generic `type` catch-all) — collapse same-line/same-name duplicates,
    // keeping the more specific kind (anything over the generic `Type`/`Other`).
    items.sort_by_key(|item| item.line);
    items.dedup_by(|a, b| {
        if a.line == b.line && a.name == b.name {
            // `a` is the later element (dedup keeps `b`, the earlier one).
            if matches!(b.kind, OutlineKind::Type | OutlineKind::Other)
                && !matches!(a.kind, OutlineKind::Type | OutlineKind::Other)
            {
                b.kind = a.kind;
            }
            true
        } else {
            false
        }
    });
    items
}

// --- Language registry --------------------------------------------------------
//
// Each query captures the defining node as `@definition.<kind>` and the symbol
// identifier as `@name`. Queries are deliberately shallow (top-level + one
// level of nesting where it reads well, e.g. methods in impls/classes) so the
// outline is a navigable table of contents, not a full AST dump.

const RUST: LanguageSpec = LanguageSpec {
    language: || tree_sitter_rust::LANGUAGE.into(),
    query: r#"
(function_item name: (identifier) @name) @definition.function
(struct_item name: (type_identifier) @name) @definition.struct
(enum_item name: (type_identifier) @name) @definition.enum
(trait_item name: (type_identifier) @name) @definition.trait
(mod_item name: (identifier) @name) @definition.module
(impl_item type: (type_identifier) @name) @definition.impl
(const_item name: (identifier) @name) @definition.constant
(static_item name: (identifier) @name) @definition.constant
(type_item name: (type_identifier) @name) @definition.type
(macro_definition name: (identifier) @name) @definition.function
"#,
};

const PYTHON: LanguageSpec = LanguageSpec {
    language: || tree_sitter_python::LANGUAGE.into(),
    query: r#"
(function_definition name: (identifier) @name) @definition.function
(class_definition name: (identifier) @name) @definition.class
"#,
};

const JAVASCRIPT: LanguageSpec = LanguageSpec {
    language: || tree_sitter_javascript::LANGUAGE.into(),
    query: r#"
(function_declaration name: (identifier) @name) @definition.function
(generator_function_declaration name: (identifier) @name) @definition.function
(class_declaration name: (identifier) @name) @definition.class
(method_definition name: (property_identifier) @name) @definition.method
(variable_declarator name: (identifier) @name value: (arrow_function)) @definition.function
"#,
};

const TYPESCRIPT: LanguageSpec = LanguageSpec {
    language: || tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
    query: TS_QUERY,
};

const TSX: LanguageSpec = LanguageSpec {
    language: || tree_sitter_typescript::LANGUAGE_TSX.into(),
    query: TS_QUERY,
};

const TS_QUERY: &str = r#"
(function_declaration name: (identifier) @name) @definition.function
(class_declaration name: (type_identifier) @name) @definition.class
(interface_declaration name: (type_identifier) @name) @definition.interface
(type_alias_declaration name: (type_identifier) @name) @definition.type
(enum_declaration name: (identifier) @name) @definition.enum
(method_definition name: (property_identifier) @name) @definition.method
(variable_declarator name: (identifier) @name value: (arrow_function)) @definition.function
(internal_module name: (identifier) @name) @definition.module
"#;

const GO: LanguageSpec = LanguageSpec {
    language: || tree_sitter_go::LANGUAGE.into(),
    query: r#"
(function_declaration name: (identifier) @name) @definition.function
(method_declaration name: (field_identifier) @name) @definition.method
(type_declaration (type_spec name: (type_identifier) @name type: (struct_type))) @definition.struct
(type_declaration (type_spec name: (type_identifier) @name type: (interface_type))) @definition.interface
(type_declaration (type_spec name: (type_identifier) @name)) @definition.type
"#,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn names(items: &[OutlineItem]) -> Vec<&str> {
        items.iter().map(|i| i.name.as_str()).collect()
    }

    #[test]
    fn unsupported_extension_yields_empty() {
        assert!(extract_outline(Path::new("notes.txt"), "hello").is_empty());
        assert!(extract_outline(Path::new("Makefile"), "all:").is_empty());
    }

    #[test]
    fn rust_outline_lists_definitions_in_order() {
        let src = "\
struct Point {
    x: i32,
}

enum Shape {
    Circle,
}

fn area() -> i32 {
    0
}

impl Point {
    fn origin() -> Point {
        Point { x: 0 }
    }
}
";
        let items = extract_outline(Path::new("geo.rs"), src);
        assert_eq!(names(&items), ["Point", "Shape", "area", "Point", "origin"]);
        assert_eq!(items[0].kind, OutlineKind::Struct);
        assert_eq!(items[0].line, 0);
        assert_eq!(items[1].kind, OutlineKind::Enum);
        assert_eq!(items[2].kind, OutlineKind::Function);
        assert_eq!(items[2].line, 8);
        assert_eq!(items[3].kind, OutlineKind::Impl);
        // tree-sitter-rust models a method body as a plain `function_item`, so
        // it surfaces as a Function (there is no distinct method node).
        assert_eq!(items[4].kind, OutlineKind::Function);
    }

    #[test]
    fn python_outline_lists_classes_and_functions() {
        let src = "\
def top_level():
    pass


class Widget:
    def render(self):
        return 1
";
        let items = extract_outline(Path::new("ui.py"), src);
        assert_eq!(names(&items), ["top_level", "Widget", "render"]);
        assert_eq!(items[0].kind, OutlineKind::Function);
        assert_eq!(items[1].kind, OutlineKind::Class);
        assert_eq!(items[2].kind, OutlineKind::Function);
        assert_eq!(items[1].line, 4);
    }

    #[test]
    fn javascript_outline_includes_arrow_and_class() {
        let src = "\
function greet() {}
const add = (a, b) => a + b;
class Box {
  open() {}
}
";
        let items = extract_outline(Path::new("app.js"), src);
        assert!(names(&items).contains(&"greet"));
        assert!(names(&items).contains(&"add"));
        assert!(names(&items).contains(&"Box"));
        assert!(names(&items).contains(&"open"));
    }

    #[test]
    fn typescript_outline_includes_interface_and_type() {
        let src = "\
interface Named {
  name: string;
}

type Id = number;

function build(): Named {
  return { name: '' };
}
";
        let items = extract_outline(Path::new("model.ts"), src);
        assert!(names(&items).contains(&"Named"));
        assert!(names(&items).contains(&"Id"));
        assert!(names(&items).contains(&"build"));
        let named = items.iter().find(|i| i.name == "Named").unwrap();
        assert_eq!(named.kind, OutlineKind::Interface);
    }

    #[test]
    fn tsx_extension_parses() {
        let src = "\
export function App() {
  return null;
}
";
        let items = extract_outline(Path::new("App.tsx"), src);
        assert!(names(&items).contains(&"App"));
    }

    #[test]
    fn go_outline_includes_func_struct_and_method() {
        let src = "\
package main

type Server struct {
	port int
}

func New() *Server {
	return &Server{}
}

func (s *Server) Start() {
}
";
        let items = extract_outline(Path::new("server.go"), src);
        assert!(names(&items).contains(&"Server"));
        assert!(names(&items).contains(&"New"));
        assert!(names(&items).contains(&"Start"));
        let server = items.iter().find(|i| i.name == "Server").unwrap();
        assert_eq!(server.kind, OutlineKind::Struct);
    }

    #[test]
    fn empty_source_yields_empty_outline() {
        assert!(extract_outline(Path::new("empty.rs"), "").is_empty());
    }

    #[test]
    fn is_supported_path_matches_known_extensions() {
        assert!(is_supported_path(Path::new("a.rs")));
        assert!(is_supported_path(Path::new("a.py")));
        assert!(is_supported_path(Path::new("a.tsx")));
        assert!(!is_supported_path(Path::new("a.txt")));
        assert!(!is_supported_path(Path::new("README")));
    }
}
