//! Tree-sitter definition extraction convention.
//!
//! Languages register a backend that maps a reliable syntax node to one definition with its
//! name, direct owner, doc comment, test flag and full-line range. Unsupported languages return
//! `None` and keep lexical line coverage in `text`.

use tree_sitter::Node;

/// One function/method definition with a body, expressed in original file coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    pub name: String,
    /// Direct owner type/trait name (`RepoCache` for `impl RepoCache` or `RepoCache::method`).
    pub owner: Option<String>,
    /// Leading doc comment text, when present.
    pub doc: Option<String>,
    pub is_test: bool,
    pub start_byte: usize,
    pub end_byte: usize,
    /// 1-based inclusive line span, including leading doc comments and attributes.
    pub start_line: u32,
    pub end_line: u32,
}

/// Result of syntax extraction for one supported-language file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extraction {
    pub definitions: Vec<Definition>,
    /// A parse failure or ERROR/MISSING syntax region forces lexical fallback and a diagnostic.
    pub unreliable: bool,
}

/// Extracts definitions for a supported language; `None` means the language has no backend.
pub fn extract(lang: &str, text: &str) -> Option<Extraction> {
    match lang {
        "rust" => Some(rust::extract(text)),
        "python" => Some(python::extract(text)),
        "go" => Some(go::extract(text)),
        "java" => Some(java::extract(text)),
        "javascript" => Some(ecmascript::extract(
            tree_sitter_javascript::LANGUAGE.into(),
            text,
        )),
        "typescript" => Some(ecmascript::extract(
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            text,
        )),
        "tsx" => Some(ecmascript::extract(
            tree_sitter_typescript::LANGUAGE_TSX.into(),
            text,
        )),
        _ => None,
    }
}

mod rust {
    use super::*;

