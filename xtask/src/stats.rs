//! `cargo xtask stats`: tests and lines of Rust per crate.
//!
//! From GridCraft's `xtask/src/stats.rs`, which hardened the walk against directory cycles and
//! files that lie about their size. The ROADMAP's Headline numbers table names how many crates,
//! commands and tests the project has; this prints what the tree actually holds, so the table can
//! be checked rather than remembered. `--exact` asks the test harness itself, which is slower but
//! counts what `cargo test` runs rather than what the sources declare.

use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;

#[derive(Default, Clone, Copy)]
struct Counts {
    files: usize,
    lines: usize,
    tests: usize,
}

/// Larger files (or devices behind a symlink) are not source files and are not read.
const MAX_SOURCE_BYTES: u64 = 16 << 20;

fn walk(dir: &Path, c: &mut Counts, seen: &mut std::collections::HashSet<(u64, u64)>, budget: &mut usize) {
    if *budget == 0 {
        // Hard stop for pathological trees: two directory symlinks pointing at each other
        // would otherwise be walked exponentially.
        return;
    }
    // Directory identities (dev+inode on unix) make a symlink to a visited directory a
    // no-op, not another exponential branch of the scan.
    #[cfg(unix)]
    let id = std::fs::metadata(dir).ok().map(|m| (m.dev(), m.ino()));
    #[cfg(not(unix))]
    let id: Option<(u64, u64)> = None;
    if let Some(id) = id
        && !seen.insert(id)
    {
        return;
    }
    *budget -= 1;
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name();
        let name = name.to_string_lossy();
        if p.is_dir() {
            // Build output and the fuzz workspace are not part of the crate.
            if name != "target" && name != "fuzz" && !name.starts_with('.') {
                walk(&p, c, seen, budget);
            }
        } else if name.ends_with(".rs")
            // The entry's own metadata does not follow a symlink: only regular files are sources.
            && e.metadata().is_ok_and(|m| m.is_file() && m.len() <= MAX_SOURCE_BYTES)
            && let Some(s) = read_source(&p)
        {
            c.files += 1;
            c.lines += s.lines().count();
            c.tests += count_tests(&s);
        }
    }
}

/// A source file's text, read up to [`MAX_SOURCE_BYTES`]: one that grew or was replaced since its
/// size was checked is skipped, not read whole.
fn read_source(p: &Path) -> Option<String> {
    use std::io::Read as _;
    let mut s = String::new();
    std::fs::File::open(p).ok()?.take(MAX_SOURCE_BYTES + 1).read_to_string(&mut s).ok()?;
    (s.len() as u64 <= MAX_SOURCE_BYTES).then_some(s)
}

/// `#[test]` attributes, skipping commented-out ones.
fn count_tests(src: &str) -> usize {
    src.lines().filter(|l| !l.trim_start().starts_with("//")).map(|l| l.matches("#[test]").count()).sum()
}

/// The tests `cargo test` actually runs for `pkg`, asked of the harness.
fn exact_tests(pkg: &str) -> Option<usize> {
    let out = super::cargo().args(["test", "-q", "-p", pkg, "--", "--list"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).lines().filter(|l| l.ends_with(": test")).count())
}

