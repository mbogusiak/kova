//! Hierarchical code structure outline extraction (`StructureOutline`, `StructureNode`, `extract_structure`).

use std::ops::Range;

use kova_buffer::{BufferSnapshot, BufferVersion, Point};
use kova_theme::SyntaxLanguage;
use tree_sitter::Node;

use crate::input::{from_ts_point, read_node_text, read_node_text_compact};
use crate::tree::SyntaxTree;

/// Maximum nesting depth traversed during structure extraction to prevent stack overflow
/// on pathological inputs (e.g. 500-level nested JSON).
pub const MAX_STRUCTURE_DEPTH: usize = 128;

/// Semantic kind of a symbol in the file structure outline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StructureSymbolKind {
    /// Package declaration.
    Package,
    /// Class declaration.
    Class,
    /// Interface declaration.
    Interface,
    /// Enum declaration.
    Enum,
    /// Record declaration.
    Record,
    /// Annotation type declaration.
    Annotation,
    /// Kotlin `object` or `companion object`.
    Object,
    /// Constructor declaration.
    Constructor,
    /// Member method declaration.
    Method,
    /// Top-level or local function declaration.
    Function,
    /// Class/record field declaration.
    Field,
    /// Property, TOML key, or JSON key.
    Property,
    /// Enum constant / entry.
    EnumConstant,
    /// TypeScript type alias declaration.
    TypeAlias,
    /// React component declaration (function, arrow, `memo`, `forwardRef`).
    Component,
    /// React custom hook declaration (`use*`).
    Hook,
    /// TOML table section, HTTP request, or Gradle DSL block.
    Section,
}

/// Visibility modifier of a symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SymbolVisibility {
    /// Publicly accessible (`public`).
    Public,
    /// Protected access (`protected`).
    Protected,
    /// Java package-private (no explicit access modifier).
    PackagePrivate,
    /// Private access (`private`).
    Private,
    /// Kotlin `internal` access.
    Internal,
    /// Visibility not applicable or unspecified (e.g. JSON/TOML/HTTP).
    #[default]
    Unspecified,
}

/// A single node in the hierarchical file structure tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructureNode {
    /// Display name of the symbol.
    pub name: String,
    /// Optional signature or type detail (e.g. `(Long, String): Optional<Order>`).
    pub detail: Option<String>,
    /// Semantic kind of the symbol.
    pub kind: StructureSymbolKind,
    /// Visibility of the symbol.
    pub visibility: SymbolVisibility,
    /// Whether the symbol is `static`.
    pub is_static: bool,
    /// Whether the symbol is `abstract`.
    pub is_abstract: bool,
    /// Full byte range of the symbol's AST node.
    pub full_range: Range<usize>,
    /// Byte range of the symbol's identifier / name for cursor selection.
    pub selection_range: Range<usize>,
    /// Start point of `full_range`.
    pub start_point: Point,
    /// End point of `full_range`.
    pub end_point: Point,
    /// Start point of `selection_range`.
    pub selection_point: Point,
    /// Nested child symbols.
    pub children: Vec<StructureNode>,
}

/// Hierarchical structure outline for a parsed buffer snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructureOutline {
    /// Language of the parsed buffer.
    pub language: SyntaxLanguage,
    /// Buffer version this outline was extracted from.
    pub version: BufferVersion,
    /// Top-level symbol nodes.
    pub roots: Vec<StructureNode>,
}

impl StructureOutline {
    /// Returns `true` if the outline contains no symbols.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    /// Returns the total number of symbol nodes in the tree.
    #[must_use]
    pub fn symbol_count(&self) -> usize {
        let mut count = 0usize;
        let mut stack: Vec<&StructureNode> = self.roots.iter().collect();
        while let Some(node) = stack.pop() {
            count += 1;
            stack.extend(node.children.iter());
        }
        count
    }

    /// Returns the path from a root symbol down to the deepest symbol containing `byte`.
    ///
    /// Used by breadcrumbs and cursor-to-structure synchronization.
    #[must_use]
    pub fn path_at_byte(&self, byte: usize) -> Vec<&StructureNode> {
        let mut path = Vec::new();
        let mut current_level: &[StructureNode] = &self.roots;
        while let Some(found) = current_level
            .iter()
            .find(|node| node.full_range.start <= byte && byte < node.full_range.end)
        {
            path.push(found);
            current_level = &found.children;
        }
        path
    }
}

/// Extracts a [`StructureOutline`] from `tree` and `snapshot`.
#[must_use]
pub fn extract_structure(tree: &SyntaxTree, snapshot: &BufferSnapshot) -> StructureOutline {
    let language = tree.language();
    let version = snapshot.version();
    if let Some(doc) = tree.scanned() {
        return StructureOutline {
            language,
            version,
            roots: doc.structure().to_vec(),
        };
    }

    let Some(root) = tree.root_node() else {
        return StructureOutline {
            language,
            version,
            roots: Vec::new(),
        };
    };

    let roots = match language {
        SyntaxLanguage::Java => extract_java_roots(root, snapshot),
        SyntaxLanguage::Kotlin => extract_kotlin_roots(root, snapshot),
        SyntaxLanguage::Http => extract_http_roots(root, snapshot),
        SyntaxLanguage::Toml => extract_toml_roots(root, snapshot),
        SyntaxLanguage::Json => extract_json_roots(root, snapshot),
        SyntaxLanguage::JavaScript | SyntaxLanguage::TypeScript => {
            extract_js_ts_roots(root, snapshot)
        }
        SyntaxLanguage::Yaml
        | SyntaxLanguage::Xml
        | SyntaxLanguage::Groovy
        | SyntaxLanguage::Sql
        | SyntaxLanguage::Dart
        | SyntaxLanguage::Css
        | SyntaxLanguage::Html => Vec::new(),
    };

    StructureOutline {
        language,
        version,
        roots,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "Internal helper constructing StructureNode fields directly"
)]
fn make_node(
    name: String,
    detail: Option<String>,
    kind: StructureSymbolKind,
    visibility: SymbolVisibility,
    is_static: bool,
    is_abstract: bool,
    full_node: Node<'_>,
    selection_node: Node<'_>,
    children: Vec<StructureNode>,
) -> StructureNode {
    StructureNode {
        name,
        detail,
        kind,
        visibility,
        is_static,
        is_abstract,
        full_range: full_node.byte_range(),
        selection_range: selection_node.byte_range(),
        start_point: from_ts_point(full_node.start_position()),
        end_point: from_ts_point(full_node.end_position()),
        selection_point: from_ts_point(selection_node.start_position()),
        children,
    }
}

