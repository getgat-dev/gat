use super::*;

fn supported() -> Vec<Kernel> {
    [
        Some(Backend::Scalar),
        #[cfg(target_arch = "x86_64")]
        std::is_x86_feature_detected!("sse2").then_some(Backend::Sse2),
        #[cfg(target_arch = "x86_64")]
        std::is_x86_feature_detected!("avx2").then_some(Backend::Avx2),
        #[cfg(target_arch = "aarch64")]
        std::arch::is_aarch64_feature_detected!("neon").then_some(Backend::Neon),
    ]
    .into_iter()
    .flatten()
    .map(Kernel)
    .collect()
}

// Component certification is optional. Verify every positive claim independently,
// then compare the required row facts, including on arbitrary non-UTF-8 input.
fn observe(kernel: Kernel, hash: &[u8; 64], path: &[u8]) -> Option<([u8; 32], usize, bool)> {
    let row = kernel.row(hash, path)?;
    let lf = path
        .iter()
        .position(|&b| b == b'\n')
        .expect("row requires LF");
    let field = &path[..lf];
    let field = field.strip_suffix(b"\r").unwrap_or(field);
    assert_eq!(row.terminator, field.len()..lf + 1);
    let is_special = |&b: &u8| b < 32 || b == b'\\';
    if let Some(first) = field.iter().position(is_special) {
        assert_eq!(row.specials.start, first);
        assert!(!field[row.specials.end..].iter().any(is_special));
    } else {
        assert!(row.specials.is_empty());
    }
    if row.components_valid {
        assert!(field.iter().all(|&b| b >= 32), "raw control in {field:?}");
        assert!(
            field
                .split(|&b| b == b'/')
                .all(|c| !matches!(c, b"" | b"." | b"..")),
            "incorrectly certified {field:?}"
        );
    }
    Some((row.oid, lf, !row.specials.is_empty()))
}

fn check(kernels: &[Kernel], hash: &[u8; 64], path: &[u8]) {
    let expected = observe(Kernel::scalar(), hash, path);
    for kernel in kernels {
        assert_eq!(
            observe(*kernel, hash, path),
            expected,
            "hash={hash:?}, path={path:?}"
        );
    }
}

#[test]
fn all_digest_bytes_validate_even_with_an_immediate_lf() {
    let kernels = supported();
    let mut hash = [b'0'; 64];
    for i in 0..64 {
        for byte in 0..=255 {
            hash[i] = byte;
            check(&kernels, &hash, b"\n\\after\r\n");
            assert_eq!(
                scalar(&hash, b"\n").is_some(),
                crate::hex::digit_value(byte).is_some()
            );
        }
        hash[i] = b'0';
    }
}

#[test]
fn packing_preserves_every_byte_and_lane_order() {
    let kernels = supported();
    for start in 0..=255u8 {
        let mut oid = [0; 32];
        let mut hash = [0; 64];
        for (i, byte) in oid.iter_mut().enumerate() {
            *byte = start.wrapping_add(u8::try_from(i).unwrap());
            hash[2 * i] = b"0123456789abcdef"[usize::from(*byte >> 4)];
            hash[2 * i + 1] = b"0123456789abcdef"[usize::from(*byte & 15)];
        }
        for kernel in &kernels {
            assert_eq!(observe(*kernel, &hash, b"path\n"), Some((oid, 4, false)));
        }
    }
}

#[test]
fn every_alignment_tail_and_special_position_respects_first_lf() {
    let kernels = supported();
    for alignment in 0..32 {
        let hash_storage = [b'0'; 96];
        let hash = hash_storage[alignment..alignment + 64].try_into().unwrap();
        for len in 0..100 {
            let mut storage = vec![b'a'; alignment + len + 34];
            storage[alignment + len] = b'\n';
            // All bytes after LF are special, including vector lookahead.
            storage[alignment + len + 1..].fill(b'\\');
            // Classification is independent of address alignment. Exercise every
            // class at every position once; cross all alignments with an ordinary
            // special and CR, whose final-position framing behavior is distinct.
            let bytes: &[u8] = if alignment == 0 {
                &[0, 9, 13, 31, 32, 92, 127, 128, 255]
            } else {
                b"\\\r"
            };
            for &byte in bytes {
                for offset in 0..len {
                    // Every event position is covered at alignment zero. Other
                    // alignments retain first/last bytes and both sides of SIMD
                    // block boundaries, rather than repeating interior lanes.
                    if alignment != 0
                        && offset != 0
                        && offset + 1 != len
                        && offset % 16 != 0
                        && offset % 16 != 15
                    {
                        continue;
                    }
                    storage[alignment + offset] = byte;
                    let special =
                        (byte < 32 || byte == b'\\') && !(byte == b'\r' && offset + 1 == len);
                    let expected = Some(([0; 32], len, special));
                    // The expected digest and first LF are fixed by construction;
                    // avoid decoding/scanning them again in a scalar oracle per case.
                    for kernel in &kernels {
                        let path = &storage[alignment..];
                        assert_eq!(observe(*kernel, hash, path), expected);
                        // The exact slice boundary exercises bounded tails.
                        let path = &path[..=len];
                        assert_eq!(observe(*kernel, hash, path), expected);
                    }
                    storage[alignment + offset] = b'a';
                }
            }
            check(&kernels, hash, &storage[alignment..alignment + len]);
            check(&kernels, hash, &storage[alignment..]);
        }
    }
}