    pub fn extract(text: &str) -> Extraction {
        let mut parser = tree_sitter::Parser::new();
        if parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .is_err()
        {
            return Extraction {
                definitions: Vec::new(),
                unreliable: true,
            };
        }
        let Some(tree) = parser.parse(text, None) else {
            return Extraction {
                definitions: Vec::new(),
                unreliable: true,
            };
        };
        let root = tree.root_node();
        let unreliable = root.has_error();
        let mut definitions = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if node.kind() == "function_item" {
                if is_reliable(node) {
                    if let Some(def) = definition(node, text) {
                        definitions.push(def);
                    }
                }
                // Nested functions are not separate definitions; their text belongs to the outer
                // definition block.
                continue;
            }
            let mut cursor = node.walk();
            let children: Vec<Node> = node.children(&mut cursor).collect();
            stack.extend(children.into_iter().rev());
        }
        definitions.sort_by_key(|d| (d.start_line, d.end_line, d.start_byte));
        Extraction {
            definitions,
            unreliable,
        }
    }

    /// A node is trusted only when the node and none of its error/missing ancestors disagree
    /// with the grammar. Sibling errors do not invalidate a clean node, but its lines are
    /// fallback-covered if it itself contains an error region.
    fn is_reliable(node: Node) -> bool {
        if node.has_error() || node.is_error() || node.is_missing() {
            return false;
        }
        let mut parent = node.parent();
        while let Some(p) = parent {
            if p.is_error() || p.is_missing() {
                return false;
            }
            parent = p.parent();
        }
        true
    }

    fn definition(node: Node, text: &str) -> Option<Definition> {
        let name = node_text(node.child_by_field_name("name")?, text).to_owned();
        let owner = owner_of(node, text);
        let mut decorations = Vec::new();
        let mut current = node;
        while let Some(prev) = current.prev_named_sibling() {
            if !matches!(
                prev.kind(),
                "line_comment" | "block_comment" | "attribute_item"
            ) {
                break;
            }
            let contiguous = (prev.end_position().row == current.start_position().row
                && prev.end_position().column == 0)
                || prev.end_position().row + 1 == current.start_position().row;
            if !contiguous {
                break;
            }
            if prev.start_position().column > current.start_position().column {
                break;
            }
            decorations.push(prev);
            current = prev;
        }
        decorations.reverse();
        let doc = doc_text(&decorations, text);
        let is_test = decorations
            .iter()
            .any(|d| attr_is_test(node_text(*d, text)))
            || in_test_module(node, text);
        let (start_byte, start_line) = match decorations.first() {
            Some(first) => (first.start_byte(), first.start_position().row as u32 + 1),
            None => (node.start_byte(), node.start_position().row as u32 + 1),
        };
        let end_byte = node.end_byte();
        let end_line = node.end_position().row as u32 + 1;
        Some(Definition {
            name,
            owner,
            doc,
            is_test,
            start_byte,
            end_byte,
            start_line,
            end_line,
        })
    }

    fn owner_of(node: Node, text: &str) -> Option<String> {
        let mut parent = node.parent();
        while let Some(p) = parent {
            match p.kind() {
                "impl_item" => {
                    return p
                        .child_by_field_name("type")
                        .and_then(|ty| direct_type_name(ty, text));
                }
                "trait_item" => {
                    return p
                        .child_by_field_name("name")
                        .and_then(|n| node_text_opt(n, text).map(str::to_owned));
                }
                "function_item" => return None,
                _ => {}
            }
            parent = p.parent();
        }
        None
    }

    /// Direct owner name: `RepoCache` for `RepoCache`, `RepoCache<T>` and `crate::RepoCache`.
    fn direct_type_name(node: Node, text: &str) -> Option<String> {
        match node.kind() {
            "type_identifier" | "identifier" => node_text_opt(node, text).map(str::to_owned),
            "generic_type" | "reference_type" | "pointer_type" => node
                .child_by_field_name("type")
                .and_then(|inner| direct_type_name(inner, text)),
            "scoped_type_identifier" | "scoped_identifier" => node
                .child_by_field_name("name")
                .and_then(|inner| direct_type_name(inner, text)),
            _ => {
                let mut cursor = node.walk();
                let found = node
                    .named_children(&mut cursor)
                    .find_map(|child| direct_type_name(child, text));
                found
            }
        }
    }

    fn doc_text(decorations: &[Node], text: &str) -> Option<String> {
        let mut lines = Vec::new();
        for d in decorations {
            let raw = node_text(*d, text);
            match d.kind() {
                "line_comment" => {
                    let s = raw.trim_start();
                    if let Some(rest) = s.strip_prefix("///") {
                        if !rest.starts_with('/') {
                            lines.push(rest.trim().to_owned());
                        }
                    }
                }
                "block_comment" => {
                    let s = raw.trim();
                    if let Some(rest) = s.strip_prefix("/**").and_then(|r| r.strip_suffix("*/")) {
                        for line in rest.lines() {
                            lines.push(line.trim().trim_start_matches('*').trim().to_owned());
                        }
                    }
                }
                "attribute_item" => {
                    let s = raw.trim();
                    if let Some(rest) = s.strip_prefix("#[doc") {
                        if let Some((_, value)) = rest.split_once('=') {
                            let value = value.trim().trim_end_matches(']').trim();
                            lines.push(value.trim_matches('"').to_owned());
                        }
                    }
                }
                _ => {}
            }
        }
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }

    fn attr_is_test(raw: &str) -> bool {
        let t = raw.trim();
        let inner = t
            .strip_prefix("#[")
            .and_then(|s| s.strip_suffix(']'))
            .map(str::trim)
            .unwrap_or(t);
        inner == "test"
            || inner.ends_with("::test")
            || inner.starts_with("cfg(test")
            || inner.starts_with("cfg_attr(test")
    }

    fn in_test_module(node: Node, text: &str) -> bool {
        let mut parent = node.parent();
        while let Some(p) = parent {
            if p.kind() == "mod_item" {
                if p.child_by_field_name("name")
                    .and_then(|n| node_text_opt(n, text))
                    == Some("tests")
                {
                    return true;
                }
                if let Some(prev) = p.prev_named_sibling() {
                    if prev.kind() == "attribute_item"
                        && node_text(prev, text).contains("cfg(test)")
                    {
                        return true;
                    }
                }
            }
            parent = p.parent();
        }
        false
    }

    fn node_text<'a>(node: Node, text: &'a str) -> &'a str {
        node_text_opt(node, text).unwrap_or("")
    }

    fn node_text_opt<'a>(node: Node, text: &'a str) -> Option<&'a str> {
        text.get(node.byte_range())
    }
}

mod python {
    use super::*;

