//! The edit-xml step (SPEC 9.14): set, add, or remove elements and
//! attributes in an XML file while leaving every other byte of it alone.
//!
//! The file is parsed (strictly; malformed XML is refused) only to find the
//! byte ranges of what an op addresses. Only those ranges are rewritten, so
//! the declaration, comments, attribute order and quoting, indentation, line
//! endings, entity spellings, and the file's encoding all survive. Nothing is
//! re-serialized.
//!
//! Paths name elements from the root, separated by `/`, and compare by local
//! name, so namespace prefixes and `xmlns` declarations don't get in the way.
//! A segment may carry selectors, `[@attr=value]` and `[.=text]`, as edit-json
//! paths do.

use std::ops::Range;
use std::path::Path;

use anyhow::{bail, Context as _, Result};
use roxmltree::{Document, Node, ParsingOptions};
use serde_json::Value;

use crate::textfile::{newline_of, write_atomic, TextFile};
use crate::types::{XmlOp, XmlOpKind};

/// One `/`-separated step of a path: an element's local name and the
/// selectors that narrow it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub name: String,
    pub selectors: Vec<Selector>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    /// `[@name=value]`: the attribute (by local name) has exactly the value.
    Attribute(String, String),
    /// `[.=value]`: the element's own text, trimmed, is the value.
    Text(String),
}

/// Whether `name` can be an element or attribute name in a path: an XML
/// name without a namespace prefix (paths compare by local name).
pub fn is_local_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let start_ok = |c: char| c.is_alphabetic() || c == '_';
    let rest_ok = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '\u{B7}');
    start_ok(first) && chars.all(rest_ok)
}

/// Parse an edit-xml path. The error says what is wrong with it.
pub fn parse_path(path: &str) -> std::result::Result<Vec<Segment>, String> {
    if path.trim().is_empty() {
        return Err("must not be empty".into());
    }
    let mut segments = Vec::new();
    let mut rest = path;
    loop {
        let name_end = rest.find(['[', '/']).unwrap_or(rest.len());
        let name = &rest[..name_end];
        if name.contains(':') {
            return Err(format!(
                "\"{name}\": leave out the namespace prefix; names compare by local name"
            ));
        }
        if !is_local_name(name) {
            return Err(if name.is_empty() {
                "has an empty element name (two /, or a / at either end)".into()
            } else {
                format!("\"{name}\" is not an element name")
            });
        }
        rest = &rest[name_end..];
        let mut selectors = Vec::new();
        while let Some(after) = rest.strip_prefix('[') {
            let Some(close) = after.find(']') else {
                return Err(format!("unclosed selector after \"{name}\""));
            };
            let body = &after[..close];
            let Some((key, value)) = body.split_once('=') else {
                return Err(format!(
                    "selector [{body}] needs =, as in [@id=value] or [.=text]"
                ));
            };
            if key == "." {
                selectors.push(Selector::Text(value.to_string()));
            } else if let Some(attr) = key.strip_prefix('@') {
                if attr.contains(':') || !is_local_name(attr) {
                    return Err(format!(
                        "selector [{body}]: \"{attr}\" is not an attribute name (no prefix)"
                    ));
                }
                selectors.push(Selector::Attribute(attr.to_string(), value.to_string()));
            } else {
                return Err(format!(
                    "selector [{body}] must start with @ (an attribute) or . (the text)"
                ));
            }
            rest = &after[close + 1..];
        }
        segments.push(Segment {
            name: name.to_string(),
            selectors,
        });
        if rest.is_empty() {
            return Ok(segments);
        }
        match rest.strip_prefix('/') {
            Some(next) => rest = next,
            None => return Err(format!("unexpected \"{rest}\" after a selector")),
        }
    }
}

/// The text an op writes: a string, number, or boolean.
pub fn value_text(value: &Value) -> Result<String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Number(_) | Value::Bool(_) => Ok(value.to_string()),
        _ => bail!("XML values must be a string, number, or boolean"),
    }
}

/// An element's own text: its text and CDATA children, decoded.
fn own_text(node: Node) -> String {
    node.children()
        .filter(|c| c.is_text())
        .filter_map(|c| c.text())
        .collect()
}

