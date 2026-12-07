use std::collections::BTreeSet;

/// Entry to pack into a Linux initramfs SVR4 `newc` (`070701`) `cpio` archive.
#[derive(Debug, Clone)]
pub struct CpioFile<'a> {
    pub path: &'a str,
    pub mode: u32,
    pub data: &'a [u8],
}

/// Build an uncompressed SVR4 `newc` (`070701`) `cpio` archive suitable for
/// concatenating onto an existing Linux initramfs (on a 4-byte boundary).
///
/// Automatically emits parent directory entries so Linux `unpack_to_rootfs`
/// creates intermediate paths cleanly.
pub fn build_newc_archive(files: &[CpioFile<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut dirs = BTreeSet::new();

    for file in files {
        let clean = file.path.trim_start_matches('/');
        let mut cur = String::new();
        let parts: Vec<&str> = clean.split('/').collect();
        if parts.len() > 1 {
            for part in &parts[..parts.len() - 1] {
                if part.is_empty() {
                    continue;
                }
                if !cur.is_empty() {
                    cur.push('/');
                }
                cur.push_str(part);
                dirs.insert(cur.clone());
            }
        }
    }

    let mut ino: u32 = 1;
    for dir in dirs {
        write_entry(&mut out, ino, 0o040755, 2, &dir, &[]);
        ino += 1;
    }

    for file in files {
        let clean = file.path.trim_start_matches('/');
        let mode = if file.mode & 0o170000 == 0 {
            0o100000 | (file.mode & 0o7777)
        } else {
            file.mode
        };
        write_entry(&mut out, ino, mode, 1, clean, file.data);
        ino += 1;
    }

    write_entry(&mut out, 0, 0, 1, "TRAILER!!!", &[]);
    pad4(&mut out);
    out
}

fn write_entry(out: &mut Vec<u8>, ino: u32, mode: u32, nlink: u32, name: &str, data: &[u8]) {
    let name_bytes = name.as_bytes();
    let namesize = name_bytes.len() + 1; // includes trailing NUL
    let filesize = data.len();

    let header = format!(
        "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        ino,      // c_ino
        mode,     // c_mode
        0u32,     // c_uid
        0u32,     // c_gid
        nlink,    // c_nlink
        0u32,     // c_mtime
        filesize, // c_filesize
        0u32,     // c_devmajor
        0u32,     // c_devminor
        0u32,     // c_rdevmajor
        0u32,     // c_rdevminor
        namesize, // c_namesize
        0u32      // c_check
    );
    debug_assert_eq!(header.len(), 110);

    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(name_bytes);
    out.push(0);
    pad4(out);

    out.extend_from_slice(data);
    pad4(out);
}

fn pad4(buf: &mut Vec<u8>) {
    let rem = buf.len() % 4;
    if rem != 0 {
        buf.resize(buf.len() + (4 - rem), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_newc_archive_with_parent_dirs_and_trailer() {
        let payload = br#"{"reason":"panic-test"}"#;
        let archive = build_newc_archive(&[CpioFile {
            path: "/etc/soft-bmc/crash-context.json",
            mode: 0o644,
            data: payload,
        }]);

        assert_eq!(archive.len() % 4, 0);
        assert!(archive.starts_with(b"070701"));

        // Walk headers to verify exact offsets and entry sequence.
        let mut cursor = 0usize;
        let mut names = Vec::new();
        let mut found_payload = None;

        while cursor < archive.len() {
            assert_eq!(&archive[cursor..cursor + 6], b"070701");
            let filesize = usize::from_str_radix(
                std::str::from_utf8(&archive[cursor + 54..cursor + 62]).unwrap(),
                16,
            )
            .unwrap();
            let namesize = usize::from_str_radix(
                std::str::from_utf8(&archive[cursor + 94..cursor + 102]).unwrap(),
                16,
            )
            .unwrap();
            let name_start = cursor + 110;
            let name = std::str::from_utf8(&archive[name_start..name_start + namesize - 1])
                .unwrap()
                .to_string();
            let data_start = (name_start + namesize + 3) & !3;
            let data = &archive[data_start..data_start + filesize];
            if name == "etc/soft-bmc/crash-context.json" {
                found_payload = Some(data.to_vec());
            }
            names.push(name.clone());
            cursor = (data_start + filesize + 3) & !3;
            if name == "TRAILER!!!" {
                break;
            }
        }

        assert_eq!(
            names,
            vec![
                "etc",
                "etc/soft-bmc",
                "etc/soft-bmc/crash-context.json",
                "TRAILER!!!"
            ]
        );
        assert_eq!(found_payload.unwrap(), payload);
    }
}