pub fn run(_root: &Path, args: &[&str]) -> Result<(), String> {
    let exact = args.contains(&"--exact");
    let meta = super::metadata()?;
    let mut rows = Vec::new();
    for p in meta["packages"].as_array().into_iter().flatten() {
        let name = p["name"].as_str().unwrap_or("?").to_owned();
        let Some(dir) = p["manifest_path"].as_str().and_then(|m| Path::new(m).parent().map(Path::to_path_buf)) else {
            continue;
        };
        let mut c = Counts::default();
        walk(&dir, &mut c, &mut std::collections::HashSet::new(), &mut 10_000);
        let ex = if exact { exact_tests(&name) } else { None };
        rows.push((name, c, ex));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));

    let exact_col = if exact { format!(" {:>8}", "harness") } else { String::new() };
    println!("{:<26} {:>6} {:>8} {:>7}{exact_col}", "crate", "files", "lines", "#[test]");
    println!("{}", "-".repeat(49 + if exact { 9 } else { 0 }));
    let mut total = Counts::default();
    let mut total_exact = 0;
    for (name, c, ex) in &rows {
        let ex_s = match (exact, ex) {
            (false, _) => String::new(),
            (true, Some(n)) => {
                total_exact += n;
                format!(" {n:>8}")
            }
            (true, None) => format!(" {:>8}", "error"),
        };
        println!("{name:<26} {:>6} {:>8} {:>7}{ex_s}", c.files, c.lines, c.tests);
        total.files += c.files;
        total.lines += c.lines;
        total.tests += c.tests;
    }
    println!("{}", "-".repeat(49 + if exact { 9 } else { 0 }));
    let ex_s = if exact { format!(" {total_exact:>8}") } else { String::new() };
    println!("{:<26} {:>6} {:>8} {:>7}{ex_s}", "TOTAL", total.files, total.lines, total.tests);
    println!("\n{} crates, {} tests", rows.len(), if exact { total_exact } else { total.tests });
    if !exact {
        println!("(#[test] counts source attributes; use --exact for what the harness runs)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::walk;
    use super::{MAX_SOURCE_BYTES, count_tests, read_source};

    /// A new, private directory: `create_dir` fails if the name exists (even as a link), so a
    /// directory somebody else made in advance is never used.
    fn private_dir(tag: &str) -> std::path::PathBuf {
        let mut n = 0u32;
        loop {
            let dir = std::env::temp_dir().join(format!("downloadcraft-stats-{tag}-{}-{n}", std::process::id()));
            // Owner-only where the mode can be set at creation; elsewhere the temporary folder is
            // already this user's.
            #[cfg(unix)]
            let mut b = std::fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
            #[cfg(not(unix))]
            let b = std::fs::DirBuilder::new();
            match b.create(&dir) {
                Ok(()) => return dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("{e}"),
            }
            n += 1;
        }
    }

    #[test]
    fn counts_attributes_but_not_commented_ones() {
        let src = "#[test]\nfn a() {}\n// #[test] commented\n    #[test]\nfn b() {}\n";
        assert_eq!(count_tests(src), 2);
    }

    #[test]
    fn a_source_past_the_size_limit_is_not_read() {
        let dir = private_dir("size");
        let (small, big) = (dir.join("a.rs"), dir.join("b.rs"));
        std::fs::write(&small, "fn a() {}\n").unwrap();
        let file = std::fs::File::create(&big).unwrap();
        file.set_len(MAX_SOURCE_BYTES + 1).unwrap(); // sparse: nothing is written
        drop(file);
        assert_eq!(read_source(&small).as_deref(), Some("fn a() {}\n"));
        assert_eq!(read_source(&big), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn walk_counts_regular_sources_once_and_skips_links_and_big_files() {
        let dir = private_dir("walk");
        let sub = dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(dir.join("a.rs"), "#[test]\nfn a() {}\n").unwrap();
        std::fs::write(sub.join("b.rs"), "fn b() {}\n").unwrap();
        // A directory link back to the root is one identity, a file link is not a regular file,
        // and a source over the size limit is not read.
        std::os::unix::fs::symlink(&dir, sub.join("loop")).unwrap();
        std::os::unix::fs::symlink(dir.join("a.rs"), sub.join("link.rs")).unwrap();
        std::fs::File::create(dir.join("big.rs")).unwrap().set_len(MAX_SOURCE_BYTES + 1).unwrap();
        let mut c = super::Counts::default();
        walk(&dir, &mut c, &mut std::collections::HashSet::new(), &mut 100);
        assert_eq!((c.files, c.tests), (2, 1));
        let _ = std::fs::remove_dir_all(dir);
    }
}
