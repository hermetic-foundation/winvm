use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use roxmltree::{Document, Node};

pub fn select<'a>(path: &Path, preferred: &'a str, alternate: &'a str) -> Result<&'a str> {
    let raw = fs::read(path).context("cannot read WIM metadata")?;
    let xml = decode(&raw).context("invalid Unicode in image metadata")?;
    ensure!(!xml.contains("<!"), "unsupported WIM XML declarations");
    let document = Document::parse(&xml).context("invalid WIM image metadata")?;
    let root = document.root_element();
    ensure!(root.has_tag_name("WIM"), "invalid WIM image metadata");
    let images = root.children().filter(|node| {
        node.has_tag_name("IMAGE")
            && node.attribute("INDEX").is_some_and(|index| {
                !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
            })
    });
    let matches = |name| {
        images
            .clone()
            .filter(move |&image| leaf_text(image, "NAME") == Some(name))
    };
    let mut selected_name = preferred;
    let mut selected = matches(preferred);
    let mut image = selected.next();
    if image.is_none() && !alternate.is_empty() {
        selected_name = alternate;
        selected = matches(alternate);
        image = selected.next();
    }
    let image = image.context("expected image name must match exactly one installation image")?;
    ensure!(
        selected.next().is_none(),
        "expected image name must match exactly one installation image"
    );
    ensure!(
        element(image, "WINDOWS").and_then(|windows| leaf_text(windows, "ARCH")) == Some("9"),
        "selected installation image is not x64 (WINDOWS/ARCH must be 9)"
    );
    Ok(selected_name)
}

fn decode(raw: &[u8]) -> Result<String> {
    let Some(utf16) = raw.strip_prefix(b"\xff\xfe") else {
        return Ok(std::str::from_utf8(raw)?.to_owned());
    };
    let (units, tail) = utf16.as_chunks::<2>();
    ensure!(tail.is_empty(), "truncated UTF-16 code unit");
    let units: Vec<_> = units.iter().copied().map(u16::from_le_bytes).collect();
    Ok(String::from_utf16(&units)?)
}

fn element<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children().find(|child| child.has_tag_name(name))
}

fn leaf_text<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<&'a str> {
    let text = element(node, name)?.first_child()?;
    if text.is_text() && text.next_sibling().is_none() {
        text.text()
    } else {
        None
    }
}
