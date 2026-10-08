//! Builds the front end with bun and generates the table of embedded assets.
//!
//! Only runs for the `embed` feature. Without it nothing here touches bun, so a
//! plain `cargo build` / `cargo test` of the workspace never needs it. With it,
//! a missing bun is a clear error that says what to do, not a confusing failure
//! somewhere inside the toolchain.

fn main() {
    #[cfg(feature = "embed")]
    embed::run();
    #[cfg(not(feature = "embed"))]
    println!("cargo:rerun-if-changed=build.rs");
}

#[cfg(feature = "embed")]
mod embed {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// Directories under `ui/` whose contents change the bundle.
    const WATCHED: &[&str] = &["src", "index.html", "package.json", "bun.lock", "tsconfig.json"];

    pub fn run() {
        let manifest = PathBuf::from(env("CARGO_MANIFEST_DIR"));
        let ui = manifest.join("ui");
        let out = PathBuf::from(env("OUT_DIR"));
        let dist = out.join("dist");

        println!("cargo:rerun-if-changed=build.rs");
        for entry in WATCHED {
            println!("cargo:rerun-if-changed={}", ui.join(entry).display());
        }
        println!("cargo:rerun-if-env-changed=DRIFT_WEB_PREBUILT_DIST");

        // A prebuilt `dist` (CI that already ran bun, or a packager with no
        // network) is used as-is, so the build never has to reach for bun.
        let source_dist = match std::env::var_os("DRIFT_WEB_PREBUILT_DIST") {
            Some(dir) => {
                let dir = PathBuf::from(dir);
                if !dir.join("index.html").is_file() {
                    fail(&format!("DRIFT_WEB_PREBUILT_DIST={} has no index.html", dir.display()));
                }
                dir
            }
            None => {
                build_with_bun(&ui, &dist);
                dist.clone()
            }
        };

        let table = generate_table(&source_dist);
        std::fs::write(out.join("assets.rs"), table)
            .unwrap_or_else(|e| fail(&format!("could not write assets.rs: {e}")));
    }

    fn env(name: &str) -> String {
        std::env::var(name).unwrap_or_else(|_| fail(&format!("cargo did not set {name}")))
    }

    fn fail(message: &str) -> ! {
        eprintln!("\nerror: drift-web: {message}\n");
        std::process::exit(1);
    }

    fn build_with_bun(ui: &Path, dist: &Path) {
        let bun = std::env::var("BUN").unwrap_or_else(|_| "bun".to_string());
        if Command::new(&bun).arg("--version").output().is_err() {
            fail(&format!(
                "building the web UI needs `bun` (looked for `{bun}`), and it was not found.\n\
                 \n  - install bun: https://bun.sh\n\
                 \x20 - or point BUN at it: BUN=/path/to/bun cargo build --features web\n\
                 \x20 - or build without the web UI: drop `--features web`\n\
                 \x20 - or supply a prebuilt bundle: DRIFT_WEB_PREBUILT_DIST=/path/to/dist"
            ));
        }
        // `--frozen-lockfile`: the build must use exactly the dependency
        // versions that were reviewed and committed, never resolve new ones.
        run_bun(&bun, ui, &["install", "--frozen-lockfile"]);
        let _ = std::fs::remove_dir_all(dist);
        run_bun(
            &bun,
            ui,
            &[
                "build",
                "./index.html",
                "--outdir",
                &dist.display().to_string(),
                "--production",
                "--public-path",
                "/assets/",
            ],
        );
        if !dist.join("index.html").is_file() {
            fail("`bun build` finished but produced no index.html");
        }
    }

    fn run_bun(bun: &str, dir: &Path, args: &[&str]) {
        let status =
            Command::new(bun).args(args).current_dir(dir).status().unwrap_or_else(|e| {
                fail(&format!("could not run `{bun} {}`: {e}", args.join(" ")))
            });
        if !status.success() {
            fail(&format!("`bun {}` failed ({status}) in {}", args.join(" "), dir.display()));
        }
    }

    /// Generates a Rust source file listing every file in `dist`, each with its
    /// gzipped form and a content hash, as `include_bytes!` of files written
    /// next to it.
    fn generate_table(dist: &Path) -> String {
        let out = PathBuf::from(env("OUT_DIR")).join("embedded");
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap_or_else(|e| fail(&format!("mkdir: {e}")));

        let mut files = Vec::new();
        collect(dist, dist, &mut files);
        files.sort();

        let mut src = String::from("pub static ASSETS: &[crate::site::Asset] = &[\n");
        for (i, rel) in files.iter().enumerate() {
            let bytes =
                std::fs::read(dist.join(rel)).unwrap_or_else(|e| fail(&format!("read {rel}: {e}")));
            let raw_path = out.join(format!("{i}.raw"));
            let gz_path = out.join(format!("{i}.gz"));
            std::fs::write(&raw_path, &bytes).unwrap_or_else(|e| fail(&format!("write: {e}")));
            let gz = gzip(&bytes);
            // Only worth sending compressed if it is actually smaller.
            let use_gz = gz.len() < bytes.len();
            std::fs::write(&gz_path, if use_gz { &gz[..] } else { &[][..] })
                .unwrap_or_else(|e| fail(&format!("write: {e}")));
            let hash = hex(&Sha256::digest(&bytes))[..16].to_string();
            let _ = writeln!(
                src,
                "    crate::site::Asset {{ path: {:?}, body: include_bytes!({:?}), gzip: include_bytes!({:?}), hash: {:?} }},",
                url_path(rel),
                raw_path.display().to_string(),
                gz_path.display().to_string(),
                hash,
            );
        }
        src.push_str("];\n");
        src
    }

    /// The URL a built file is served at. `bun build` writes everything flat but
    /// rewrites every reference in the shell to `--public-path` (`/assets/`), so
    /// the shell itself lives at `/index.html` and every other file under
    /// `/assets/`. Getting this wrong is silent until a browser loads the page,
    /// which is why the embedded tests check the shell's references resolve.
    fn url_path(rel: &str) -> String {
        if rel == "index.html" { "/index.html".to_string() } else { format!("/assets/{rel}") }
    }

    fn collect(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let entries = std::fs::read_dir(dir)
            .unwrap_or_else(|e| fail(&format!("read_dir {}: {e}", dir.display())));
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect(root, &path, out);
            } else if let Ok(rel) = path.strip_prefix(root) {
                let rel = rel.to_string_lossy().replace('\\', "/");
                // Source maps are for developers and would ship the source.
                if !rel.ends_with(".map") {
                    out.push(rel);
                }
            }
        }
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        enc.write_all(bytes).unwrap_or_else(|e| fail(&format!("gzip: {e}")));
        enc.finish().unwrap_or_else(|e| fail(&format!("gzip: {e}")))
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
    }
}
