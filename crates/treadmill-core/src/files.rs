//! Kinds of file that a change is not pushed with.
//!
//! An agent that is asked for source code now and then commits what its
//! build left behind: a compiled program, an archive of many megabytes. Or
//! it commits a symbolic link that points out of the repository, which
//! says nothing where it is made and reads somebody's file wherever the
//! repository is checked out next. Neither is caught by a search for
//! credentials, and both are easy to tell from the bytes alone.
//!
//! Like the search for credentials, this is a look at one file as it would
//! be pushed. It is no review: a program can be committed as source and
//! built by the gates, and a link can point at a link.

/// A program in a form a machine runs: ELF, Mach-O or PE.
pub const EXECUTABLE_RULE: &str = "executable-binary";
/// A file that is not text and is larger than the campaign allows.
pub const LARGE_BINARY_RULE: &str = "large-binary";
/// A symbolic link whose target is outside of the repository.
pub const SYMLINK_RULE: &str = "symlink-outside";
/// A file that is larger than what is searched for credentials. The
/// caller, who knows how much it reads, applies this one.
pub const TOO_LARGE_RULE: &str = "too-large-to-scan";

/// How far into a file a zero byte makes it binary. Git draws the same
/// line.
const BINARY_WINDOW: usize = 8000;

/// One file of a change, as far as its kind goes.
#[derive(Clone, Copy, Debug)]
pub struct FileSeen<'a> {
    /// The path from the root of the repository.
    pub path: &'a str,
    /// The content, or as much of its beginning as was read. For a
    /// symbolic link, the target.
    pub content: &'a [u8],
    /// The length of the whole content.
    pub size: u64,
    /// Whether the entry is a symbolic link.
    pub symlink: bool,
}

