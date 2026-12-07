use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let assets_root = manifest_dir
        .join("../../runtime-assets/quickjs")
        .canonicalize()
        .expect("locate src-tauri/runtime-assets/quickjs");
    let lock_path = assets_root.join("runtime.lock.json");

    println!("cargo:rerun-if-changed={}", lock_path.display());

    let target = env::var("TARGET").expect("Cargo TARGET");
    let target_os = env::var("CARGO_CFG_TARGET_OS").expect("Cargo target OS");
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").expect("Cargo target architecture");

    if matches!(target_os.as_str(), "android" | "ios") && target_arch != "aarch64" {
        panic!("VCP Mobile QuickJS runtime supports only ARM64 mobile targets (got {target})");
    }

    let lock_text = fs::read_to_string(&lock_path).expect("read quickjs/runtime.lock.json");
    let (rel_path, expected_sha) = parse_artifact_entry(&lock_text, &target).unwrap_or_else(|| {
        panic!(
            "Target '{target}' is not declared in {}",
            lock_path.display()
        )
    });

    let archive_path = assets_root.join(&rel_path);
    println!("cargo:rerun-if-changed={}", archive_path.display());

    if expected_sha.is_empty() || !archive_path.exists() {
        panic!(
            "Precompiled QuickJS static archive for '{target}' is missing or unlocked ({}). \
             For Windows/Android/Linux run `python src-tauri/runtime-assets/quickjs/build_runtime.py build <platform> --update-lock`; \
             for iOS run `iOS Device Archive` (.github/workflows/ios-archive.yml) and vendor `ios-quickjs-runtime` into `src-tauri/runtime-assets/quickjs/`.",
            archive_path.display()
        );
    }

    let bytes = fs::read(&archive_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", archive_path.display()));
    if bytes.len() < 8 || &bytes[..8] != b"!<arch>\n" {
        panic!(
            "Invalid static archive header in {} (expected thin '!<arch>' archive)",
            archive_path.display()
        );
    }

    let actual_sha = sha256_hex(&bytes);
    if actual_sha != expected_sha {
        panic!(
            "QuickJS precompiled archive SHA-256 mismatch for '{target}':\n  expected: {expected_sha}\n  actual:   {actual_sha}\n  path:     {}",
            archive_path.display()
        );
    }

    let search_dir = archive_path
        .parent()
        .expect("archive parent directory")
        .canonicalize()
        .expect("canonicalize archive parent directory");

    println!("cargo:rustc-link-search=native={}", search_dir.display());
    println!("cargo:rustc-link-lib=static=vcp_quickjs");

    if matches!(target_os.as_str(), "linux" | "android") {
        println!("cargo:rustc-link-lib=m");
    }
}

fn parse_artifact_entry(lock_json: &str, target: &str) -> Option<(String, String)> {
    let needle = format!("\"{target}\"");
    let start = lock_json.find(&needle)?;
    let rest = &lock_json[start + needle.len()..];
    let brace_open = rest.find('{')?;
    let brace_close = rest[brace_open..].find('}')? + brace_open;
    let block = &rest[brace_open..=brace_close];
    let path = extract_json_string_field(block, "path")?;
    let sha256 = extract_json_string_field(block, "sha256")?;
    Some((path, sha256))
}

fn extract_json_string_field(block: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = block.find(&needle)?;
    let after_key = &block[pos + needle.len()..];
    let colon = after_key.find(':')?;
    let after_colon = after_key[colon + 1..].trim_start();
    if !after_colon.starts_with('"') {
        return None;
    }
    let content = &after_colon[1..];
    let end_quote = content.find('"')?;
    Some(content[..end_quote].to_string())
}

/// Pure-Rust FIPS 180-4 SHA-256 so `build.rs` requires zero `[build-dependencies]`.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64) * 8;
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);

        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{word:08x}");
    }
    hex
}
