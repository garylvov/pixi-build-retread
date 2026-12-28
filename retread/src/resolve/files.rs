//! The files in a wheel, read from the end of the archive without downloading the rest.

/// More than most lists of files need. The list lies at the end of a zip archive.
pub(super) const TAIL: u64 = 256 << 10;
const END: [u8; 4] = [b'P', b'K', 5, 6];
const ENTRY: [u8; 4] = [b'P', b'K', 1, 2];

/// Path and checksum of each file with code.
pub(super) type Files = Vec<(String, u32)>;

fn number(bytes: &[u8], at: usize, size: usize) -> Option<u64> {
    Some(bytes.get(at..at + size)?.iter().rev().fold(0, |all, byte| all << 8 | u64::from(*byte)))
}

/// Where the list of files starts in the archive and how long it is. None when `tail` does not end a zip archive, or one of
/// more than 4 GB or 65535 files, which states this elsewhere.
pub(super) fn place(tail: &[u8]) -> Option<(u64, u64)> {
    let end = tail.windows(4).rposition(|bytes| bytes == END)?;
    let (count, size, start) = (number(tail, end + 10, 2)?, number(tail, end + 12, 4)?, number(tail, end + 16, 4)?);
    (count < 0xffff && size < 0xffff_ffff && start < 0xffff_ffff).then_some((start, size))
}

/// The code in a list of files, without what a wheel puts outside site-packages.
pub(super) fn code(list: &[u8]) -> Option<Files> {
    let mut out = Vec::new();
    let mut at = 0;
    while list.get(at..at + 4) == Some(&ENTRY[..]) {
        let length = |offset: usize| number(list, at + offset, 2).and_then(|n| usize::try_from(n).ok());
        let (name, extra, comment) = (length(28)?, length(30)?, length(32)?);
        let path = String::from_utf8_lossy(list.get(at + 46..at + 46 + name)?).into_owned();
        let outside = path.split('/').next().is_some_and(|top| top.ends_with(".data") || top.ends_with(".dist-info"));
        if !outside && (path.ends_with(".py") || path.ends_with(".so") || path.contains(".so.")) {
            out.push((path, u32::try_from(number(list, at + 16, 4)?).ok()?));
        }
        at += 46 + name + extra + comment;
    }
    Some(out)
}

/// Where the first file whose name begins with `name` lies in the archive, from its header on, and its packed length.
pub(super) fn member(list: &[u8], name: &str) -> Option<(u64, u64)> {
    let mut at = 0;
    while list.get(at..at + 4) == Some(&ENTRY[..]) {
        let length = |offset: usize| number(list, at + offset, 2).and_then(|n| usize::try_from(n).ok());
        let (own, extra, comment) = (length(28)?, length(30)?, length(32)?);
        if list.get(at + 46..at + 46 + own)?.starts_with(name.as_bytes()) {
            return Some((number(list, at + 42, 4)?, number(list, at + 20, 4)?));
        }
        at += 46 + own + extra + comment;
    }
    None
}

/// Room for the header of a file in an archive: 30 bytes, its name, and an extra field.
pub(super) const HEADER: u64 = 1 << 10;

/// The packed content of a file, from the bytes at its place.
pub(super) fn content(bytes: &[u8], size: u64) -> Option<&[u8]> {
    let start = usize::try_from(30 + number(bytes, 26, 2)? + number(bytes, 28, 2)?).ok()?;
    bytes.get(start..start.checked_add(usize::try_from(size).ok()?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn the_code_of_a_wheel_is_listed_from_its_end() {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, text) in [("a/__init__.py", "x = 1"), ("a/lib.so.3.8", "elf"), ("a/data.txt", ""), ("a-1.dist-info/b.py", "")] {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        let bytes = zip.finish().unwrap().into_inner();
        let (start, size) = place(&bytes).unwrap();
        let list = &bytes[usize::try_from(start).unwrap()..usize::try_from(start + size).unwrap()];
        let files = code(list).unwrap();
        assert_eq!(files.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["a/__init__.py", "a/lib.so.3.8"]);
        assert_ne!(files[0].1, files[1].1);
        assert_eq!(place(b"<html>"), None);
        let (at, size) = member(list, "a/data").unwrap();
        assert_eq!(content(&bytes[usize::try_from(at).unwrap()..], size).map(<[u8]>::len), usize::try_from(size).ok());
        assert_eq!(member(list, "b"), None);
    }
}