fn segment_matches(node: Node, segment: &Segment) -> bool {
    node.is_element()
        && node.tag_name().name() == segment.name
        && segment.selectors.iter().all(|sel| match sel {
            Selector::Attribute(name, value) => node
                .attributes()
                .any(|a| a.name() == name && a.value() == value),
            Selector::Text(value) => own_text(node).trim() == value.trim(),
        })
}

/// Every element the path reaches, in document order.
fn find<'a, 'input>(doc: &'a Document<'input>, segments: &[Segment]) -> Vec<Node<'a, 'input>> {
    let Some((first, rest)) = segments.split_first() else {
        return Vec::new();
    };
    let root = doc.root_element();
    let mut found = if segment_matches(root, first) {
        vec![root]
    } else {
        Vec::new()
    };
    for segment in rest {
        found = found
            .iter()
            .flat_map(|n| n.children().filter(|c| segment_matches(*c, segment)))
            .collect();
    }
    found
}

/// Where an element's tags sit in the source.
struct Tags {
    /// The element's name as written, prefix included.
    qname: Range<usize>,
    /// The `>` that closes the start tag (for `<x/>`, the `>` after `/`).
    close: usize,
    self_closing: bool,
    /// Where the end tag `</x>` starts; the start tag's close for `<x/>`.
    end_tag: usize,
}

impl Tags {
    fn of(src: &str, node: Node) -> Tags {
        let range = node.range();
        let bytes = src.as_bytes();
        let name_start = range.start + 1;
        let mut i = name_start;
        while i < range.end && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>') {
            i += 1;
        }
        let qname = name_start..i;
        // Find the start tag's `>`, stepping over quoted attribute values,
        // which may hold `>` themselves.
        let mut quote = None;
        while i < range.end {
            match (quote, bytes[i]) {
                (Some(q), b) if b == q => quote = None,
                (None, b @ (b'"' | b'\'')) => quote = Some(b),
                (None, b'>') => break,
                _ => {}
            }
            i += 1;
        }
        let close = i;
        let self_closing = bytes[close - 1] == b'/';
        let end_tag = if self_closing {
            close
        } else {
            // Nothing after the end tag's `</` can contain `</` again.
            range.start
                + src[range.clone()]
                    .rfind("</")
                    .expect("a non-empty element has an end tag")
        };
        Tags {
            qname,
            close,
            self_closing,
            end_tag,
        }
    }

    /// The content between the start and end tags (empty for `<x/>`).
    fn content(&self) -> Range<usize> {
        if self.self_closing {
            self.close..self.close
        } else {
            self.close + 1..self.end_tag
        }
    }

    /// Where a new attribute goes: after the last non-space before `>` or `/>`.
    fn attribute_insert(&self, src: &str) -> usize {
        let end = if self.self_closing {
            self.close - 1
        } else {
            self.close
        };
        src[..end].trim_end_matches([' ', '\t', '\r', '\n']).len()
    }
}

/// The spaces and tabs before `pos` on its line, when nothing else precedes
/// it there.
fn line_indent(src: &str, pos: usize) -> Option<&str> {
    let line_start = src[..pos].rfind('\n').map_or(0, |i| i + 1);
    let before = &src[line_start..pos];
    before
        .chars()
        .all(|c| c == ' ' || c == '\t')
        .then_some(before)
}

/// The indentation one level deeper than `parent`'s: the step from its
/// parent's indentation to its own, else the first indented line's.
fn indent_unit(src: &str, parent: Node) -> String {
    let own = line_indent(src, parent.range().start);
    let outer = parent
        .parent_element()
        .and_then(|g| line_indent(src, g.range().start));
    if let (Some(own), Some(outer)) = (own, outer) {
        if own.len() > outer.len() && own.starts_with(outer) {
            return own[outer.len()..].to_string();
        }
    }
    for line in src.lines() {
        let body = line.trim_start_matches([' ', '\t']);
        if body.len() < line.len() && body.starts_with('<') {
            return line[..line.len() - body.len()].to_string();
        }
    }
    "  ".to_string()
}

