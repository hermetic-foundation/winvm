use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, ensure};

pub fn render(
    template: &Path,
    account: &str,
    password: &Path,
    image: &str,
    mut out: impl Write,
) -> Result<()> {
    let bytes = fs::read(password).context("cannot read password file")?;
    let password = std::str::from_utf8(&bytes).context("password must be valid UTF-8")?;
    let password = password
        .strip_suffix("\r\n")
        .or_else(|| password.strip_suffix('\n'))
        .unwrap_or(password);
    ensure!(
        !password.is_empty() && !password.contains(['\r', '\n']),
        "password file must contain one nonempty UTF-8 line"
    );
    ensure!(
        [account, password, image]
            .into_iter()
            .all(|text| text.chars().all(xml_character)),
        "input contains a character forbidden in XML 1.0"
    );
    validate_account(account)?;
    ensure!(
        !image.is_empty() && !image.contains(['\r', '\n']),
        "expected image name must be nonempty and single-line"
    );

    let template = fs::read_to_string(template).context("cannot read answer template")?;
    let values = [
        ("ACCOUNT@@", escape(account)),
        ("PASSWORD@@", escape(password)),
        ("IMAGE@@", escape(image)),
    ];
    let mut rest = template.as_str();
    while let Some((literal, token)) = rest.split_once("@@") {
        out.write_all(literal.as_bytes())?;
        if let Some((tail, value)) = values
            .iter()
            .find_map(|(name, value)| token.strip_prefix(name).map(|tail| (tail, value)))
        {
            out.write_all(value.as_bytes())?;
            rest = tail;
        } else {
            out.write_all(b"@@")?;
            rest = token;
        }
    }
    out.write_all(rest.as_bytes())?;
    out.flush().context("cannot write answer file")
}

fn validate_account(account: &str) -> Result<()> {
    let reserved = [
        "Administrator",
        "Guest",
        "DefaultAccount",
        "WDAGUtilityAccount",
        "SYSTEM",
        "NONE",
    ];
    // Unicode case folding maps these characters to s and st in the reserved names.
    let folded = account.replace('ſ', "s").replace(['ﬅ', 'ﬆ'], "st");
    ensure!(
        !account.is_empty()
            && account.encode_utf16().count() <= 20
            && !account
                .contains(|c| matches!(c, '\0'..='\u{1f}') || "\"/\\[]:;|=,+*?<>@".contains(c))
            && !account.ends_with([' ', '.'])
            && !reserved
                .iter()
                .any(|name| folded.eq_ignore_ascii_case(name)),
        "invalid local account name (1-20 characters, Windows account-name rules)"
    );
    Ok(())
}

fn xml_character(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | ' '..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
}

fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            c => escaped.push(c),
        }
    }
    escaped
}