    pub fn extract(text: &str) -> Extraction {
        let mut parser = tree_sitter::Parser::new();
        if parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .is_err()
        {
            return Extraction {
                definitions: Vec::new(),
                unreliable: true,
            };
        }
        let Some(tree) = parser.parse(text, None) else {
            return Extraction {
                definitions: Vec::new(),
                unreliable: true,
            };
        };
        let root = tree.root_node();
        let unreliable = root.has_error();
        let mut definitions = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if node.kind() == "function_definition" {
                let primary = match node.parent() {
                    Some(p) if p.kind() == "decorated_definition" => p,
                    _ => node,
                };
                if is_reliable(primary) {
                    if let Some(def) = definition(node, primary, text) {
                        definitions.push(def);
                    }
                }
                // Nested functions belong to the outer definition block.
                continue;
            }
            let mut cursor = node.walk();
            let children: Vec<Node> = node.children(&mut cursor).collect();
            stack.extend(children.into_iter().rev());
        }
        definitions.sort_by_key(|d| (d.start_line, d.end_line, d.start_byte));
        Extraction {
            definitions,
            unreliable,
        }
    }

    fn is_reliable(node: Node) -> bool {
        if node.has_error() || node.is_error() || node.is_missing() {
            return false;
        }
        let mut parent = node.parent();
        while let Some(p) = parent {
            if p.is_error() || p.is_missing() {
                return false;
            }
            parent = p.parent();
        }
        true
    }

    fn definition(node: Node, primary: Node, text: &str) -> Option<Definition> {
        let name = node_text(node.child_by_field_name("name")?, text).to_owned();
        let owner = owner_of(node, text);
        let decorations = leading_decorations(primary);
        let mut start = primary.start_byte();
        let mut start_line = primary.start_position().row as u32 + 1;
        if let Some(first) = decorations.first() {
            start = first.start_byte();
            start_line = first.start_position().row as u32 + 1;
        }
        let doc = docstring(node, text).or_else(|| comment_doc(&decorations, text));
        Some(Definition {
            name,
            owner,
            doc,
            is_test: false,
            start_byte: start,
            end_byte: node.end_byte(),
            start_line,
            end_line: node.end_position().row as u32 + 1,
        })
    }

    fn owner_of(node: Node, text: &str) -> Option<String> {
        let mut parent = node.parent();
        while let Some(p) = parent {
            match p.kind() {
                "class_definition" => {
                    return p
                        .child_by_field_name("name")
                        .and_then(|n| node_text_opt(n, text).map(str::to_owned));
                }
                "function_definition" => return None,
                _ => {}
            }
            parent = p.parent();
        }
        None
    }

    /// Contiguous comment lines directly above the definition at the same or outer indentation.
    fn leading_decorations<'a>(node: Node<'a>) -> Vec<Node<'a>> {
        let mut out = Vec::new();
        let mut current = node;
        while let Some(prev) = current.prev_named_sibling() {
            if prev.kind() != "comment" {
                break;
            }
            let contiguous = (prev.end_position().row == current.start_position().row
                && prev.end_position().column == 0)
                || prev.end_position().row + 1 == current.start_position().row;
            if !contiguous || prev.start_position().column > node.start_position().column {
                break;
            }
            out.push(prev);
            current = prev;
        }
        out.reverse();
        out
    }

    fn docstring(node: Node, text: &str) -> Option<String> {
        let body = node.child_by_field_name("body")?;
        let first = body.named_child(0)?;
        if first.kind() != "expression_statement" {
            return None;
        }
        let value = first.named_child(0)?;
        match value.kind() {
            "string" => strip_python_string(node_text(value, text)),
            "concatenated_string" => {
                let mut parts = Vec::new();
                let mut cursor = value.walk();
                for child in value.named_children(&mut cursor) {
                    if child.kind() == "string" {
                        if let Some(part) = strip_python_string(node_text(child, text)) {
                            parts.push(part);
                        }
                    }
                }
                if parts.is_empty() {
                    None
                } else {
                    Some(parts.join(""))
                }
            }
            _ => None,
        }
    }

    fn strip_python_string(raw: &str) -> Option<String> {
        let mut s = raw.trim();
        let quote = s.find(['\'', '"'])?;
        let prefix = &s[..quote];
        if !prefix
            .chars()
            .all(|c| matches!(c.to_ascii_lowercase(), 'r' | 'u' | 'b' | 'f'))
        {
            return None;
        }
        s = &s[quote..];
        let delim = if s.starts_with("\"\"\"") {
            "\"\"\""
        } else if s.starts_with("'''") {
            "'''"
        } else if s.starts_with('"') {
            "\""
        } else if s.starts_with('\'') {
            "'"
        } else {
            return None;
        };
        let body = s.strip_prefix(delim)?;
        let body = body.strip_suffix(delim).unwrap_or(body);
        if delim.len() == 3 {
            let lines: Vec<&str> = body.lines().collect();
            let indent = lines
                .iter()
                .skip(1)
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.len() - l.trim_start().len())
                .min()
                .unwrap_or(0);
            let text = lines
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    if i == 0 {
                        l.trim().to_owned()
                    } else {
                        l.get(indent..).unwrap_or(l).trim_end().to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            Some(text.trim().to_owned())
        } else {
            Some(body.to_owned())
        }
    }

    fn comment_doc(decorations: &[Node], text: &str) -> Option<String> {
        let lines: Vec<String> = decorations
            .iter()
            .filter(|d| d.kind() == "comment")
            .map(|d| {
                node_text(*d, text)
                    .trim()
                    .trim_start_matches('#')
                    .trim()
                    .to_owned()
            })
            .collect();
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }

    fn node_text<'a>(node: Node, text: &'a str) -> &'a str {
        node_text_opt(node, text).unwrap_or("")
    }

    fn node_text_opt<'a>(node: Node, text: &'a str) -> Option<&'a str> {
        text.get(node.byte_range())
    }
}

