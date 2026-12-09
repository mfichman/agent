fn main() {
    println!("cargo:rerun-if-changed=assets/icon.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var_os("CARGO_FEATURE_HOST").is_some() {
        embed_web().expect("embed the browser UI");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("assets/icon.rc", embed_resource::NONE)
            .manifest_required()
            .expect("compile the application icon");
    }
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