fn find_child_by_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .find(|child| child.kind() == kind)
}

// ---------------------------------------------------------------------------
// Java
// ---------------------------------------------------------------------------

fn extract_java_roots(root: Node<'_>, snapshot: &BufferSnapshot) -> Vec<StructureNode> {
    let mut roots = Vec::new();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if let Some(node) = extract_java_type(child, snapshot, 0) {
            roots.push(node);
        }
    }
    roots
}

fn parse_java_modifiers(
    node: Node<'_>,
    snapshot: &BufferSnapshot,
    in_interface: bool,
) -> (SymbolVisibility, bool, bool) {
    let Some(mods) = find_child_by_kind(node, "modifiers") else {
        let vis = if in_interface {
            SymbolVisibility::Public
        } else {
            SymbolVisibility::PackagePrivate
        };
        return (vis, false, false);
    };
    let text = read_node_text(mods, snapshot);
    let mut vis = if in_interface {
        SymbolVisibility::Public
    } else {
        SymbolVisibility::PackagePrivate
    };
    let mut is_static = false;
    let mut is_abstract = false;
    for token in text.split_whitespace() {
        match token {
            "public" => vis = SymbolVisibility::Public,
            "protected" => vis = SymbolVisibility::Protected,
            "private" => vis = SymbolVisibility::Private,
            "static" => is_static = true,
            "abstract" => is_abstract = true,
            _ => {}
        }
    }
    (vis, is_static, is_abstract)
}

fn extract_java_type(
    node: Node<'_>,
    snapshot: &BufferSnapshot,
    depth: usize,
) -> Option<StructureNode> {
    if depth >= MAX_STRUCTURE_DEPTH {
        return None;
    }
    let (kind, body_kind) = match node.kind() {
        "class_declaration" => (StructureSymbolKind::Class, "class_body"),
        "interface_declaration" => (StructureSymbolKind::Interface, "interface_body"),
        "enum_declaration" => (StructureSymbolKind::Enum, "enum_body"),
        "record_declaration" => (StructureSymbolKind::Record, "class_body"),
        "annotation_type_declaration" => (StructureSymbolKind::Annotation, "annotation_type_body"),
        _ => return None,
    };

    let name_node = node.child_by_field_name("name")?;
    let name = read_node_text_compact(name_node, snapshot, 128);
    if name.is_empty() {
        return None;
    }
    let (visibility, is_static, is_abstract) = parse_java_modifiers(node, snapshot, false);
    let in_interface = kind == StructureSymbolKind::Interface;

    let mut children = Vec::new();
    if let Some(body) = node
        .child_by_field_name("body")
        .or_else(|| find_child_by_kind(node, body_kind))
    {
        extract_java_body_members(body, snapshot, in_interface, depth + 1, &mut children);
    }

    Some(make_node(
        name,
        None,
        kind,
        visibility,
        is_static,
        is_abstract,
        node,
        name_node,
        children,
    ))
}

