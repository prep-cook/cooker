use std::fmt::Write;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use flate2::{Compression, GzBuilder};

fn collect(path: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(path).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, files);
        } else {
            files.push(path);
        }
    }
}

/// An unpacked package stays after dashboard.lock moves on, so its version is compared.
fn assert_locked_version(dir: &Path) {
    println!("cargo:rerun-if-changed=../../dashboard.lock");
    let lock = std::fs::read_to_string("../../dashboard.lock").unwrap();
    let locked = lock.lines().find_map(|line| line.strip_prefix("version = ")).unwrap();
    let Ok(manifest) = std::fs::read_to_string(dir.join("manifest.json")) else {
        return;
    };
    let manifest: String = manifest.split_whitespace().collect();
    assert!(
        manifest.contains(&format!("\"version\":{locked}")),
        "dashboard/ is not version {locked} of dashboard.lock: remove it and run `python3 -I tools/dashboard.py`"
    );
}

/// The directory to embed: `CK_DASHBOARD_DIR` (a relative path starts at the repository
/// root), else dashboard/, which is not committed: tools/dashboard.py unpacks the package
/// that dashboard.lock pins there. With no dashboard there, a page that says so takes its place,
/// unless `CK_DASHBOARD_REQUIRED=1`, which everything that ships sets.
fn dashboard_root(out_dir: &Path) -> PathBuf {
    println!("cargo:rerun-if-env-changed=CK_DASHBOARD_DIR");
    println!("cargo:rerun-if-env-changed=CK_DASHBOARD_REQUIRED");
    let given = std::env::var_os("CK_DASHBOARD_DIR").filter(|value| !value.is_empty());
    let dir = Path::new("../..").join(given.as_deref().unwrap_or("dashboard".as_ref()));
    // Cargo takes a missing path for changed on every build, so the nearest directory that
    // exists is watched instead; creating the dashboard changes it.
    let watched = dir.ancestors().find(|path| path.exists()).unwrap_or(&dir);
    println!("cargo:rerun-if-changed={}", watched.display());
    assert!(
        given.is_none() || dir.is_dir(),
        "CK_DASHBOARD_DIR is not a directory: {}",
        dir.display()
    );
    let built = dir.join("index.html").is_file();
    println!("cargo:rustc-env=CK_DASHBOARD_BUILT={}", u8::from(built));
    if built {
        if given.is_none() && std::env::var_os("CK_DASHBOARD_REQUIRED").is_some_and(|value| value == "1") {
            assert_locked_version(&dir);
        }
        return dir.canonicalize().unwrap();
    }
    assert!(
        std::env::var_os("CK_DASHBOARD_REQUIRED").is_none_or(|value| value != "1"),
        "CK_DASHBOARD_REQUIRED=1 and there is no {}: run `python3 -I tools/dashboard.py`, \
         or set CK_DASHBOARD_DIR to a built dashboard",
        dir.join("index.html").display()
    );
    let placeholder = out_dir.join("no-dashboard");
    std::fs::create_dir_all(&placeholder).unwrap();
    std::fs::write(placeholder.join("index.html"), include_str!("no-dashboard.html")).unwrap();
    placeholder
}

fn main() {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let root = dashboard_root(&out_dir);
    let mut files = Vec::new();
    collect(&root, &mut files);
    // The package's checksums and licenses (tools/dashboard.py, tools/third-party-notices.py)
    // are not pages.
    files.retain(|path| {
        !["manifest.json", "licenses.json"]
            .map(|name| root.join(name))
            .contains(path)
    });
    files.sort();
    let mut output =
        String::from("fn dashboard_asset(path: &str) -> Option<(&'static [u8], &'static str, bool)> { match path {\n");
    let mut names = Vec::new();
    for path in files {
        // The match key is a URL path, so it is joined with `/` on every host;
        // `display()` would give `\` on Windows. include_bytes! keeps the native path.
        let name: String = path
            .strip_prefix(&root)
            .unwrap()
            .components()
            .map(|part| format!("/{}", part.as_os_str().to_str().unwrap()))
            .collect();
        let extension = path.extension().and_then(|s| s.to_str()).unwrap_or_default();
        let gzip = matches!(extension, "html" | "js" | "css" | "svg" | "json");
        let stored = if gzip {
            let target = out_dir.join(format!("{}.gz", name.trim_start_matches('/')));
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            let mut encoder = GzBuilder::new().mtime(0).write(Vec::new(), Compression::best());
            encoder.write_all(&std::fs::read(&path).unwrap()).unwrap();
            std::fs::write(&target, encoder.finish().unwrap()).unwrap();
            target
        } else {
            path.clone()
        };
        let mime = match extension {
            "html" => "text/html; charset=utf-8",
            "js" => "text/javascript; charset=utf-8",
            "css" => "text/css; charset=utf-8",
            "svg" => "image/svg+xml",
            "woff" => "font/woff",
            "woff2" => "font/woff2",
            _ => "application/octet-stream",
        };
        writeln!(
            output,
            "{name:?} => Some((include_bytes!({:?}), {mime:?}, {gzip})),",
            stored.to_str().unwrap()
        )
        .unwrap();
        // The page is served at /management.html (the URL the Go dashboard used) and the build
        // emits only index.html, so one file answers both.
        if name == "/index.html" {
            writeln!(
                output,
                "\"/management.html\" => Some((include_bytes!({:?}), {mime:?}, {gzip})),",
                stored.to_str().unwrap()
            )
            .unwrap();
        }
        names.push(name);
    }
    output.push_str("_ => None, } }\n");
    writeln!(
        output,
        "#[cfg(test)]\npub(crate) const DASHBOARD_FILES: &[&str] = &{names:?};"
    )
    .unwrap();
    std::fs::write(out_dir.join("dashboard.rs"), output).unwrap();
}
