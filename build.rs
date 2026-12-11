fn main() {
    println!("cargo:rerun-if-changed=assets/icon.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    stamp_commit();
    if std::env::var_os("CARGO_FEATURE_HOST").is_some() {
        embed_web().expect("embed the browser UI");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("assets/icon.rc", embed_resource::NONE)
            .manifest_required()
            .expect("compile the application icon");
    }
}

/// Exposes the build's commit as `AGENT_COMMIT_SHA` (read with `env!` in `lib.rs`):
/// the `AGENT_COMMIT_SHA` environment value when set (CI builds without a checkout),
/// otherwise `HEAD` from git, with a `-dirty` suffix when the tree has uncommitted
/// changes. Builds without git stamp `unknown` rather than failing.
fn stamp_commit() {
    use std::path::PathBuf;

    println!("cargo:rerun-if-env-changed=AGENT_COMMIT_SHA");
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let git = |args: &[&str]| -> Option<String> {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&manifest)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8(output.stdout).ok()?.trim().to_string();
        (!text.is_empty()).then_some(text)
    };
    // Re-run when HEAD moves: the ref file itself, its reflog, and packed refs.
    let mut paths: Vec<String> = ["HEAD", "packed-refs", "logs/HEAD"].into_iter().map(str::to_string).collect();
    if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"]) {
        paths.push(reference);
    }
    for path in paths {
        if let Some(absolute) = git(&["rev-parse", "--git-path", &path]) {
            let resolved = {
                let path = PathBuf::from(&absolute);
                if path.is_absolute() { path } else { manifest.join(path) }
            };
            println!("cargo:rerun-if-changed={}", resolved.display());
        }
    }

    let valid = |sha: &str| {
        !sha.is_empty()
            && sha.len() <= 128
            && sha.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '+'))
    };
    let stamp = match std::env::var("AGENT_COMMIT_SHA") {
        Ok(provided) if valid(provided.trim()) => provided.trim().to_string(),
        _ => match git(&["rev-parse", "HEAD"]).filter(|sha| valid(sha)) {
            Some(sha) => {
                let dirty = git(&["status", "--porcelain"]).is_some_and(|status| !status.is_empty());
                if dirty { format!("{sha}-dirty") } else { sha }
            }
            None => "unknown".to_string(),
        },
    };
    println!("cargo:rustc-env=AGENT_COMMIT_SHA={stamp}");
}

fn embed_web() -> std::io::Result<()> {
    use std::{env, fs, io::Write, path::PathBuf};

    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("target/web-dist");
    println!("cargo:rerun-if-changed={}", root.display());
    let mut assets = String::from("const EMBEDDED_ASSETS: &[(&str, &[u8])] = &[\n");
    let mut gzip_assets = String::from("const GZIP_ASSETS: &[(&str, &[u8])] = &[\n");
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    if root.join("index.html").is_file() {
        let mut files = fs::read_dir(&root)?.collect::<Result<Vec<_>, _>>()?;
        files.sort_by_key(|file| file.file_name());
        for file in files {
            let name = file.file_name().to_string_lossy().into_owned();
            if matches!(
                name.as_str(),
                "index.html"
                    | "icon.ico"
                    | "icon.svg"
                    | "icon.png"
                    | "icon-192.png"
                    | "manifest.webmanifest"
                    | "service-worker.js"
            ) || (name.starts_with("agent-web-") && (name.ends_with(".js") || name.ends_with(".wasm")))
            {
                assets.push_str(&format!("({name:?}, include_bytes!({:?})),\n", file.path()));
                if name.ends_with(".wasm") {
                    // HTTP compression keeps WASM decoding in the browser's network stack.
                    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
                    gzip.write_all(&fs::read(file.path())?)?;
                    let path = output.join(format!("{name}.gz"));
                    fs::write(&path, gzip.finish()?)?;
                    gzip_assets.push_str(&format!("({name:?}, include_bytes!({path:?})),\n"));
                }
            }
        }
    } else if env::var_os("CARGO_FEATURE_UI").is_some() {
        panic!("Build the browser UI first: run start.ps1, or trunk build --release before cargo build");
    }
    assets.push_str("];\n");
    gzip_assets.push_str("];\n");
    fs::write(output.join("web_assets.rs"), assets + &gzip_assets)
}