#[allow(
    clippy::too_many_lines,
    reason = "Cohesive match over Java AST member kinds"
)]
fn extract_java_body_members(
    body: Node<'_>,
    snapshot: &BufferSnapshot,
    in_interface: bool,
    depth: usize,
    out: &mut Vec<StructureNode>,
) {
    if depth >= MAX_STRUCTURE_DEPTH {
        return;
    }
    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        match child.kind() {
            "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration"
            | "annotation_type_declaration" => {
                if let Some(nested) = extract_java_type(child, snapshot, depth) {
                    out.push(nested);
                }
            }
            "method_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = read_node_text_compact(name_node, snapshot, 128);
                    if !name.is_empty() {
                        let params = child.child_by_field_name("parameters").map_or_else(
                            || "()".to_owned(),
                            |p| read_node_text_compact(p, snapshot, 128),
                        );
                        let ret = child
                            .child_by_field_name("type")
                            .map(|t| read_node_text_compact(t, snapshot, 64));
                        let detail = Some(match ret {
                            Some(r) if !r.is_empty() => format!("{params}: {r}"),
                            _ => params,
                        });
                        let (visibility, is_static, is_abstract) =
                            parse_java_modifiers(child, snapshot, in_interface);
                        out.push(make_node(
                            name,
                            detail,
                            StructureSymbolKind::Method,
                            visibility,
                            is_static,
                            is_abstract,
                            child,
                            name_node,
                            Vec::new(),
                        ));
                    }
                }
            }
            "constructor_declaration" | "compact_constructor_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = read_node_text_compact(name_node, snapshot, 128);
                    if !name.is_empty() {
                        let detail = child
                            .child_by_field_name("parameters")
                            .map(|p| read_node_text_compact(p, snapshot, 128));
                        let (visibility, is_static, is_abstract) =
                            parse_java_modifiers(child, snapshot, false);
                        out.push(make_node(
                            name,
                            detail,
                            StructureSymbolKind::Constructor,
                            visibility,
                            is_static,
                            is_abstract,
                            child,
                            name_node,
                            Vec::new(),
                        ));
                    }
                }
            }
            "field_declaration" => {
                let field_type = child
                    .child_by_field_name("type")
                    .map(|t| read_node_text_compact(t, snapshot, 64));
                let (visibility, is_static, is_abstract) =
                    parse_java_modifiers(child, snapshot, in_interface);
                let mut fcursor = child.walk();
                for fchild in child.children(&mut fcursor) {
                    if fchild.kind() == "variable_declarator"
                        && let Some(name_node) = fchild.child_by_field_name("name")
                    {
                        let name = read_node_text_compact(name_node, snapshot, 128);
                        if !name.is_empty() {
                            out.push(make_node(
                                name,
                                field_type.clone(),
                                StructureSymbolKind::Field,
                                visibility,
                                is_static,
                                is_abstract,
                                fchild,
                                name_node,
                                Vec::new(),
                            ));
                        }
                    }
                }
            }
            "enum_constant" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = read_node_text_compact(name_node, snapshot, 128);
                    if !name.is_empty() {
                        out.push(make_node(
                            name,
                            None,
                            StructureSymbolKind::EnumConstant,
                            SymbolVisibility::Public,
                            true,
                            false,
                            child,
                            name_node,
                            Vec::new(),
                        ));
                    }
                }
            }
            "enum_body_declarations" => {
                extract_java_body_members(child, snapshot, false, depth, out);
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Kotlin
// ---------------------------------------------------------------------------

fn extract_kotlin_roots(root: Node<'_>, snapshot: &BufferSnapshot) -> Vec<StructureNode> {
    let mut roots = Vec::new();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if let Some(node) = extract_kotlin_member(child, snapshot, false, 0) {
            roots.push(node);
        }
    }
    roots
}

fn parse_kotlin_visibility(node: Node<'_>, snapshot: &BufferSnapshot) -> (SymbolVisibility, bool) {
    let Some(mods) = find_child_by_kind(node, "modifiers") else {
        return (SymbolVisibility::Public, false);
    };
    let text = read_node_text(mods, snapshot);
    let mut vis = SymbolVisibility::Public;
    let mut is_abstract = false;
    for token in text.split_whitespace() {
        match token {
            "private" => vis = SymbolVisibility::Private,
            "protected" => vis = SymbolVisibility::Protected,
            "internal" => vis = SymbolVisibility::Internal,
            "public" => vis = SymbolVisibility::Public,
            "abstract" => is_abstract = true,
            _ => {}
        }
    }
    (vis, is_abstract)
}

