#[cfg(target_arch = "wasm32")]
fn main() {
    agent::ui::run_web();
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("Build agent-web for wasm32 with Trunk (see README.md).");
}