// Equivalence with the scalar backend alone would also pass if the vector
// kernels stopped certifying components or bounding the escape search.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn simd_certifies_path_structure_across_blocks() {
    let mut kernels = supported();
    kernels.retain(|kernel| !matches!(kernel.0, Backend::Scalar));
    // AArch64 can also run on targets without NEON.
    #[cfg(target_arch = "x86_64")]
    assert!(!kernels.is_empty());
    for len in 0..=32 {
        let prefix = "a".repeat(len);
        for suffix in [
            "plain",
            ".hidden/é.txt",
            r"dir/label\x09suffix.bin",
            r"\x00\x1f.../é.\x0d",
            r"dir/\x09/long-directory-name/another/é\x1f/suffix.txt",
            "media./clip.../img.tif",
            "file..",
            ".../dir./a../b.",
        ] {
            let field = format!("{prefix}{suffix}");
            let escapes = field
                .find('\\')
                .map(|first| first..field.rfind('\\').unwrap() + 1);
            for ending in ["\n", "\r\n"] {
                // Lookahead into another row must not invalidate this one.
                let input = format!("{field}{ending}//../\\\n");
                for kernel in &kernels {
                    let scan = kernel.row(&[b'0'; 64], input.as_bytes()).unwrap();
                    assert!(scan.components_valid, "{input:?}");
                    let range = (!scan.specials.is_empty()).then_some(scan.specials);
                    assert_eq!(range, escapes, "{input:?}");
                }
            }
        }
    }
}