fn escape_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_attribute(value: &str, quote: char) -> String {
    let escaped = escape_text(value);
    if quote == '\'' {
        escaped.replace('\'', "&apos;")
    } else {
        escaped.replace('"', "&quot;")
    }
}

/// An element's range widened to its whole line when it stands alone there,
/// so removing it leaves no blank line.
fn removal_range(src: &str, range: Range<usize>) -> Range<usize> {
    let Some(indent) = line_indent(src, range.start) else {
        return range;
    };
    let line_end = src[range.end..]
        .find('\n')
        .map_or(src.len(), |i| range.end + i + 1);
    if src[range.end..line_end].trim().is_empty() {
        range.start - indent.len()..line_end
    } else {
        range
    }
}

/// What one op does to the source: replacements at byte ranges.
fn plan_op(
    src: &str,
    doc: &Document,
    op: &XmlOp,
    segments: &[Segment],
) -> Result<Vec<(Range<usize>, String)>> {
    let mut edits = Vec::new();
    match op.op {
        XmlOpKind::Set => {
            let value = value_text(op.value.as_ref().context("set requires a value")?)?;
            let targets = find(doc, segments);
            if targets.is_empty() {
                if op.optional {
                    return Ok(edits);
                }
                bail!("no element matches {}", op.path);
            }
            for node in targets {
                let tags = Tags::of(src, node);
                match &op.attribute {
                    Some(name) => match node.attributes().find(|a| a.name() == name) {
                        Some(attr) if attr.value() == value => {}
                        Some(attr) => {
                            let range = attr.range_value();
                            let quote = src[..range.start].chars().next_back().unwrap_or('"');
                            edits.push((range, escape_attribute(&value, quote)));
                        }
                        None => {
                            let at = tags.attribute_insert(src);
                            edits.push((
                                at..at,
                                format!(" {name}=\"{}\"", escape_attribute(&value, '"')),
                            ));
                        }
                    },
                    None => {
                        if node.children().any(|c| !c.is_text()) {
                            bail!(
                                "{}: <{}> holds more than text (elements, comments, or processing instructions); set replaces only text",
                                op.path,
                                node.tag_name().name()
                            );
                        }
                        if own_text(node) == value {
                            continue;
                        }
                        if tags.self_closing {
                            let from = tags.attribute_insert(src);
                            let qname = &src[tags.qname.clone()];
                            edits.push((
                                from..tags.close + 1,
                                format!(">{}</{qname}>", escape_text(&value)),
                            ));
                        } else {
                            edits.push((tags.content(), escape_text(&value)));
                        }
                    }
                }
            }
        }
        XmlOpKind::Remove => {
            for node in find(doc, segments) {
                match &op.attribute {
                    Some(name) => {
                        if let Some(attr) = node.attributes().find(|a| a.name() == name) {
                            let range = attr.range();
                            let start = src[..range.start]
                                .trim_end_matches([' ', '\t', '\r', '\n'])
                                .len();
                            edits.push((start..range.end, String::new()));
                        }
                    }
                    None => edits.push((removal_range(src, node.range()), String::new())),
                }
            }
        }
        XmlOpKind::AppendUnique => {
            let value = value_text(
                op.value
                    .as_ref()
                    .context("append-unique requires a value")?,
            )?;
            let (child, parent_path) = segments
                .split_last()
                .context("append-unique needs a path")?;
            let parents = find(doc, parent_path);
            if parents.is_empty() {
                if op.optional {
                    return Ok(edits);
                }
                bail!(
                    "no element matches {}, so {} has nowhere to go",
                    parent_path_text(&op.path),
                    op.path
                );
            }
            let newline = newline_of(src);
            for parent in parents {
                let elements: Vec<Node> = parent.children().filter(|c| c.is_element()).collect();
                let same: Vec<&Node> = elements
                    .iter()
                    .filter(|c| c.tag_name().name() == child.name)
                    .collect();
                if same.iter().any(|c| own_text(**c).trim() == value.trim()) {
                    continue;
                }
                let parent_tags = Tags::of(src, parent);
                let prefix = |tags: &Tags| {
                    let q = &src[tags.qname.clone()];
                    q.split_once(':')
                        .map(|(p, _)| format!("{p}:"))
                        .unwrap_or_default()
                };
                // A new element takes the prefix its siblings are written
                // with, or its parent's.
                let qname = match same.last() {
                    Some(sibling) => src[Tags::of(src, **sibling).qname].to_string(),
                    None => format!("{}{}", prefix(&parent_tags), child.name),
                };
                let element = format!("<{qname}>{}</{qname}>", escape_text(&value));
                // After the last sibling of that name, else the last child
                // element, on a line of its own when that one is.
                if let Some(after) = same.last().map(|n| **n).or(elements.last().copied()) {
                    let end = after.range().end;
                    let text = match line_indent(src, after.range().start) {
                        Some(indent) => format!("{newline}{indent}{element}"),
                        None => element,
                    };
                    edits.push((end..end, text));
                    continue;
                }
                let parent_qname = &src[parent_tags.qname.clone()];
                let parent_indent = line_indent(src, parent.range().start);
                let unit = indent_unit(src, parent);
                if parent_tags.self_closing {
                    let from = parent_tags.attribute_insert(src);
                    let text = match parent_indent {
                        Some(ind) => {
                            format!(">{newline}{ind}{unit}{element}{newline}{ind}</{parent_qname}>")
                        }
                        None => format!(">{element}</{parent_qname}>"),
                    };
                    edits.push((from..parent_tags.close + 1, text));
                    continue;
                }
                let content = parent_tags.content();
                match line_indent(src, parent_tags.end_tag) {
                    // The end tag starts its own line: the new element goes
                    // on a line before it.
                    Some(end_indent) if src[content.clone()].contains('\n') => {
                        let at = parent_tags.end_tag - end_indent.len();
                        edits.push((at..at, format!("{end_indent}{unit}{element}{newline}")));
                    }
                    _ => match parent_indent {
                        Some(ind) if src[content.clone()].trim().is_empty() => edits.push((
                            content,
                            format!("{newline}{ind}{unit}{element}{newline}{ind}"),
                        )),
                        _ => edits.push((parent_tags.end_tag..parent_tags.end_tag, element)),
                    },
                }
            }
        }
    }
    Ok(edits)
}

