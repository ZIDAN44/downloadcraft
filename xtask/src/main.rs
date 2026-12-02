//! Workspace tooling: `cargo xtask <command>`.
//!
//! Pure Rust (std, serde_json, png). External tools (`cargo`, `git`) run through
//! `std::process::Command`.

mod fuzz;
mod ico;
mod icons;
mod locks;
mod sizes;
mod stats;
mod version;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use serde_json::Value;

const USAGE: &str = "\
usage: cargo xtask <command>

commands:
  ci       fmt --check, sizes, clippy -D warnings, tests, layers, assets, fuzz, locks, wasm
           (stops at the first failure and summarises what passed, failed and was skipped)
  layers   enforce the crate layering (docs/architecture.md)
  assets   check that every asset file is attributed in ATTRIBUTION.md
  sizes    files stay under 1000 lines and folders under 16 Rust files (xtask/sizes.txt holds
           what was over then, which may shrink but never grow); `sizes --update` lowers it
  fuzz     every fuzz target has its source, at least one seed and a readable dictionary
  locks    fuzz/Cargo.lock builds the versions Cargo.lock does; `locks --update` moves it to them
  stats    tests and lines of Rust per crate (what the ROADMAP's Headline numbers count);
           `stats --exact` asks the test harness instead of reading the sources
  wasm     cargo check --target wasm32-unknown-unknown for the portable crates (model, engine)
  icons    render the app icon into assets/app-icon/ (PNGs, SVG, .ico, .icns)
  ico      pack PNGs into a Windows .ico: ico <out.ico> <in.png>…
  version  print the workspace version; `version set X.Y.Z[-pre]` changes it (release builds)
";

/// Crate layers. A crate may depend only on crates in lower layers.
const LAYERS: &[(&str, u8)] = &[("downloadcraft-model", 0), ("downloadcraft-net", 3), ("downloadcraft-engine", 4), ("downloadcraft-ui-egui", 6)];

/// Crates that never build for the web (sockets, threads, TLS).
const NATIVE_ONLY: &[&str] = &["downloadcraft-net", "downloadcraft-ui-egui"];

/// External crates that belong to one layer only.
const RESTRICTED: &[(&str, &[&str])] = &[
    // UI toolkits: only the UI crate and the apps.
    ("egui", &["downloadcraft-ui-egui"]),
    ("eframe", &[]),
    ("winit", &[]),
    ("rfd", &[]),
    // The network layer is wired up by the apps only: the engine stays sans-I/O.
    ("downloadcraft-net", &[]),
    // Network stacks: only the network layer.
    ("ureq", &["downloadcraft-net"]),
    ("rustls", &["downloadcraft-net"]),
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."))
}

fn cargo() -> Command {
    let mut c = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    c.current_dir(root());
    c
}

fn run(mut cmd: Command, what: &str) -> Result<(), String> {
    eprintln!("$ {what}");
    let status = cmd.status().map_err(|e| format!("{what}: failed to start: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("{what}: exited with {status}")) }
}

fn metadata() -> Result<Value, String> {
    let out = cargo().args(["metadata", "--format-version", "1", "--no-deps"]).output().map_err(|e| format!("cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(format!("cargo metadata failed:\n{}", String::from_utf8_lossy(&out.stderr)));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("cargo metadata: {e}"))
}

fn layer(name: &str) -> Option<u8> {
    LAYERS.iter().find(|(n, _)| *n == name).map(|(_, l)| *l)
}

/// Layering violations in `(crate, [(dependency, is_dev)])` form.
fn violations(crates: &[(String, Vec<(String, bool)>)]) -> Vec<String> {
    let mut out = Vec::new();
    for (name, deps) in crates {
        let Some(own) = layer(name) else { continue };
        for (dep, dev) in deps {
            if *dev {
                continue;
            }
            if let Some(l) = layer(dep)
                && l >= own
            {
                out.push(format!("{name} (L{own}) depends on {dep} (L{l})"));
            }
            if let Some((_, allowed)) = RESTRICTED.iter().find(|(c, _)| c == dep)
                && !allowed.contains(&name.as_str())
            {
                out.push(format!("{name} depends on {dep}, which only {allowed:?} may use"));
            }
        }
    }
    out
}

fn cmd_layers() -> Result<(), String> {
    let meta = metadata()?;
    let crates: Vec<(String, Vec<(String, bool)>)> = meta["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            let deps = p["dependencies"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|d| (d["name"].as_str().unwrap_or("").to_string(), d["kind"].as_str() == Some("dev")))
                .collect();
            (p["name"].as_str().unwrap_or("").to_string(), deps)
        })
        .collect();
    for (name, deps) in &crates {
        let ws: Vec<&str> = deps.iter().filter(|(d, dev)| !dev && d.starts_with("downloadcraft-")).map(|(d, _)| d.as_str()).collect();
        let l = layer(name).map_or("app".to_string(), |l| format!("L{l}"));
        println!("{name:<20} {l:<4} {}", ws.join(", "));
    }
    let v = violations(&crates);
    if v.is_empty() {
        println!("OK: no layering violations");
        Ok(())
    } else {
        Err(format!("{} layering violation(s):\n  {}", v.len(), v.join("\n  ")))
    }
}

const ASSET_EXT: &[&str] =
    &["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "icns", "svg", "pdf", "ttf", "otf", "woff", "woff2", "mp3", "wav", "mp4", "eml"];

fn cmd_assets() -> Result<(), String> {
    let out = Command::new("git")
        .current_dir(root())
        .args(["ls-files", "--cached", "--others", "--exclude-standard"])
        .output()
        .map_err(|e| format!("git ls-files: {e}"))?;
    let md = std::fs::read_to_string(root().join("ATTRIBUTION.md")).map_err(|e| format!("ATTRIBUTION.md: {e}"))?;
    let missing: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|f| {
            let ext = Path::new(f).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default();
            ASSET_EXT.contains(&ext.as_str()) || f.starts_with("assets/")
        })
        .filter(|f| !md.contains(&format!("`{f}`")))
        .map(str::to_string)
        .collect();
    if missing.is_empty() {
        println!("assets: every asset file is attributed");
        Ok(())
    } else {
        Err(format!("{} asset file(s) lack an ATTRIBUTION.md row:\n  {}", missing.len(), missing.join("\n  ")))
    }
}

fn cmd_wasm() -> Result<(), String> {
    let mut c = cargo();
    c.args(["check", "--target", "wasm32-unknown-unknown"]);
    for (name, _) in LAYERS.iter().filter(|(n, _)| !NATIVE_ONLY.contains(n)) {
        c.args(["-p", name]);
    }
    run(c, "cargo check --target wasm32-unknown-unknown (portable crates)")
}

fn cmd_ci() -> Result<(), String> {
    type Step = (&'static str, Box<dyn Fn() -> Result<(), String>>);
    let steps: Vec<Step> = vec![
        (
            "fmt",
            Box::new(|| {
                let mut c = cargo();
                c.args(["fmt", "--all", "--", "--check"]);
                run(c, "cargo fmt --all -- --check")
            }),
        ),
        ("sizes", Box::new(|| sizes::run(&root(), &[]))),
        (
            "clippy",
            Box::new(|| {
                let mut c = cargo();
                // --keep-going: one pass reports every crate's lints, not only the first crate's.
                c.args(["clippy", "--workspace", "--all-targets", "--keep-going", "--", "-D", "warnings"]);
                run(c, "cargo clippy --workspace --all-targets --keep-going -- -D warnings")
            }),
        ),
        (
            "tests",
            Box::new(|| {
                let mut c = cargo();
                c.args(["test", "--workspace"]);
                run(c, "cargo test --workspace")
            }),
        ),
        ("layers", Box::new(cmd_layers)),
        ("assets", Box::new(cmd_assets)),
        ("fuzz", Box::new(|| fuzz::run(&root()))),
        ("locks", Box::new(|| locks::run(&root(), &[]))),
        ("wasm", Box::new(cmd_wasm)),
    ];
    // Every step, then one summary: a failure names what passed, what failed and what was skipped,
    // rather than leaving the reader to work it out from the last line of the log.
    let mut done = Vec::new();
    for (name, f) in &steps {
        eprintln!("\n=== ci: {name} ===");
        if let Err(e) = f() {
            println!("\nCI summary:");
            for d in &done {
                println!("  ok    {d}");
            }
            println!("  FAIL  {name}: {e}");
            for (n, _) in steps.iter().skip(done.len() + 1) {
                println!("  skip  {n}");
            }
            return Err(format!("ci failed at `{name}`"));
        }
        done.push(*name);
    }
    println!("\nCI summary: all {} steps passed ({})", done.len(), done.join(", "));
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("ci") => cmd_ci(),
        Some("layers") => cmd_layers(),
        Some("assets") => cmd_assets(),
        Some("fuzz") => fuzz::run(&root()),
        Some("locks") => locks::run(&root(), &args.iter().skip(1).map(String::as_str).collect::<Vec<_>>()),
        Some("stats") => stats::run(&root(), &args.iter().skip(1).map(String::as_str).collect::<Vec<_>>()),
        Some("sizes") => sizes::run(&root(), &args.iter().skip(1).map(String::as_str).collect::<Vec<_>>()),
        Some("wasm") => cmd_wasm(),
        Some("icons") => icons::run(&root()),
        Some("ico") => ico::run(&args.iter().skip(1).map(String::as_str).collect::<Vec<_>>()),
        Some("version") => version::run(&root(), &args.iter().skip(1).map(String::as_str).collect::<Vec<_>>()),
        _ => {
            print!("{USAGE}");
            Ok(())
        }
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catches_upward_and_restricted_dependencies() {
        let crates = vec![
            ("downloadcraft-engine".to_string(), vec![("downloadcraft-net".to_string(), false), ("downloadcraft-model".to_string(), false)]),
            ("downloadcraft-model".to_string(), vec![("egui".to_string(), false)]),
            ("downloadcraft-store".to_string(), vec![("downloadcraft-engine".to_string(), true)]),
        ];
        let v = violations(&crates);
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(v[0].contains("downloadcraft-net"));
        assert!(v[1].contains("egui"));
    }
}
