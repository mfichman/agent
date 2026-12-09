#!/bin/bash
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
cd "$SRCROOT/.."
target=aarch64-apple-ios
if [[ "$PLATFORM_NAME" == "iphonesimulator" ]]; then
    target=aarch64-apple-ios-sim
fi
export CARGO_TARGET_DIR="$DERIVED_FILE_DIR/cargo"
cargo build --locked --release --target "$target" --no-default-features --features ui --bin agent-ui
cp "$CARGO_TARGET_DIR/$target/release/agent-ui" "$TARGET_BUILD_DIR/$EXECUTABLE_PATH"

