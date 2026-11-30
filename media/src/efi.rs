use anyhow::{Context, Result, ensure};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::Path;

const ISO_SECTOR: u64 = 2048;
const FAT_SECTOR: u64 = 512;
const ENTRY_SIZE: usize = 32;
const CATALOG_LIMIT: u64 = 65_536;
const EFI_PLATFORM: u8 = 0xef;

pub fn patch(iso: &Path, original: &Path, replacement: &Path) -> Result<()> {
    let original = read_fat_image(original)?;
    let replacement = read_fat_image(replacement)?;
    ensure!(
        original.len() == replacement.len(),
        "efisys.bin and efisys_noprompt.bin must have identical sizes"
    );
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(iso)
        .context("cannot open staged ISO for EFI patch")?;
    let size = file.metadata()?.len();
    let iso = Iso { file, size };
    let target = iso.efi_offset(original.len() as u64)?;

    let mut active = vec![0; original.len()];
    iso.read_at(target, &mut active)?;
    ensure!(
        active == original || active == replacement,
        "catalog EFI extent does not match extracted efisys.bin"
    );
    iso.file
        .write_all_at(&replacement, target)
        .context("EFI patch write failed")?;
    ensure!(
        iso.file.metadata()?.len() == iso.size,
        "EFI patch changed ISO length"
    );
    iso.read_at(target, &mut active)?;
    ensure!(active == replacement, "EFI patch verification failed");
    eprintln!("prepare-media: verified and replaced El Torito EFI image");
    Ok(())
}

fn read_fat_image(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path).context("cannot read EFI image")?;
    let size = file.metadata()?.len();
    ensure!(
        (FAT_SECTOR..=32 * 1024 * 1024).contains(&size) && size % FAT_SECTOR == 0,
        "EFI image size is invalid"
    );
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(size + 1)
        .read_to_end(&mut bytes)
        .context("cannot read EFI image")?;
    ensure!(bytes.len() as u64 == size, "truncated EFI image");
    ensure!(
        bytes[510..512] == [0x55, 0xaa],
        "EFI image lacks a FAT boot signature"
    );
    let sector_size = u64::from(le16(&bytes, 11));
    let sectors = match le16(&bytes, 19) {
        0 => u64::from(le32(&bytes, 32)),
        count => u64::from(count),
    };
    ensure!(
        sector_size == FAT_SECTOR && sectors * sector_size == size,
        "EFI FAT image has inconsistent bounds"
    );
    Ok(bytes)
}

struct Iso {
    file: File,
    size: u64,
}

impl Iso {
    fn read_at(&self, offset: u64, output: &mut [u8]) -> Result<()> {
        ensure!(
            self.size
                .checked_sub(offset)
                .is_some_and(|remaining| output.len() as u64 <= remaining),
            "El Torito read outside ISO bounds"
        );
        self.file
            .read_exact_at(output, offset)
            .context("truncated ISO structure")
    }

    fn catalog_location(&self) -> Result<(u64, u64)> {
        let mut catalog = None;
        let mut descriptors_end = 16 * ISO_SECTOR;
        let mut descriptor = [0; ISO_SECTOR as usize];
        // UDF-only Windows media still carry the El Torito CD001 boot record.
        for sector in 16..=255 {
            if (sector + 1) * ISO_SECTOR > self.size {
                break;
            }
            self.read_at(sector * ISO_SECTOR, &mut descriptor)?;
            let identifier = &descriptor[1..6];
            if matches!(
                identifier,
                b"CD001" | b"BEA01" | b"NSR02" | b"NSR03" | b"TEA01" | b"BOOT2"
            ) {
                descriptors_end = (sector + 1) * ISO_SECTOR;
            }
            if identifier != b"CD001" {
                continue;
            }
            ensure!(
                descriptor[6] == 1,
                "unsupported ISO volume descriptor version"
            );
            match descriptor[0] {
                255 => break,
                0 if descriptor[7..30] == *b"EL TORITO SPECIFICATION"
                    && descriptor[30..39]
                        .iter()
                        .all(|&byte| matches!(byte, 0 | b' ')) =>
                {
                    let offset = u64::from(le32(&descriptor, 71)) * ISO_SECTOR;
                    ensure!(
                        catalog.replace(offset).is_none(),
                        "ISO must have exactly one El Torito boot catalog"
                    );
                }
                _ => {}
            }
        }
        let catalog = catalog.context("ISO must have exactly one El Torito boot catalog")?;
        ensure!(
            catalog >= descriptors_end,
            "El Torito catalog overlaps volume descriptors"
        );
        Ok((catalog, descriptors_end))
    }