fn find_kotlin_identifier(node: Node<'_>) -> Option<Node<'_>> {
    node.child_by_field_name("name").or_else(|| {
        let mut cursor = node.walk();
        node.children(&mut cursor).find(|c| {
            matches!(
                c.kind(),
                "simple_identifier" | "type_identifier" | "identifier"
            )
        })
    })
}

#[allow(
    clippy::too_many_lines,
    reason = "Cohesive match over Java AST member kinds"
)]
fn extract_kotlin_member(
    node: Node<'_>,
    snapshot: &BufferSnapshot,
    inside_type: bool,
    depth: usize,
) -> Option<StructureNode> {
    if depth >= MAX_STRUCTURE_DEPTH {
        return None;
    }
    match node.kind() {
        "class_declaration" => {
            let name_node = find_kotlin_identifier(node)?;
            let name = read_node_text_compact(name_node, snapshot, 128);
            if name.is_empty() {
                return None;
            }
            let raw_header = read_node_text(node, snapshot);
            let kind = if find_child_by_kind(node, "interface").is_some()
                || raw_header.trim_start().starts_with("interface ")
            {
                StructureSymbolKind::Interface
            } else if let Some(mods) = find_child_by_kind(node, "modifiers") {
                let mtext = read_node_text(mods, snapshot);
                if mtext.contains("enum") {
                    StructureSymbolKind::Enum
                } else if mtext.contains("annotation") {
                    StructureSymbolKind::Annotation
                } else {
                    StructureSymbolKind::Class
                }
            } else {
                StructureSymbolKind::Class
            };
            let (visibility, is_abstract) = parse_kotlin_visibility(node, snapshot);
            let mut children = Vec::new();
            if let Some(body) = find_child_by_kind(node, "class_body")
                .or_else(|| find_child_by_kind(node, "enum_class_body"))
            {
                extract_kotlin_body_members(body, snapshot, depth + 1, &mut children);
            }
            Some(make_node(
                name,
                None,
                kind,
                visibility,
                false,
                is_abstract,
                node,
                name_node,
                children,
            ))
        }
        "object_declaration" => {
            let name_node = find_kotlin_identifier(node)?;
            let name = read_node_text_compact(name_node, snapshot, 128);
            if name.is_empty() {
                return None;
            }
            let (visibility, is_abstract) = parse_kotlin_visibility(node, snapshot);
            let mut children = Vec::new();
            if let Some(body) = find_child_by_kind(node, "class_body") {
                extract_kotlin_body_members(body, snapshot, depth + 1, &mut children);
            }
            Some(make_node(
                name,
                None,
                StructureSymbolKind::Object,
                visibility,
                false,
                is_abstract,
                node,
                name_node,
                children,
            ))
        }
        "companion_object" => {
            let name_node = find_kotlin_identifier(node).unwrap_or(node);
            let name = if name_node == node {
                "companion object".to_owned()
            } else {
                let n = read_node_text_compact(name_node, snapshot, 128);
                if n.is_empty() {
                    "companion object".to_owned()
                } else {
                    n
                }
            };
            let (visibility, _) = parse_kotlin_visibility(node, snapshot);
            let mut children = Vec::new();
            if let Some(body) = find_child_by_kind(node, "class_body") {
                extract_kotlin_body_members(body, snapshot, depth + 1, &mut children);
            }
            Some(make_node(
                name,
                None,
                StructureSymbolKind::Object,
                visibility,
                true,
                false,
                node,
                name_node,
                children,
            ))
        }
        "function_declaration" => {
            let name_node = find_kotlin_identifier(node)?;
            let name = read_node_text_compact(name_node, snapshot, 128);
            if name.is_empty() {
                return None;
            }
            let params = find_child_by_kind(node, "function_value_parameters").map_or_else(
                || "()".to_owned(),
                |p| read_node_text_compact(p, snapshot, 128),
            );
            let (visibility, is_abstract) = parse_kotlin_visibility(node, snapshot);
            let kind = if inside_type {
                StructureSymbolKind::Method
            } else {
                StructureSymbolKind::Function
            };
            Some(make_node(
                name,
                Some(params),
                kind,
                visibility,
                false,
                is_abstract,
                node,
                name_node,
                Vec::new(),
            ))
        }
        "secondary_constructor" => {
            let (visibility, _) = parse_kotlin_visibility(node, snapshot);
            let params = find_child_by_kind(node, "function_value_parameters")
                .map(|p| read_node_text_compact(p, snapshot, 128));
            Some(make_node(
                "constructor".to_owned(),
                params,
                StructureSymbolKind::Constructor,
                visibility,
                false,
                false,
                node,
                node,
                Vec::new(),
            ))
        }
        "property_declaration" => {
            let var_decl = find_child_by_kind(node, "variable_declaration")?;
            let name_node = find_kotlin_identifier(var_decl)?;
            let name = read_node_text_compact(name_node, snapshot, 128);
            if name.is_empty() {
                return None;
            }
            let (visibility, is_abstract) = parse_kotlin_visibility(node, snapshot);
            Some(make_node(
                name,
                None,
                StructureSymbolKind::Property,
                visibility,
                false,
                is_abstract,
                node,
                name_node,
                Vec::new(),
            ))
        }
        "enum_entry" => {
            let name_node = find_kotlin_identifier(node)?;
            let name = read_node_text_compact(name_node, snapshot, 128);
            if name.is_empty() {
                return None;
            }
            Some(make_node(
                name,
                None,
                StructureSymbolKind::EnumConstant,
                SymbolVisibility::Public,
                true,
                false,
                node,
                name_node,
                Vec::new(),
            ))
        }
        "call_expression" if !inside_type => {
            // Support Gradle Kotlin DSL top-level blocks such as `plugins { ... }`, `dependencies { ... }`
            let callee = node.child(0)?;
            let name = read_node_text_compact(callee, snapshot, 64);
            if name.is_empty() {
                return None;
            }
            Some(make_node(
                name,
                None,
                StructureSymbolKind::Section,
                SymbolVisibility::Unspecified,
                false,
                false,
                node,
                callee,
                Vec::new(),
            ))
        }
        _ => None,
    }
}