mod go {
    use super::*;

    pub fn extract(text: &str) -> Extraction {
        let mut parser = tree_sitter::Parser::new();
        if parser
            .set_language(&tree_sitter_go::LANGUAGE.into())
            .is_err()
        {
            return Extraction {
                definitions: Vec::new(),
                unreliable: true,
            };
        }
        let Some(tree) = parser.parse(text, None) else {
            return Extraction {
                definitions: Vec::new(),
                unreliable: true,
            };
        };
        let root = tree.root_node();
        let unreliable = root.has_error();
        let mut definitions = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if matches!(node.kind(), "function_declaration" | "method_declaration") {
                // Declarations without a body are signatures, not implementations.
                if node.child_by_field_name("body").is_some() && is_reliable(node) {
                    if let Some(def) = definition(node, text) {
                        definitions.push(def);
                    }
                }
                continue;
            }
            let mut cursor = node.walk();
            let children: Vec<Node> = node.children(&mut cursor).collect();
            stack.extend(children.into_iter().rev());
        }
        definitions.sort_by_key(|d| (d.start_line, d.end_line, d.start_byte));
        Extraction {
            definitions,
            unreliable,
        }
    }

    fn is_reliable(node: Node) -> bool {
        if node.has_error() || node.is_error() || node.is_missing() {
            return false;
        }
        let mut parent = node.parent();
        while let Some(p) = parent {
            if p.is_error() || p.is_missing() {
                return false;
            }
            parent = p.parent();
        }
        true
    }

    fn definition(node: Node, text: &str) -> Option<Definition> {
        let name = node_text(node.child_by_field_name("name")?, text).to_owned();
        let owner = if node.kind() == "method_declaration" {
            receiver_owner(node, text)
        } else {
            None
        };
        let decorations = leading_decorations(node);
        let (start_byte, start_line) = match decorations.first() {
            Some(first) => (first.start_byte(), first.start_position().row as u32 + 1),
            None => (node.start_byte(), node.start_position().row as u32 + 1),
        };
        Some(Definition {
            name,
            owner,
            doc: comment_doc(&decorations, text),
            is_test: false,
            start_byte,
            end_byte: node.end_byte(),
            start_line,
            end_line: node.end_position().row as u32 + 1,
        })
    }

    fn receiver_owner(node: Node, text: &str) -> Option<String> {
        let receiver = node.child_by_field_name("receiver")?;
        let param = receiver.named_child(0)?;
        let ty = param.child_by_field_name("type")?;
        direct_type_name(ty, text)
    }

    /// Receiver base type: `Client` for `Client`, `*Client` and `Client[T]`.
    fn direct_type_name(node: Node, text: &str) -> Option<String> {
        match node.kind() {
            "type_identifier" => node_text_opt(node, text).map(str::to_owned),
            "qualified_type" => node
                .child_by_field_name("name")
                .and_then(|n| node_text_opt(n, text).map(str::to_owned)),
            "pointer_type" | "generic_type" | "parenthesized_type" => node
                .child_by_field_name("type")
                .and_then(|inner| direct_type_name(inner, text))
                .or_else(|| {
                    let mut cursor = node.walk();
                    let found = node
                        .named_children(&mut cursor)
                        .find_map(|child| direct_type_name(child, text));
                    found
                }),
            _ => {
                let mut cursor = node.walk();
                let found = node
                    .named_children(&mut cursor)
                    .find_map(|child| direct_type_name(child, text));
                found
            }
        }
    }

    fn leading_decorations<'a>(node: Node<'a>) -> Vec<Node<'a>> {
        let mut out = Vec::new();
        let mut current = node;
        while let Some(prev) = current.prev_named_sibling() {
            if prev.kind() != "comment" {
                break;
            }
            let contiguous = (prev.end_position().row == current.start_position().row
                && prev.end_position().column == 0)
                || prev.end_position().row + 1 == current.start_position().row;
            if !contiguous || prev.start_position().column > node.start_position().column {
                break;
            }
            out.push(prev);
            current = prev;
        }
        out.reverse();
        out
    }

    fn comment_doc(decorations: &[Node], text: &str) -> Option<String> {
        let mut lines = Vec::new();
        for d in decorations {
            let raw = node_text(*d, text);
            let raw = raw.trim();
            if let Some(rest) = raw.strip_prefix("//") {
                lines.push(rest.trim().to_owned());
            } else if let Some(rest) = raw.strip_prefix("/*").and_then(|r| r.strip_suffix("*/")) {
                for line in rest.lines() {
                    lines.push(line.trim().trim_start_matches('*').trim().to_owned());
                }
            }
        }
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }

    fn node_text<'a>(node: Node, text: &'a str) -> &'a str {
        node_text_opt(node, text).unwrap_or("")
    }

    fn node_text_opt<'a>(node: Node, text: &'a str) -> Option<&'a str> {
        text.get(node.byte_range())
    }
}

