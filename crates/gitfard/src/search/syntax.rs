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