    fn efi_offset(&self, image_size: u64) -> Result<u64> {
        let (catalog, descriptors_end) = self.catalog_location()?;
        let mut entry = [0; ENTRY_SIZE];
        self.read_at(catalog, &mut entry)?;
        let (words, _) = entry.as_chunks::<2>();
        let checksum = words
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .fold(0u16, u16::wrapping_add);
        ensure!(
            entry[0] == 1
                && entry[2..4] == [0, 0]
                && entry[30..32] == [0x55, 0xaa]
                && checksum == 0,
            "invalid El Torito validation entry or checksum"
        );
        let default_platform = entry[1];
        self.read_at(catalog + ENTRY_SIZE as u64, &mut entry)?;
        let mut boot_images = Vec::new();
        boot_images.extend(BootImage::parse(
            &entry,
            default_platform,
            descriptors_end..self.size,
            image_size,
        )?);
        let mut cursor = 2 * ENTRY_SIZE as u64;
        let mut requires_final_section = false;
        loop {
            ensure!(cursor < CATALOG_LIMIT, "El Torito catalog is too large");
            self.read_at(catalog + cursor, &mut entry)?;
            if entry == [0; ENTRY_SIZE] {
                ensure!(!requires_final_section, "missing final El Torito section");
                break;
            }
            ensure!(
                matches!(entry[0], 0x90 | 0x91),
                "invalid El Torito section header"
            );
            let final_section = entry[0] == 0x91;
            let platform = entry[1];
            let count = u64::from(le16(&entry, 2));
            ensure!(
                count > 0 && cursor + (count + 1) * ENTRY_SIZE as u64 <= CATALOG_LIMIT,
                "invalid El Torito section length"
            );
            cursor += ENTRY_SIZE as u64;
            for _ in 0..count {
                self.read_at(catalog + cursor, &mut entry)?;
                boot_images.extend(BootImage::parse(
                    &entry,
                    platform,
                    descriptors_end..self.size,
                    image_size,
                )?);
                cursor += ENTRY_SIZE as u64;
            }
            if final_section {
                break;
            }
            requires_final_section = true;
        }

        let mut efi_images = boot_images
            .iter()
            .filter(|image| image.platform == EFI_PLATFORM);
        let missing_or_multiple = "expected exactly one bootable x64 EFI catalog entry";
        let start = efi_images.next().context(missing_or_multiple)?.load.start;
        ensure!(efi_images.next().is_none(), "{missing_or_multiple}");
        let efi = start..start + image_size;
        ensure!(efi.end <= self.size, "EFI image extends beyond ISO");
        let catalog_extent = catalog..catalog + cursor.div_ceil(ISO_SECTOR) * ISO_SECTOR;
        ensure!(
            !overlaps(&efi, &catalog_extent),
            "EFI image overlaps boot catalog"
        );
        ensure!(
            boot_images
                .iter()
                .all(|image| image.platform == EFI_PLATFORM || !overlaps(&efi, &image.load)),
            "EFI image overlaps another boot image"
        );
        Ok(start)
    }
}

struct BootImage {
    platform: u8,
    load: Range<u64>,
}

impl BootImage {
    fn parse(
        entry: &[u8; ENTRY_SIZE],
        platform: u8,
        iso_data: Range<u64>,
        image_size: u64,
    ) -> Result<Option<Self>> {
        match entry[0] {
            0 => return Ok(None),
            0x88 => {}
            _ => anyhow::bail!("unsupported El Torito boot entry"),
        }
        let length = u64::from(le16(entry, 6)) * FAT_SECTOR;
        let start = u64::from(le32(entry, 8)) * ISO_SECTOR;
        let load = start..start + length;
        ensure!(
            iso_data.contains(&load.start) && load.end <= iso_data.end,
            "El Torito boot image is out of bounds"
        );
        if platform == EFI_PLATFORM {
            ensure!(
                entry[1] == 0 && length > 0 && length <= image_size,
                "EFI boot entry must use no emulation and a bounded load size"
            );
            ensure!(
                entry[12..] == [0; ENTRY_SIZE - 12],
                "EFI boot entry has unsupported selection criteria"
            );
        }
        Ok(Some(Self { platform, load }))
    }
}

fn overlaps(a: &Range<u64>, b: &Range<u64>) -> bool {
    a.start < b.end && b.start < a.end
}

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