/// The rule that keeps `file` from being pushed, when there is one.
/// `max_binary_bytes` is the most a file that is not text may weigh.
#[must_use]
pub fn refused_file(file: &FileSeen<'_>, max_binary_bytes: u64) -> Option<&'static str> {
    if file.symlink {
        return leaves_the_repository(file.path, file.content).then_some(SYMLINK_RULE);
    }
    if is_executable(file.content) {
        return Some(EXECUTABLE_RULE);
    }
    (file.size > max_binary_bytes && is_binary(file.content)).then_some(LARGE_BINARY_RULE)
}

/// Whether content is something else than text: it has a zero byte near
/// its beginning.
#[must_use]
pub fn is_binary(content: &[u8]) -> bool {
    content.iter().take(BINARY_WINDOW).any(|byte| *byte == 0)
}

/// Whether content begins like a program a machine runs.
#[must_use]
pub fn is_executable(content: &[u8]) -> bool {
    let word = |at: usize| -> Option<u32> {
        let bytes = content.get(at..at.checked_add(4)?)?;
        Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    match word(0) {
        // ELF.
        Some(0x7f45_4c46) => true,
        // Mach-O, 32 and 64 bits, in either byte order.
        Some(0xfeed_face | 0xfeed_facf | 0xcefa_edfe | 0xcffa_edfe) => true,
        // Mach-O for several machines in one file. A compiled Java class
        // begins with the same four bytes; where this has the number of
        // machines, that has a version, and no version is below 45.
        Some(0xcafe_babe) => word(4).is_some_and(|count| (1..45).contains(&count)),
        // PE: an MS-DOS head that says where the PE head is.
        Some(first) if first >> 16 == 0x4d5a => {
            let at = content
                .get(0x3c..0x40)
                .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
            at.and_then(|at| usize::try_from(at).ok())
                .and_then(|at| content.get(at..at.checked_add(4)?))
                .is_some_and(|mark| mark == b"PE\0\0")
        }
        _ => false,
    }
}

/// Whether a symbolic link at `path` with this target points out of the
/// repository, going by the names alone: the target is absolute, or it
/// climbs above the root. A target that cannot be read as a path counts as
/// leaving.
///
/// Names are all this goes by. A link to a link inside the repository is
/// taken for what it says.
#[must_use]
pub fn leaves_the_repository(path: &str, target: &[u8]) -> bool {
    let Ok(target) = std::str::from_utf8(target) else {
        return true;
    };
    if target.is_empty() || target.starts_with('/') || target.contains('\0') {
        return true;
    }
    // How many directories deep the link itself is.
    let mut depth = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .count()
        .saturating_sub(1);
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            // The repository's own data is not the working tree.
            ".git" if depth == 0 => return true,
            _ => depth += 1,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]

    use super::*;

    fn file<'a>(path: &'a str, content: &'a [u8]) -> FileSeen<'a> {
        FileSeen {
            path,
            content,
            size: content.len() as u64,
            symlink: false,
        }
    }

    fn pe() -> Vec<u8> {
        let mut bytes = vec![0_u8; 0x90];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c] = 0x80;
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        bytes
    }

    #[test]
    fn a_program_is_known_by_how_it_begins() {
        let mut fat = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 2];
        fat.extend_from_slice(&[0; 40]);
        for (name, content) in [
            ("elf", b"\x7fELF\x02\x01\x01\0rest".to_vec()),
            ("mach-o 64", vec![0xcf, 0xfa, 0xed, 0xfe, 7, 0, 0, 1]),
            ("mach-o 32", vec![0xfe, 0xed, 0xfa, 0xce, 0, 0, 0, 7]),
            ("mach-o, two machines", fat),
            ("pe", pe()),
        ] {
            assert!(is_executable(&content), "{name}");
            assert_eq!(
                refused_file(&file("bin/tool", &content), u64::MAX),
                Some(EXECUTABLE_RULE),
                "{name}"
            );
        }
        let mut dos_only = pe();
        dos_only[0x80] = b'N';
        let mut far = pe();
        far[0x3c..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
        for (name, content) in [
            ("a script", b"#!/bin/sh\nexec true\n".to_vec()),
            (
                "text that begins with MZ",
                b"MZ is a pair of letters".to_vec(),
            ),
            ("an MS-DOS program without a PE head", dos_only),
            ("a PE head that is nowhere", far),
            ("a Java class", vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 52]),
            ("three bytes", b"\x7fEL".to_vec()),
            ("nothing", Vec::new()),
        ] {
            assert!(!is_executable(&content), "{name}");
            assert_eq!(refused_file(&file("a", &content), u64::MAX), None, "{name}");
        }
    }

    #[test]
    fn what_is_not_text_may_weigh_so_much_and_no_more() {
        let mut image = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        image.resize(2000, 7);
        let size = image.len() as u64;
        assert_eq!(refused_file(&file("a.png", &image), size), None);
        assert_eq!(
            refused_file(&file("a.png", &image), size - 1),
            Some(LARGE_BINARY_RULE)
        );
        assert_eq!(
            refused_file(&file("a.png", &image), 0),
            Some(LARGE_BINARY_RULE)
        );
        // Text is not weighed here: the merge policy counts its lines.
        let text = "line\n".repeat(1000);
        assert_eq!(refused_file(&file("a.txt", text.as_bytes()), 0), None);
        // The length is that of the whole file, of which the beginning
        // may be all that was read.
        let begun = FileSeen {
            size: 10_000_000,
            ..file("a.bin", &image[..100])
        };
        assert_eq!(refused_file(&begun, 1_000_000), Some(LARGE_BINARY_RULE));
        // A zero byte far into the file does not make it binary.
        let mut late = vec![b'a'; BINARY_WINDOW];
        late.push(0);
        assert!(!is_binary(&late));
        late[BINARY_WINDOW - 1] = 0;
        assert!(is_binary(&late));
    }

    #[test]
    fn a_link_stays_in_the_repository_or_is_not_pushed() {
        for (path, target) in [
            ("link", "file"),
            ("link", "./dir/file"),
            ("link", "dir/../file"),
            ("a/link", "../file"),
            ("a/b/link", "../../file"),
            ("a/b/link", "../c/../../file"),
            ("a/link", "../.github/workflows"),
            ("a/link", ".git"),
            ("./a/link", "../file"),
        ] {
            assert!(
                !leaves_the_repository(path, target.as_bytes()),
                "{path} -> {target}"
            );
            let link = FileSeen {
                symlink: true,
                ..file(path, target.as_bytes())
            };
            assert_eq!(refused_file(&link, 0), None, "{path} -> {target}");
        }
        for (path, target) in [
            ("link", "/etc/passwd"),
            ("link", ".."),
            ("link", "../file"),
            ("a/link", "../../file"),
            ("a/link", "../b/../../file"),
            ("a/b/link", "../../../file"),
            ("link", "dir/../../file"),
            ("link", ".git/config"),
            ("a/link", "../.git/hooks"),
            ("link", ""),
            ("./link", "../file"),
        ] {
            assert!(
                leaves_the_repository(path, target.as_bytes()),
                "{path} -> {target}"
            );
            let link = FileSeen {
                symlink: true,
                ..file(path, target.as_bytes())
            };
            assert_eq!(
                refused_file(&link, u64::MAX),
                Some(SYMLINK_RULE),
                "{path} -> {target}"
            );
        }
        assert!(leaves_the_repository("link", &[0xff, 0xfe]));
        assert!(leaves_the_repository("link", b"a\0b"));
        // A link is judged as a link, whatever its target looks like.
        let odd = FileSeen {
            symlink: true,
            ..file("link", b"\x7fELF")
        };
        assert_eq!(refused_file(&odd, 0), None);
    }
}