fn parent_path_text(path: &str) -> &str {
    // The path up to its last `/` outside a selector.
    let mut depth = 0;
    let mut last = 0;
    for (i, c) in path.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth -= 1,
            '/' if depth == 0 => last = i,
            _ => {}
        }
    }
    &path[..last]
}

fn apply_edits(src: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    edits.sort_by_key(|(r, _)| std::cmp::Reverse((r.start, r.end)));
    let mut out = src.to_string();
    for (range, text) in edits {
        out.replace_range(range, &text);
    }
    out
}

/// Apply `ops` in order to an XML text, each to the result of the one
/// before. `file` names it in errors.
pub fn edit_text(text: &str, ops: &[XmlOp], file: &Path) -> Result<String> {
    let mut src = text.to_string();
    for op in ops {
        let segments =
            parse_path(&op.path).map_err(|e| anyhow::anyhow!("path \"{}\" {e}", op.path))?;
        let options = ParsingOptions {
            allow_dtd: true,
            ..ParsingOptions::default()
        };
        let doc = Document::parse_with_options(&src, options)
            .map_err(|e| anyhow::anyhow!("{} is not well-formed XML: {e}", file.display()))?;
        let edits = plan_op(&src, &doc, op, &segments)
            .with_context(|| format!("edit-xml on {}", file.display()))?;
        if !edits.is_empty() {
            src = apply_edits(&src, edits);
        }
    }
    Ok(src)
}

