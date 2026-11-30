use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, ensure};

const ASSETS: [&[u8]; 4] = [
    b"efi/microsoft/boot/efisys.bin",
    b"efi/microsoft/boot/efisys_noprompt.bin",
    b"sources/install.wim",
    b"sources/install.esd",
];

pub fn write_paths(path: &Path, mut out: impl Write) -> Result<()> {
    let listing = fs::read(path).context("cannot read ISO listing")?;
    let mut paths = [None; ASSETS.len()];
    let lines: Vec<_> = listing
        .split(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .collect();
    for record in lines.split(|line| line.is_empty()) {
        let Some(path) = field(record, b"Path = ") else {
            continue;
        };
        let normalized: Vec<_> = path
            .iter()
            .map(|byte| {
                if *byte == b'\\' {
                    b'/'
                } else {
                    byte.to_ascii_lowercase()
                }
            })
            .collect();
        let Some(index) = ASSETS.iter().position(|asset| *asset == normalized) else {
            continue;
        };
        ensure!(paths[index].is_none(), "duplicate required asset in ISO");
        let size = field(record, b"Size = ").unwrap_or_default();
        ensure!(
            matches!(size.first(), Some(b'1'..=b'9'))
                && size.iter().all(u8::is_ascii_digit)
                && !record.contains(&b"Folder = +".as_slice()),
            "required ISO asset is not a regular nonempty file"
        );
        paths[index] = Some(path);
    }

    let [original, replacement, wim, esd] = paths;
    let image = match (wim, esd) {
        (Some(path), None) | (None, Some(path)) => path,
        _ => anyhow::bail!(
            "need exactly one sources/install.wim or install.esd (split WIMs are unsupported)"
        ),
    };
    let original = original.context("source ISO is missing efi/microsoft/boot/efisys.bin")?;
    let replacement =
        replacement.context("source ISO is missing efi/microsoft/boot/efisys_noprompt.bin")?;
    for path in [original, replacement, image] {
        out.write_all(path)?;
        out.write_all(b"\0")?;
    }
    out.flush()?;
    Ok(())
}

fn field<'a>(record: &[&'a [u8]], prefix: &[u8]) -> Option<&'a [u8]> {
    record.iter().find_map(|line| line.strip_prefix(prefix))
}