#[test]
fn component_checks_span_blocks_and_preserve_decoded_paths() {
    use crate::lexical_path::GatPathRef;
    use crate::lock::{LockDomainError, LockError, VERSION};

    let kernels = supported();
    let hash = "0".repeat(64);
    for len in 0..=65 {
        let prefix = "a".repeat(len);
        for suffix in [
            "",
            "/",
            ".",
            "..",
            "/.",
            "/..",
            "//file",
            "/./file",
            "/../file",
            "/.hidden/file.",
            "/dir./...",
            "/dir././file",
            "/dir.../..",
            "/dir.//file.",
            r"/\x09/ok",
            r"/\x09//file",
            r"/../\x09",
            "//this-component-extends-beyond-the-next-block",
        ] {
            let field = format!("{prefix}{suffix}");
            let decoded = field.replace(r"\x09", "\t");
            let expected = GatPathRef::parse_canonical(&decoded);
            for ending in ["\n", "\r\n"] {
                let text = format!("{VERSION}\n{hash}\t{field}{ending}");
                for kernel in &kernels {
                    let result = kernel.decode(Cow::Borrowed(&text));
                    if let Ok(path) = expected {
                        let view = result.unwrap();
                        assert_eq!(view.rows().next().unwrap().0, path);
                        assert_eq!(view.find(path.as_str()).unwrap().path, path);
                    } else {
                        assert!(
                            matches!(
                                result,
                                Err(LockError::Domain(
                                    LockDomainError::NonCanonicalPath { line: 2, path }
                                    | LockDomainError::InvalidRowPath { line: 2, path, .. }
                                )) if path == decoded
                            ),
                            "{field:?}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn raw_controls_still_require_a_terminator_before_path_validation() {
    use crate::lock::{LockDomainError, LockError, MalformedRowReason, VERSION};

    let kernels = supported();
    for field in [
        "a\tb",
        "a\rb",
        "a\0b",
        "a\\x09/b\tc",
        "escaped\\x09/another-vector-of-plain-bytes\tend",
    ] {
        let mut text = format!("{VERSION}\n{}\t{field}", "0".repeat(64));
        for kernel in &kernels {
            assert!(matches!(
                kernel.decode(Cow::Borrowed(&text)),
                Err(LockError::Domain(LockDomainError::MalformedRow {
                    line: 2,
                    reason: MalformedRowReason::MissingLineFeed,
                }))
            ));
        }
        text.push_str("\r\n");
        for kernel in &kernels {
            assert!(matches!(
                kernel.decode(Cow::Borrowed(&text)),
                Err(LockError::Domain(LockDomainError::NonCanonicalPath { line: 2, path }))
                    if path == field
            ));
        }
    }
}

#[test]
fn randomized_suffixes_match_the_independent_scalar_oracle() {
    let kernels = supported();
    let mut seed = 0x1234_5678_9abc_def0u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed.to_le_bytes()[0]
    };
    for i in 0..20_000 {
        let mut hash = [0; 64];
        for byte in &mut hash {
            *byte = b"0123456789abcdef"[usize::from(next() & 15)];
        }
        if i % 5 == 0 {
            hash[usize::from(next() & 63)] = next();
        }
        let mut path = vec![0; i % 257];
        // Uniform bytes put a special in nearly every vector. Half the cases
        // draw from the framing alphabet instead, so rows reach later blocks
        // and CR/LF/special collisions land on every lane and boundary.
        let framing = i % 2 == 1;
        for byte in &mut path {
            *byte = next();
            if framing {
                *byte = match *byte % 64 {
                    0 => b'\n',
                    1 => b'\r',
                    2 => b'\\',
                    3 => 0,
                    4..=7 => b'.',
                    8..=11 => b'/',
                    _ => b'a',
                };
            }
        }
        check(&kernels, &hash, &path);
    }
}

#[test]
fn crlf_framing_does_not_hide_earlier_controls() {
    let kernels = supported();
    for len in 0..100 {
        let mut path = vec![b'a'; len];
        path.extend_from_slice(b"\r\n\\\0");
        for kernel in &kernels {
            assert_eq!(
                observe(*kernel, &[b'0'; 64], &path),
                Some(([0; 32], len + 1, false))
            );
        }
        if len != 0 {
            path[0] = b'\r';
            for kernel in &kernels {
                assert_eq!(
                    observe(*kernel, &[b'0'; 64], &path),
                    Some(([0; 32], len + 1, true))
                );
            }
        }
    }
}

// Linux guard pages catch overreads beyond the allocation, including SIMD tails.
// Other platforms run the same alignment/tail matrix above without OS-specific FFI.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
#[allow(unsafe_code)]
fn protected_pages_bound_digest_and_path_loads() {
    use std::ffi::{c_int, c_long, c_void};
    // Linux UAPI values shared by x86_64 and aarch64 (glibc and musl).
    const SC_PAGESIZE: c_int = 30;
    const PROT_NONE: c_int = 0;
    const PROT_READ_WRITE: c_int = 1 | 2;
    const MAP_PRIVATE_ANONYMOUS: c_int = 0x02 | 0x20;
    const MAP_FAILED: isize = -1;
    unsafe extern "C" {
        fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
        fn sysconf(name: c_int) -> c_long;
    }
    struct Pages {
        base: *mut c_void,
        page: usize,
    }
    impl Pages {
        fn new() -> Self {
            // SAFETY: the declarations match the Linux C ABI. `sysconf` takes
            // no pointers. `mmap` with a null hint creates three fresh
            // private anonymous pages, initially inaccessible; `pages` owns
            // the mapping (and unmaps it if the assertion below fails) before
            // `mprotect` makes only the middle page, inside that mapping,
            // readable and writable. No other code can observe the mapping.
            unsafe {
                let page = usize::try_from(sysconf(SC_PAGESIZE)).unwrap();
                let base = mmap(
                    std::ptr::null_mut(),
                    page * 3,
                    PROT_NONE,
                    MAP_PRIVATE_ANONYMOUS,
                    -1,
                    0,
                );
                assert_ne!(base as isize, MAP_FAILED);
                let pages = Self { base, page };
                let middle = base.cast::<u8>().add(page).cast();
                assert_eq!(mprotect(middle, page, PROT_READ_WRITE), 0);
                pages
            }
        }
        fn ending(&mut self, len: usize) -> &mut [u8] {
            assert!(len <= self.page);
            // SAFETY: `len <= page`, so the slice lies in the middle page,
            // which is readable, writable and zero-initialized (anonymous
            // mapping), and ends exactly where the inaccessible third page
            // begins. `&mut self` makes the slice the only live borrow.
            unsafe {
                std::slice::from_raw_parts_mut(self.base.cast::<u8>().add(self.page * 2 - len), len)
            }
        }
    }
    impl Drop for Pages {
        fn drop(&mut self) {
            // SAFETY: `self` uniquely owns this exact mapping, and slices from
            // `ending` borrow `self`, so none outlive it.
            unsafe {
                munmap(self.base, self.page * 3);
            }
        }
    }
    let kernels = supported();
    let mut hashes = Pages::new();
    let hash = hashes.ending(64);
    hash.fill(b'0');
    let hash: &[u8; 64] = (&*hash).try_into().unwrap();
    let mut paths = Pages::new();
    for len in 0..130 {
        let path = paths.ending(len);
        path.fill(b'a');
        check(&kernels, hash, path);
        if let Some(last) = path.last_mut() {
            *last = b'\n';
            check(&kernels, hash, path);
            if len > 1 {
                path[len - 2] = b'\r';
                check(&kernels, hash, path);
            }
        }
    }
}