mod java {
    use super::*;

    pub fn extract(text: &str) -> Extraction {
        let mut parser = tree_sitter::Parser::new();
        if parser
            .set_language(&tree_sitter_java::LANGUAGE.into())
            .is_err()
        {
            return Extraction {
                definitions: Vec::new(),
                unreliable: true,
            };
        }
        let Some(tree) = parser.parse(text, None) else {
            return Extraction {
                definitions: Vec::new(),
                unreliable: true,
            };
        };
        let root = tree.root_node();
        let unreliable = root.has_error();
        let mut definitions = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if node.kind() == "method_declaration" {
                // Abstract and interface declarations have no body and are not implementations.
                if node.child_by_field_name("body").is_some() && is_reliable(node) {
                    if let Some(def) = definition(node, text) {
                        definitions.push(def);
                    }
                }
                // Local classes inside a method body are not separate top-level definitions.
                continue;
            }
            let mut cursor = node.walk();
            let children: Vec<Node> = node.children(&mut cursor).collect();
            stack.extend(children.into_iter().rev());
        }
        definitions.sort_by_key(|d| (d.start_line, d.end_line, d.start_byte));
        Extraction {
            definitions,
            unreliable,
        }
    }

    fn is_reliable(node: Node) -> bool {
        if node.has_error() || node.is_error() || node.is_missing() {
            return false;
        }
        let mut parent = node.parent();
        while let Some(p) = parent {
            if p.is_error() || p.is_missing() {
                return false;
            }
            parent = p.parent();
        }
        true
    }

    fn definition(node: Node, text: &str) -> Option<Definition> {
        let name = node_text(node.child_by_field_name("name")?, text).to_owned();
        let owner = owner_of(node, text);
        let decorations = leading_decorations(node);
        let (start_byte, start_line) = match decorations.first() {
            Some(first) => (first.start_byte(), first.start_position().row as u32 + 1),
            None => (node.start_byte(), node.start_position().row as u32 + 1),
        };
        Some(Definition {
            name,
            owner,
            doc: comment_doc(&decorations, text),
            is_test: false,
            start_byte,
            end_byte: node.end_byte(),
            start_line,
            end_line: node.end_position().row as u32 + 1,
        })
    }

    fn owner_of(node: Node, text: &str) -> Option<String> {
        let mut parent = node.parent();
        while let Some(p) = parent {
            match p.kind() {
                "class_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "record_declaration"
                | "annotation_type_declaration" => {
                    return p
                        .child_by_field_name("name")
                        .and_then(|n| node_text_opt(n, text).map(str::to_owned));
                }
                "method_declaration" => return None,
                _ => {}
            }
            parent = p.parent();
        }
        None
    }

    fn leading_decorations<'a>(node: Node<'a>) -> Vec<Node<'a>> {
        let mut out = Vec::new();
        let mut current = node;
        while let Some(prev) = current.prev_named_sibling() {
            if !matches!(prev.kind(), "line_comment" | "block_comment") {
                break;
            }
            let contiguous = (prev.end_position().row == current.start_position().row
                && prev.end_position().column == 0)
                || prev.end_position().row + 1 == current.start_position().row;
            if !contiguous || prev.start_position().column > node.start_position().column {
                break;
            }
            out.push(prev);
            current = prev;
        }
        out.reverse();
        out
    }

    fn comment_doc(decorations: &[Node], text: &str) -> Option<String> {
        let mut lines = Vec::new();
        for d in decorations {
            if d.kind() != "block_comment" {
                continue;
            }
            let raw = node_text(*d, text).trim();
            if let Some(rest) = raw.strip_prefix("/**").and_then(|r| r.strip_suffix("*/")) {
                for line in rest.lines() {
                    lines.push(line.trim().trim_start_matches('*').trim().to_owned());
                }
            }
        }
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }

    fn node_text<'a>(node: Node, text: &'a str) -> &'a str {
        node_text_opt(node, text).unwrap_or("")
    }

    fn node_text_opt<'a>(node: Node, text: &'a str) -> Option<&'a str> {
        text.get(node.byte_range())
    }
}

