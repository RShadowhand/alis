//! Numbers the builds.
//!
//! The version Alis reports is `MAJOR.MINOR.BUILD`: major and minor come
//! from `Cargo.toml` (change them there, by hand), the third number counts
//! builds and is kept in `build-number.txt`.
//!
//! A build gets a new number when the sources differ from the ones the last
//! number was given to. Building the same sources again - another profile,
//! the tests, another platform out of the same directory - reports the same
//! number, so one version always means one state of the code.
//!
//! `build-number.txt` belongs under version control with the rest.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const FILE: &str = "build-number.txt";
/// What a version is made from: a change in any of these is a new build.
const INPUTS: [&str; 4] = ["src", "Cargo.toml", "Cargo.lock", "build.rs"];

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    for input in INPUTS {
        println!("cargo:rerun-if-changed={input}");
    }
    println!("cargo:rerun-if-changed={FILE}");

    let fingerprint = format!("{:016x}", fingerprint(&root));
    let (mut number, mut date, known) = read(&root.join(FILE));
    if known.as_deref() != Some(fingerprint.as_str()) {
        let next = number + 1;
        let today = today();
        let text = format!(
            "{next}\n{today}\n{fingerprint}\n\
             # Build number, the day it was given, and the fingerprint of the sources it\n\
             # belongs to. Written by build.rs; keep it under version control.\n"
        );
        // A source tree that cannot be written to keeps its number.
        if fs::write(root.join(FILE), text).is_ok() {
            number = next;
            date = today;
        }
    }

    let major = std::env::var("CARGO_PKG_VERSION_MAJOR").unwrap();
    let minor = std::env::var("CARGO_PKG_VERSION_MINOR").unwrap();
    println!("cargo:rustc-env=ALIS_VERSION={major}.{minor}.{number}");
    println!("cargo:rustc-env=ALIS_BUILD_DATE={date}");
}

/// (number, date, fingerprint) from the file; a missing file is build 0.
fn read(path: &Path) -> (u64, String, Option<String>) {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
    let number = lines.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    let date = lines.next().unwrap_or("unknown").to_string();
    (number, date, lines.next().map(str::to_string))
}

/// FNV-1a over the names and contents of all inputs, in a fixed order. Line
/// ends are left out, so a checkout with CRLF is the same build.
fn fingerprint(root: &Path) -> u64 {
    let mut files = Vec::new();
    for input in INPUTS {
        collect(&root.join(input), &mut files);
    }
    let mut named: Vec<(String, PathBuf)> = files
        .into_iter()
        .map(|path| {
            let name = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            (name, path)
        })
        .collect();
    named.sort();

    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut add = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for (name, path) in named {
        add(name.as_bytes());
        add(&[0]);
        let content = fs::read(&path).unwrap_or_default();
        let content: Vec<u8> = content.into_iter().filter(|b| *b != b'\r').collect();
        add(&content);
        add(&[0]);
    }
    hash
}

fn collect(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_dir() {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            collect(&entry.path(), out);
        }
    } else if path.is_file() {
        out.push(path.to_path_buf());
    }
}

/// Today's date (UTC) as YYYY-MM-DD.
fn today() -> String {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = (seconds / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}