fn extract_kotlin_body_members(
    body: Node<'_>,
    snapshot: &BufferSnapshot,
    depth: usize,
    out: &mut Vec<StructureNode>,
) {
    if depth >= MAX_STRUCTURE_DEPTH {
        return;
    }
    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        if let Some(member) = extract_kotlin_member(child, snapshot, true, depth) {
            out.push(member);
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP (.http)
// ---------------------------------------------------------------------------

fn extract_http_roots(root: Node<'_>, snapshot: &BufferSnapshot) -> Vec<StructureNode> {
    let mut roots = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "request" {
            let first_line = read_node_text(node, snapshot)
                .lines()
                .next()
                .map_or("", str::trim)
                .to_owned();
            if !first_line.is_empty() {
                roots.push(make_node(
                    first_line,
                    None,
                    StructureSymbolKind::Section,
                    SymbolVisibility::Unspecified,
                    false,
                    false,
                    node,
                    node,
                    Vec::new(),
                ));
            }
        } else {
            let mut cursor = node.walk();
            let mut children: Vec<Node<'_>> = node.children(&mut cursor).collect();
            children.reverse();
            stack.extend(children);
        }
    }
    roots
}

// ---------------------------------------------------------------------------
// TOML
// ---------------------------------------------------------------------------

fn extract_toml_roots(root: Node<'_>, snapshot: &BufferSnapshot) -> Vec<StructureNode> {
    let mut roots = Vec::new();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        match child.kind() {
            "pair" => {
                if let Some(prop) = extract_toml_pair(child, snapshot) {
                    roots.push(prop);
                }
            }
            "table" | "table_array_element" => {
                let mut tcursor = child.walk();
                let mut name_node = None;
                let mut children = Vec::new();
                for tchild in child.children(&mut tcursor) {
                    match tchild.kind() {
                        "bare_key" | "quoted_key" | "dotted_key" if name_node.is_none() => {
                            name_node = Some(tchild);
                        }
                        "pair" => {
                            if let Some(prop) = extract_toml_pair(tchild, snapshot) {
                                children.push(prop);
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(nnode) = name_node {
                    let name = read_node_text_compact(nnode, snapshot, 128);
                    if !name.is_empty() {
                        roots.push(make_node(
                            name,
                            None,
                            StructureSymbolKind::Section,
                            SymbolVisibility::Unspecified,
                            false,
                            false,
                            child,
                            nnode,
                            children,
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    roots
}

fn extract_toml_pair(node: Node<'_>, snapshot: &BufferSnapshot) -> Option<StructureNode> {
    let mut cursor = node.walk();
    let key_node = node
        .children(&mut cursor)
        .find(|c| matches!(c.kind(), "bare_key" | "quoted_key" | "dotted_key"))?;
    let name = read_node_text_compact(key_node, snapshot, 128);
    if name.is_empty() {
        return None;
    }
    Some(make_node(
        name,
        None,
        StructureSymbolKind::Property,
        SymbolVisibility::Unspecified,
        false,
        false,
        node,
        key_node,
        Vec::new(),
    ))
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

fn extract_json_roots(root: Node<'_>, snapshot: &BufferSnapshot) -> Vec<StructureNode> {
    let mut roots = Vec::new();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        extract_json_value(child, snapshot, 0, &mut roots);
    }
    roots
}

fn extract_json_value(
    node: Node<'_>,
    snapshot: &BufferSnapshot,
    depth: usize,
    out: &mut Vec<StructureNode>,
) {
    if depth >= MAX_STRUCTURE_DEPTH {
        return;
    }
    match node.kind() {
        "object" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "pair"
                    && let Some(prop) = extract_json_pair(child, snapshot, depth)
                {
                    out.push(prop);
                }
            }
        }
        "array" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                extract_json_value(child, snapshot, depth + 1, out);
            }
        }
        _ => {}
    }
}

fn extract_json_pair(
    node: Node<'_>,
    snapshot: &BufferSnapshot,
    depth: usize,
) -> Option<StructureNode> {
    if depth >= MAX_STRUCTURE_DEPTH {
        return None;
    }
    let key_node = node.child_by_field_name("key")?;
    let raw_key = read_node_text_compact(key_node, snapshot, 128);
    let name = raw_key.trim_matches('"').to_owned();
    if name.is_empty() {
        return None;
    }
    let mut children = Vec::new();
    if let Some(val) = node.child_by_field_name("value") {
        extract_json_value(val, snapshot, depth + 1, &mut children);
    }
    Some(make_node(
        name,
        None,
        StructureSymbolKind::Property,
        SymbolVisibility::Unspecified,
        false,
        false,
        node,
        key_node,
        children,
    ))
}

// ---------------------------------------------------------------------------
// JavaScript / JSX / TypeScript / TSX
// ---------------------------------------------------------------------------

const MAX_JSX_SCAN_NODES: usize = 2048;

fn extract_js_ts_roots(root: Node<'_>, snapshot: &BufferSnapshot) -> Vec<StructureNode> {
    let mut roots = Vec::new();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        extract_js_ts_statement(child, snapshot, false, 0, &mut roots);
    }
    roots
}

fn is_react_hook_name(name: &str) -> bool {
    name.strip_prefix("use")
        .and_then(|rest| rest.chars().next())
        .is_some_and(|ch| ch.is_ascii_uppercase())
}

fn is_react_component_name(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_uppercase())
}

fn subtree_contains_jsx(root: Node<'_>) -> bool {
    let mut stack = vec![root];
    let mut visited = 0usize;
    while let Some(node) = stack.pop() {
        if matches!(
            node.kind(),
            "jsx_element" | "jsx_self_closing_element" | "jsx_fragment"
        ) {
            return true;
        }
        visited += 1;
        if visited >= MAX_JSX_SCAN_NODES {
            return false;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
    false
}

fn unwrap_js_ts_expression(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..8 {
        match node.kind() {
            "parenthesized_expression" => {
                let mut cursor = node.walk();
                if let Some(inner) = node.named_children(&mut cursor).next() {
                    node = inner;
                    continue;
                }
                break;
            }
            "as_expression" | "satisfies_expression" | "type_assertion" | "non_null_expression" => {
                if let Some(inner) = node.child_by_field_name("expression").or_else(|| {
                    let mut cursor = node.walk();
                    node.named_children(&mut cursor).next()
                }) {
                    node = inner;
                    continue;
                }
                break;
            }
            _ => break,
        }
    }
    node
}

fn is_react_hoc_call(node: Node<'_>, snapshot: &BufferSnapshot) -> bool {
    let expr = unwrap_js_ts_expression(node);
    if expr.kind() != "call_expression" {
        return false;
    }
    let Some(callee) = expr.child_by_field_name("function") else {
        return false;
    };
    let callee_name = match callee.kind() {
        "identifier" => read_node_text_compact(callee, snapshot, 64),
        "member_expression" => callee
            .child_by_field_name("property")
            .map(|p| read_node_text_compact(p, snapshot, 64))
            .unwrap_or_default(),
        _ => String::new(),
    };
    matches!(
        callee_name.as_str(),
        "memo" | "forwardRef" | "lazy" | "observer" | "styled"
    )
}

fn format_js_ts_callable_detail(
    callable: Node<'_>,
    fallback_type: Option<Node<'_>>,
    snapshot: &BufferSnapshot,
) -> Option<String> {
    if let Some(params) = callable
        .child_by_field_name("parameters")
        .or_else(|| callable.child_by_field_name("parameter"))
    {
        let p_text = read_node_text_compact(params, snapshot, 96);
        let p_fmt = if p_text.starts_with('(') {
            p_text
        } else {
            format!("({p_text})")
        };
        let ret = callable
            .child_by_field_name("return_type")
            .map(|r| read_node_text_compact(r, snapshot, 64));
        return Some(match ret {
            Some(r) if !r.is_empty() => format!("{p_fmt}{r}"),
            _ => p_fmt,
        });
    }
    fallback_type.map(|t| read_node_text_compact(t, snapshot, 64))
}

fn classify_js_ts_callable(name: &str, body_node: Node<'_>) -> StructureSymbolKind {
    if is_react_hook_name(name) {
        StructureSymbolKind::Hook
    } else if is_react_component_name(name) || subtree_contains_jsx(body_node) {
        StructureSymbolKind::Component
    } else {
        StructureSymbolKind::Function
    }
}

fn extract_js_ts_statement(
    node: Node<'_>,
    snapshot: &BufferSnapshot,
    is_exported: bool,
    depth: usize,
    out: &mut Vec<StructureNode>,
) {
    if depth >= MAX_STRUCTURE_DEPTH {
        return;
    }
    match node.kind() {
        "export_statement" => {
            if let Some(decl) = node.child_by_field_name("declaration") {
                extract_js_ts_statement(decl, snapshot, true, depth + 1, out);
                return;
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                match child.kind() {
                    "function_declaration"
                    | "generator_function_declaration"
                    | "function_signature"
                    | "class_declaration"
                    | "abstract_class_declaration"
                    | "interface_declaration"
                    | "type_alias_declaration"
                    | "enum_declaration"
                    | "lexical_declaration"
                    | "variable_declaration"
                    | "ambient_declaration"
                    | "internal_module"
                    | "module" => {
                        extract_js_ts_statement(child, snapshot, true, depth + 1, out);
                    }
                    "function_expression" | "generator_function" | "class" => {
                        if let Some(sym) =
                            extract_js_ts_default_named(child, node, snapshot, depth + 1)
                        {
                            out.push(sym);
                        }
                    }
                    _ => {}
                }
            }
        }
        "ambient_declaration" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                extract_js_ts_statement(child, snapshot, is_exported, depth + 1, out);
            }
        }
        "function_declaration" | "generator_function_declaration" | "function_signature" => {
            if let Some(sym) = extract_js_ts_function(node, node, snapshot, is_exported) {
                out.push(sym);
            }
        }
        "lexical_declaration" | "variable_declaration" => {
            extract_js_ts_variables(node, snapshot, is_exported, out);
        }
        "interface_declaration" => {
            if let Some(sym) = extract_ts_interface(node, snapshot, is_exported, depth) {
                out.push(sym);
            }
        }
        "type_alias_declaration" => {
            if let Some(sym) = extract_ts_type_alias(node, snapshot, is_exported) {
                out.push(sym);
            }
        }
        "enum_declaration" => {
            if let Some(sym) = extract_ts_enum(node, snapshot, is_exported) {
                out.push(sym);
            }
        }
        "class_declaration" | "abstract_class_declaration" => {
            if let Some(sym) = extract_js_ts_class(node, node, snapshot, is_exported, depth) {
                out.push(sym);
            }
        }
        "internal_module" | "module" => {
            if let Some(sym) = extract_ts_namespace(node, snapshot, is_exported, depth) {
                out.push(sym);
            }
        }
        _ => {}
    }
}

fn extract_js_ts_default_named(
    node: Node<'_>,
    full_node: Node<'_>,
    snapshot: &BufferSnapshot,
    depth: usize,
) -> Option<StructureNode> {
    match node.kind() {
        "function_expression" | "generator_function" => {
            extract_js_ts_function(node, full_node, snapshot, true)
        }
        "class" => extract_js_ts_class(node, full_node, snapshot, true, depth),
        _ => None,
    }
}

fn extract_js_ts_function(
    node: Node<'_>,
    full_node: Node<'_>,
    snapshot: &BufferSnapshot,
    is_exported: bool,
) -> Option<StructureNode> {
    let name_node = node.child_by_field_name("name")?;
    let name = read_node_text_compact(name_node, snapshot, 128);
    if name.is_empty() {
        return None;
    }
    let detail = format_js_ts_callable_detail(node, None, snapshot);
    let kind = classify_js_ts_callable(&name, node);
    let visibility = if is_exported {
        SymbolVisibility::Public
    } else {
        SymbolVisibility::Private
    };
    Some(make_node(
        name,
        detail,
        kind,
        visibility,
        false,
        false,
        full_node,
        name_node,
        Vec::new(),
    ))
}

fn extract_js_ts_variables(
    decl: Node<'_>,
    snapshot: &BufferSnapshot,
    is_exported: bool,
    out: &mut Vec<StructureNode>,
) {
    let visibility = if is_exported {
        SymbolVisibility::Public
    } else {
        SymbolVisibility::Private
    };
    let mut cursor = decl.walk();
    for child in decl.children(&mut cursor) {
        if child.kind() != "variable_declarator" {
            continue;
        }
        let Some(name_node) = child.child_by_field_name("name") else {
            continue;
        };
        if name_node.kind() != "identifier" {
            continue;
        }
        let name = read_node_text_compact(name_node, snapshot, 128);
        if name.is_empty() {
            continue;
        }
        let type_node = child.child_by_field_name("type");
        let value_node = child.child_by_field_name("value");

        let (kind, detail) = if let Some(val) = value_node {
            let unwrapped = unwrap_js_ts_expression(val);
            match unwrapped.kind() {
                "arrow_function" | "function_expression" | "generator_function" => {
                    let k = classify_js_ts_callable(&name, unwrapped);
                    let d = format_js_ts_callable_detail(unwrapped, type_node, snapshot);
                    (k, d)
                }
                _ if is_react_hoc_call(unwrapped, snapshot) => {
                    let d = type_node.map(|t| read_node_text_compact(t, snapshot, 64));
                    (StructureSymbolKind::Component, d)
                }
                _ if is_react_hook_name(&name) => {
                    let d = type_node.map(|t| read_node_text_compact(t, snapshot, 64));
                    (StructureSymbolKind::Hook, d)
                }
                _ if is_react_component_name(&name) && subtree_contains_jsx(unwrapped) => {
                    let d = type_node.map(|t| read_node_text_compact(t, snapshot, 64));
                    (StructureSymbolKind::Component, d)
                }
                _ if is_exported => {
                    let d = type_node.map(|t| read_node_text_compact(t, snapshot, 64));
                    (StructureSymbolKind::Property, d)
                }
                _ => continue,
            }
        } else if is_exported {
            let d = type_node.map(|t| read_node_text_compact(t, snapshot, 64));
            (StructureSymbolKind::Property, d)
        } else {
            continue;
        };

        out.push(make_node(
            name,
            detail,
            kind,
            visibility,
            false,
            false,
            child,
            name_node,
            Vec::new(),
        ));
    }
}

fn extract_ts_interface(
    node: Node<'_>,
    snapshot: &BufferSnapshot,
    is_exported: bool,
    depth: usize,
) -> Option<StructureNode> {
    if depth >= MAX_STRUCTURE_DEPTH {
        return None;
    }
    let name_node = node.child_by_field_name("name")?;
    let name = read_node_text_compact(name_node, snapshot, 128);
    if name.is_empty() {
        return None;
    }
    let visibility = if is_exported {
        SymbolVisibility::Public
    } else {
        SymbolVisibility::Private
    };
    let mut children = Vec::new();
    if let Some(body) = node
        .child_by_field_name("body")
        .or_else(|| find_child_by_kind(node, "interface_body"))
        .or_else(|| find_child_by_kind(node, "object_type"))
    {
        let mut cursor = body.walk();
        for member in body.named_children(&mut cursor) {
            match member.kind() {
                "property_signature" => {
                    if let Some(mname_node) = member.child_by_field_name("name") {
                        let mname = read_node_text_compact(mname_node, snapshot, 128);
                        if !mname.is_empty() {
                            let detail = member
                                .child_by_field_name("type")
                                .map(|t| read_node_text_compact(t, snapshot, 64));
                            children.push(make_node(
                                mname,
                                detail,
                                StructureSymbolKind::Property,
                                SymbolVisibility::Public,
                                false,
                                false,
                                member,
                                mname_node,
                                Vec::new(),
                            ));
                        }
                    }
                }
                "method_signature" => {
                    if let Some(mname_node) = member.child_by_field_name("name") {
                        let mname = read_node_text_compact(mname_node, snapshot, 128);
                        if !mname.is_empty() {
                            let detail = format_js_ts_callable_detail(member, None, snapshot);
                            children.push(make_node(
                                mname,
                                detail,
                                StructureSymbolKind::Method,
                                SymbolVisibility::Public,
                                false,
                                false,
                                member,
                                mname_node,
                                Vec::new(),
                            ));
                        }
                    }
                }
                "construct_signature" => {
                    let detail = format_js_ts_callable_detail(member, None, snapshot);
                    children.push(make_node(
                        "new".to_owned(),
                        detail,
                        StructureSymbolKind::Constructor,
                        SymbolVisibility::Public,
                        false,
                        false,
                        member,
                        member,
                        Vec::new(),
                    ));
                }
                _ => {}
            }
        }
    }
    Some(make_node(
        name,
        None,
        StructureSymbolKind::Interface,
        visibility,
        false,
        false,
        node,
        name_node,
        children,
    ))
}

fn extract_ts_type_alias(
    node: Node<'_>,
    snapshot: &BufferSnapshot,
    is_exported: bool,
) -> Option<StructureNode> {
    let name_node = node.child_by_field_name("name")?;
    let name = read_node_text_compact(name_node, snapshot, 128);
    if name.is_empty() {
        return None;
    }
    let detail = node
        .child_by_field_name("value")
        .map(|v| read_node_text_compact(v, snapshot, 64))
        .filter(|s| !s.is_empty());
    let visibility = if is_exported {
        SymbolVisibility::Public
    } else {
        SymbolVisibility::Private
    };
    Some(make_node(
        name,
        detail,
        StructureSymbolKind::TypeAlias,
        visibility,
        false,
        false,
        node,
        name_node,
        Vec::new(),
    ))
}

fn extract_ts_enum(
    node: Node<'_>,
    snapshot: &BufferSnapshot,
    is_exported: bool,
) -> Option<StructureNode> {
    let name_node = node.child_by_field_name("name")?;
    let name = read_node_text_compact(name_node, snapshot, 128);
    if name.is_empty() {
        return None;
    }
    let visibility = if is_exported {
        SymbolVisibility::Public
    } else {
        SymbolVisibility::Private
    };
    let mut children = Vec::new();
    if let Some(body) = node
        .child_by_field_name("body")
        .or_else(|| find_child_by_kind(node, "enum_body"))
    {
        let mut cursor = body.walk();
        for member in body.named_children(&mut cursor) {
            let member_name_node = match member.kind() {
                "property_identifier" | "string" => Some(member),
                "enum_assignment" => member.child_by_field_name("name"),
                _ => None,
            };
            if let Some(nnode) = member_name_node {
                let mname = read_node_text_compact(nnode, snapshot, 128)
                    .trim_matches(|c| c == '"' || c == '\'')
                    .to_owned();
                if !mname.is_empty() {
                    children.push(make_node(
                        mname,
                        None,
                        StructureSymbolKind::EnumConstant,
                        SymbolVisibility::Public,
                        true,
                        false,
                        member,
                        nnode,
                        Vec::new(),
                    ));
                }
            }
        }
    }
    Some(make_node(
        name,
        None,
        StructureSymbolKind::Enum,
        visibility,
        false,
        false,
        node,
        name_node,
        children,
    ))
}

fn parse_js_ts_member_modifiers(
    node: Node<'_>,
    snapshot: &BufferSnapshot,
) -> (SymbolVisibility, bool, bool) {
    let mut vis = SymbolVisibility::Public;
    let mut is_static = false;
    let mut is_abstract = node.kind() == "abstract_method_signature";
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "accessibility_modifier" => {
                match read_node_text_compact(child, snapshot, 16).as_str() {
                    "private" => vis = SymbolVisibility::Private,
                    "protected" => vis = SymbolVisibility::Protected,
                    "public" => vis = SymbolVisibility::Public,
                    _ => {}
                }
            }
            "static" => is_static = true,
            "abstract" => is_abstract = true,
            _ => {}
        }
    }
    (vis, is_static, is_abstract)
}

fn extract_js_ts_class(
    node: Node<'_>,
    full_node: Node<'_>,
    snapshot: &BufferSnapshot,
    is_exported: bool,
    depth: usize,
) -> Option<StructureNode> {
    if depth >= MAX_STRUCTURE_DEPTH {
        return None;
    }
    let name_node = node.child_by_field_name("name")?;
    let name = read_node_text_compact(name_node, snapshot, 128);
    if name.is_empty() {
        return None;
    }
    let is_abstract = node.kind() == "abstract_class_declaration";
    let visibility = if is_exported {
        SymbolVisibility::Public
    } else {
        SymbolVisibility::Private
    };
    let mut children = Vec::new();
    if let Some(body) = node
        .child_by_field_name("body")
        .or_else(|| find_child_by_kind(node, "class_body"))
    {
        let mut cursor = body.walk();
        for member in body.named_children(&mut cursor) {
            match member.kind() {
                "method_definition" | "abstract_method_signature" | "method_signature" => {
                    if let Some(mname_node) = member.child_by_field_name("name") {
                        let mname = read_node_text_compact(mname_node, snapshot, 128);
                        if !mname.is_empty() {
                            let kind = if mname == "constructor" {
                                StructureSymbolKind::Constructor
                            } else {
                                StructureSymbolKind::Method
                            };
                            let (mvis, is_static, mabstract) =
                                parse_js_ts_member_modifiers(member, snapshot);
                            let detail = format_js_ts_callable_detail(member, None, snapshot);
                            children.push(make_node(
                                mname,
                                detail,
                                kind,
                                mvis,
                                is_static,
                                mabstract,
                                member,
                                mname_node,
                                Vec::new(),
                            ));
                        }
                    }
                }
                "public_field_definition" | "field_definition" => {
                    if let Some(mname_node) = member
                        .child_by_field_name("name")
                        .or_else(|| member.child_by_field_name("property"))
                    {
                        let mname = read_node_text_compact(mname_node, snapshot, 128);
                        if !mname.is_empty() {
                            let (mvis, is_static, mabstract) =
                                parse_js_ts_member_modifiers(member, snapshot);
                            let detail = member
                                .child_by_field_name("type")
                                .map(|t| read_node_text_compact(t, snapshot, 64));
                            children.push(make_node(
                                mname,
                                detail,
                                StructureSymbolKind::Field,
                                mvis,
                                is_static,
                                mabstract,
                                member,
                                mname_node,
                                Vec::new(),
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Some(make_node(
        name,
        None,
        StructureSymbolKind::Class,
        visibility,
        false,
        is_abstract,
        full_node,
        name_node,
        children,
    ))
}

fn extract_ts_namespace(
    node: Node<'_>,
    snapshot: &BufferSnapshot,
    is_exported: bool,
    depth: usize,
) -> Option<StructureNode> {
    if depth >= MAX_STRUCTURE_DEPTH {
        return None;
    }
    let name_node = node.child_by_field_name("name")?;
    let name = read_node_text_compact(name_node, snapshot, 128);
    if name.is_empty() {
        return None;
    }
    let visibility = if is_exported {
        SymbolVisibility::Public
    } else {
        SymbolVisibility::Private
    };
    let mut children = Vec::new();
    if let Some(body) = node
        .child_by_field_name("body")
        .or_else(|| find_child_by_kind(node, "statement_block"))
    {
        let mut cursor = body.walk();
        for child in body.children(&mut cursor) {
            extract_js_ts_statement(child, snapshot, false, depth + 1, &mut children);
        }
    }
    Some(make_node(
        name,
        None,
        StructureSymbolKind::Section,
        visibility,
        false,
        false,
        node,
        name_node,
        children,
    ))
}