mod ecmascript {
    use super::*;

    pub fn extract(language: tree_sitter::Language, text: &str) -> Extraction {
        let mut parser = tree_sitter::Parser::new();
        if parser.set_language(&language).is_err() {
            return Extraction {
                definitions: Vec::new(),
                unreliable: true,
            };
        }
        let Some(tree) = parser.parse(text, None) else {
            return Extraction {
                definitions: Vec::new(),
                unreliable: true,
            };
        };
        let root = tree.root_node();
        let unreliable = root.has_error();
        let mut definitions = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            match node.kind() {
                "function_declaration" | "generator_function_declaration" | "method_definition" => {
                    if (node.kind() != "method_definition" || is_class_method(node))
                        && node.child_by_field_name("body").is_some()
                        && is_reliable(node)
                    {
                        if let Some(def) = definition(node, text) {
                            definitions.push(def);
                        }
                    }
                    // Nested functions and callbacks belong to the outer definition block.
                    continue;
                }
                "variable_declarator" => {
                    if let Some((primary, arrow)) = arrow_binding(node) {
                        if is_reliable(arrow) {
                            if let Some(def) = binding_definition(node, arrow, primary, text) {
                                definitions.push(def);
                            }
                        }
                    }
                    // Only identifier-bound arrow functions are definitions; initialisers,
                    // function expressions and object literals are not traversed for definitions.
                    continue;
                }
                "function_expression" | "generator_function" | "arrow_function" => continue,
                _ => {}
            }
            let mut cursor = node.walk();
            let children: Vec<Node> = node.children(&mut cursor).collect();
            stack.extend(children.into_iter().rev());
        }
        definitions.sort_by_key(|d| (d.start_line, d.end_line, d.start_byte));
        Extraction {
            definitions,
            unreliable,
        }
    }

    fn is_reliable(node: Node) -> bool {
        if node.has_error() || node.is_error() || node.is_missing() {
            return false;
        }
        let mut parent = node.parent();
        while let Some(p) = parent {
            if p.is_error() || p.is_missing() {
                return false;
            }
            parent = p.parent();
        }
        true
    }

    /// Class methods only: object-literal and interface methods are not class methods.
    fn is_class_method(node: Node) -> bool {
        let Some(class_body) = node.parent() else {
            return false;
        };
        if class_body.kind() != "class_body" {
            return false;
        }
        class_body.parent().is_some_and(|class| {
            matches!(
                class.kind(),
                "class" | "class_declaration" | "abstract_class_declaration"
            )
        })
    }

    /// `(spanning statement, arrow function)` for `const name = (...) => ...`.
    fn arrow_binding<'a>(node: Node<'a>) -> Option<(Node<'a>, Node<'a>)> {
        let name = node.child_by_field_name("name")?;
        if name.kind() != "identifier" {
            return None;
        }
        let value = node.child_by_field_name("value")?;
        if value.kind() != "arrow_function" {
            return None;
        }
        let declaration = node.parent()?;
        if !matches!(
            declaration.kind(),
            "lexical_declaration" | "variable_declaration"
        ) {
            return None;
        }
        let mut primary = declaration;
        if let Some(parent) = primary.parent() {
            if parent.kind() == "export_statement"
                && parent.child_by_field_name("declaration") == Some(primary)
            {
                primary = parent;
            }
        }
        Some((primary, value))
    }

    fn definition(node: Node, text: &str) -> Option<Definition> {
        let name = node_text(node.child_by_field_name("name")?, text).to_owned();
        let owner = owner_of(node, text);
        let primary = outer_statement(node);
        let decorations = leading_decorations(primary);
        let (start_byte, start_line) = match decorations.first() {
            Some(first) => (first.start_byte(), first.start_position().row as u32 + 1),
            None => (
                primary.start_byte(),
                primary.start_position().row as u32 + 1,
            ),
        };
        Some(Definition {
            name,
            owner,
            doc: comment_doc(&decorations, text),
            is_test: false,
            start_byte,
            end_byte: node.end_byte(),
            start_line,
            end_line: node.end_position().row as u32 + 1,
        })
    }

    fn binding_definition(
        declarator: Node,
        arrow: Node,
        primary: Node,
        text: &str,
    ) -> Option<Definition> {
        let name = node_text(declarator.child_by_field_name("name")?, text).to_owned();
        let owner = owner_of(declarator, text);
        let decorations = leading_decorations(primary);
        let (start_byte, start_line) = match decorations.first() {
            Some(first) => (first.start_byte(), first.start_position().row as u32 + 1),
            None => (
                primary.start_byte(),
                primary.start_position().row as u32 + 1,
            ),
        };
        Some(Definition {
            name,
            owner,
            doc: comment_doc(&decorations, text),
            is_test: false,
            start_byte,
            end_byte: arrow.end_byte(),
            start_line,
            end_line: arrow.end_position().row as u32 + 1,
        })
    }

    /// `const name = arrow` inside a class field is owned by that class.
    fn owner_of(node: Node, text: &str) -> Option<String> {
        let mut parent = node.parent();
        while let Some(p) = parent {
            match p.kind() {
                "class" | "class_declaration" | "abstract_class_declaration" => {
                    return p
                        .child_by_field_name("name")
                        .and_then(|n| node_text_opt(n, text).map(str::to_owned));
                }
                "method_definition"
                | "function_declaration"
                | "generator_function_declaration"
                | "function_expression" => return None,
                _ => {}
            }
            parent = p.parent();
        }
        None
    }

    fn outer_statement(node: Node) -> Node {
        match node.parent() {
            Some(parent)
                if parent.kind() == "export_statement"
                    && parent.child_by_field_name("declaration") == Some(node) =>
            {
                parent
            }
            _ => node,
        }
    }

    fn leading_decorations<'a>(node: Node<'a>) -> Vec<Node<'a>> {
        let mut out = Vec::new();
        let mut current = node;
        while let Some(prev) = current.prev_named_sibling() {
            if prev.kind() != "comment" {
                break;
            }
            let contiguous = (prev.end_position().row == current.start_position().row
                && prev.end_position().column == 0)
                || prev.end_position().row + 1 == current.start_position().row;
            if !contiguous || prev.start_position().column > node.start_position().column {
                break;
            }
            out.push(prev);
            current = prev;
        }
        out.reverse();
        out
    }

    fn comment_doc(decorations: &[Node], text: &str) -> Option<String> {
        let mut lines = Vec::new();
        for d in decorations {
            let raw = node_text(*d, text).trim();
            if let Some(rest) = raw.strip_prefix("/**").and_then(|r| r.strip_suffix("*/")) {
                for line in rest.lines() {
                    lines.push(line.trim().trim_start_matches('*').trim().to_owned());
                }
            }
        }
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }

    fn node_text<'a>(node: Node, text: &'a str) -> &'a str {
        node_text_opt(node, text).unwrap_or("")
    }

    fn node_text_opt<'a>(node: Node, text: &'a str) -> Option<&'a str> {
        text.get(node.byte_range())
    }
}