/// Apply `ops` to `file`. Writes only when something changed (a file that
/// already holds the values keeps its timestamp), atomically.
pub fn apply_ops(file: &Path, ops: &[XmlOp]) -> Result<bool> {
    if !file.exists() {
        bail!("{} does not exist", file.display());
    }
    let mut doc = TextFile::read(file)?;
    let edited = edit_text(&doc.text, ops, file)?;
    if edited == doc.text {
        return Ok(false);
    }
    doc.text = edited;
    write_atomic(file, &doc.encode()?)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ops(v: serde_json::Value) -> Vec<XmlOp> {
        serde_json::from_value(v).unwrap()
    }

    fn edit(text: &str, o: serde_json::Value) -> String {
        edit_text(text, &ops(o), Path::new("test.xml")).unwrap()
    }

    fn edit_err(text: &str, o: serde_json::Value) -> String {
        format!(
            "{:#}",
            edit_text(text, &ops(o), Path::new("test.xml")).unwrap_err()
        )
    }

    const AIR: &str = "<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"no\"?>\n\
<application xmlns=\"http://ns.adobe.com/air/application/32.0\">\n\
\t<!-- <content>commented.swf</content> -->\n\
\t<id>TheBannerSaga2</id>\n\
\t<initialWindow>\n\
\t\t<content>app.game-saga2.air.swf</content>\n\
\t\t<visible>true</visible>\n\
\t</initialWindow>\n\
</application>\n";

    #[test]
    fn set_replaces_only_the_text_under_a_default_namespace() {
        let out = edit(
            AIR,
            serde_json::json!([
                { "op": "set", "path": "application/initialWindow/content", "value": "bsa/boot.swf" }
            ]),
        );
        assert_eq!(
            out,
            AIR.replace(
                "<content>app.game-saga2.air.swf</content>",
                "<content>bsa/boot.swf</content>"
            )
        );
        // Setting it again changes nothing.
        let again = edit(
            &out,
            serde_json::json!([
                { "op": "set", "path": "application/initialWindow/content", "value": "bsa/boot.swf" }
            ]),
        );
        assert_eq!(again, out);
    }

    #[test]
    fn prefixed_elements_match_by_local_name_and_keep_their_prefix() {
        let src = "<a:root xmlns:a=\"urn:a\"><a:item>1</a:item><a:empty/></a:root>";
        let out = edit(
            src,
            serde_json::json!([
                { "op": "set", "path": "root/item", "value": 2 },
                { "op": "set", "path": "root/empty", "value": true }
            ]),
        );
        assert_eq!(
            out,
            "<a:root xmlns:a=\"urn:a\"><a:item>2</a:item><a:empty>true</a:empty></a:root>"
        );
    }

    #[test]
    fn set_applies_to_every_match_and_selectors_narrow_it() {
        let src = "<mods>\r\n  <mod id=\"a\" on=\"0\">x</mod>\r\n  <mod id='b' on='0'>y</mod>\r\n  <mod id=\"c\">y</mod>\r\n</mods>\r\n";
        let out = edit(
            src,
            serde_json::json!([
                { "op": "set", "path": "mods/mod[@id=b]", "attribute": "on", "value": "1>2 & 'q'" },
                { "op": "set", "path": "mods/mod[.=y]", "attribute": "seen", "value": "yes" },
                { "op": "set", "path": "mods/mod", "attribute": "on", "value": "0" }
            ]),
        );
        assert_eq!(
            out,
            "<mods>\r\n  <mod id=\"a\" on=\"0\">x</mod>\r\n  <mod id='b' on='0' seen=\"yes\">y</mod>\r\n  <mod id=\"c\" seen=\"yes\" on=\"0\">y</mod>\r\n</mods>\r\n"
        );
        // The value set first was escaped for its single quotes.
        let first = edit(
            src,
            serde_json::json!([
                { "op": "set", "path": "mods/mod[@id=b]", "attribute": "on", "value": "1>2 & 'q'" }
            ]),
        );
        assert!(first.contains("on='1&gt;2 &amp; &apos;q&apos;'"), "{first}");
    }

    #[test]
    fn set_escapes_text_and_replaces_cdata() {
        let src = "<r><a><![CDATA[old <stuff>]]></a><b></b></r>";
        let out = edit(
            src,
            serde_json::json!([
                { "op": "set", "path": "r/a", "value": "x < y & z" },
                { "op": "set", "path": "r/b", "value": "filled" }
            ]),
        );
        assert_eq!(out, "<r><a>x &lt; y &amp; z</a><b>filled</b></r>");
    }

    #[test]
    fn set_refuses_an_element_holding_more_than_text_and_a_missing_one() {
        let src = "<r><a><b>1</b></a></r>";
        assert!(edit_err(
            src,
            serde_json::json!([{ "op": "set", "path": "r/a", "value": "x" }])
        )
        .contains("holds more than text"));
        assert!(edit_err(
            src,
            serde_json::json!([{ "op": "set", "path": "r/missing", "value": "x" }])
        )
        .contains("no element matches r/missing"));
        // The root must match too.
        assert!(edit_err(
            src,
            serde_json::json!([{ "op": "set", "path": "other/a", "value": "x" }])
        )
        .contains("no element matches"));
        // optional skips it.
        let out = edit(
            src,
            serde_json::json!([{ "op": "set", "path": "r/missing", "value": "x", "optional": true }]),
        );
        assert_eq!(out, src);
    }

    #[test]
    fn attribute_values_holding_gt_do_not_confuse_the_tag_scan() {
        let src = "<r><a test=\"x > y\" other='/'/></r>";
        let out = edit(
            src,
            serde_json::json!([{ "op": "set", "path": "r/a", "value": "t" }]),
        );
        assert_eq!(out, "<r><a test=\"x > y\" other='/'>t</a></r>");
        let out = edit(
            src,
            serde_json::json!([{ "op": "set", "path": "r/a", "attribute": "n", "value": "1" }]),
        );
        assert_eq!(out, "<r><a test=\"x > y\" other='/' n=\"1\"/></r>");
    }

    const MODS: &str = "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<ModsConfigData>\n  <version>1.6</version>\n  <activeMods>\n    <li>brrainz.harmony</li>\n    <li>ludeon.rimworld</li>\n  </activeMods>\n  <knownExpansions />\n</ModsConfigData>\n";

    #[test]
    fn append_unique_adds_after_the_last_sibling_with_its_indentation() {
        let src = &MODS[3..]; // without the BOM, as TextFile gives it
        let out = edit(
            src,
            serde_json::json!([
                { "op": "append-unique", "path": "ModsConfigData/activeMods/li", "value": "rashad.access" },
                { "op": "append-unique", "path": "ModsConfigData/activeMods/li", "value": "ludeon.rimworld" }
            ]),
        );
        assert_eq!(
            out,
            src.replace(
                "<li>ludeon.rimworld</li>\n",
                "<li>ludeon.rimworld</li>\n    <li>rashad.access</li>\n"
            )
        );
        let back = edit(
            &out,
            serde_json::json!([
                { "op": "remove", "path": "ModsConfigData/activeMods/li[.=rashad.access]" }
            ]),
        );
        assert_eq!(back, src);
    }

    #[test]
    fn append_unique_into_empty_parents() {
        let out = edit(
            "<root>\n  <list>\n  </list>\n  <none/>\n  <blank></blank>\n</root>\n",
            serde_json::json!([
                { "op": "append-unique", "path": "root/list/li", "value": "a" },
                { "op": "append-unique", "path": "root/none/li", "value": "b" },
                { "op": "append-unique", "path": "root/blank/li", "value": "c" }
            ]),
        );
        assert_eq!(
            out,
            "<root>\n  <list>\n    <li>a</li>\n  </list>\n  <none>\n    <li>b</li>\n  </none>\n  <blank>\n    <li>c</li>\n  </blank>\n</root>\n"
        );
        // A one-line document stays on one line.
        let out = edit(
            "<r><l><x>1</x></l><e/></r>",
            serde_json::json!([
                { "op": "append-unique", "path": "r/l/li", "value": "a" },
                { "op": "append-unique", "path": "r/e/li", "value": "b" }
            ]),
        );
        assert_eq!(out, "<r><l><x>1</x><li>a</li></l><e><li>b</li></e></r>");
        assert!(edit_err(
            "<r/>",
            serde_json::json!([{ "op": "append-unique", "path": "r/l/li", "value": "a" }])
        )
        .contains("no element matches r/l"));
    }

    #[test]
    fn remove_takes_elements_with_their_line_and_attributes() {
        let src = "<r>\r\n\t<a k=\"1\" drop=\"x\">1</a>\r\n\t<b>2</b> <b>3</b>\r\n</r>";
        let out = edit(
            src,
            serde_json::json!([
                { "op": "remove", "path": "r/a", "attribute": "drop" },
                { "op": "remove", "path": "r/b[.=3]" },
                { "op": "remove", "path": "r/missing" }
            ]),
        );
        assert_eq!(out, "<r>\r\n\t<a k=\"1\">1</a>\r\n\t<b>2</b> \r\n</r>");
        let out = edit(&out, serde_json::json!([{ "op": "remove", "path": "r/a" }]));
        assert_eq!(out, "<r>\r\n\t<b>2</b> \r\n</r>");
    }

    #[test]
    fn doctype_and_comments_survive_and_malformed_xml_is_refused() {
        let src = "<?xml version=\"1.0\"?>\n<!DOCTYPE plist SYSTEM \"http://example.invalid/x.dtd\">\n<!-- keep -->\n<plist><v>1</v></plist>\n";
        let out = edit(
            src,
            serde_json::json!([{ "op": "set", "path": "plist/v", "value": 2 }]),
        );
        assert_eq!(out, src.replace("<v>1</v>", "<v>2</v>"));
        assert!(edit_err(
            "<r><a></r>",
            serde_json::json!([{ "op": "set", "path": "r/a", "value": 1 }])
        )
        .contains("not well-formed"));
    }

    #[test]
    fn paths_parse_with_selectors_and_reject_mistakes() {
        assert_eq!(
            parse_path("a/b[@id=x/y][.=t]").unwrap(),
            vec![
                Segment {
                    name: "a".into(),
                    selectors: vec![]
                },
                Segment {
                    name: "b".into(),
                    selectors: vec![
                        Selector::Attribute("id".into(), "x/y".into()),
                        Selector::Text("t".into())
                    ]
                },
            ]
        );
        assert!(parse_path("system.web/add").is_ok());
        for bad in [
            "", "a//b", "/a", "a/", "a:b", "a[id=x]", "a[@id]", "a[@id=x", "a[.=x]b", "1a",
        ] {
            assert!(parse_path(bad).is_err(), "{bad}");
        }
    }

    fn utf16le(text: &str) -> Vec<u8> {
        let mut out = vec![0xFF, 0xFE];
        out.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        out
    }

    #[test]
    fn files_keep_their_bom_and_encoding_and_unchanged_ones_are_not_rewritten() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("ModsConfig.xml");
        std::fs::write(&f, MODS).unwrap();
        let add = ops(
            serde_json::json!([{ "op": "append-unique", "path": "ModsConfigData/activeMods/li", "value": "x" }]),
        );
        assert!(apply_ops(&f, &add).unwrap());
        let written = std::fs::read_to_string(&f).unwrap();
        assert!(
            written.starts_with('\u{feff}') && written.contains("    <li>x</li>\n"),
            "{written}"
        );
        assert!(!apply_ops(&f, &add).unwrap());

        let g = tmp.path().join("u16.xml");
        std::fs::write(
            &g,
            utf16le("<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n<r><n>Café</n></r>"),
        )
        .unwrap();
        assert!(apply_ops(
            &g,
            &ops(serde_json::json!([{ "op": "set", "path": "r/n", "value": "Thé" }]))
        )
        .unwrap());
        assert_eq!(
            std::fs::read(&g).unwrap(),
            utf16le("<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n<r><n>Thé</n></r>")
        );

        let h = tmp.path().join("latin1.xml");
        std::fs::write(&h, b"<r><n>Caf\xE9</n><m>1</m></r>").unwrap();
        assert!(apply_ops(
            &h,
            &ops(serde_json::json!([{ "op": "set", "path": "r/m", "value": 2 }]))
        )
        .unwrap());
        assert_eq!(std::fs::read(&h).unwrap(), b"<r><n>Caf\xE9</n><m>2</m></r>");

        let bad = tmp.path().join("bad.xml");
        std::fs::write(&bad, b"<r><a></r>").unwrap();
        assert!(apply_ops(
            &bad,
            &ops(serde_json::json!([{ "op": "set", "path": "r/a", "value": 1 }]))
        )
        .is_err());
        assert_eq!(std::fs::read(&bad).unwrap(), b"<r><a></r>");
        assert!(apply_ops(&tmp.path().join("absent.xml"), &add).is_err());
    }
}
