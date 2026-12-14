# Rust toolchain for Git Bash. Usage:  source ./activate.sh
# Uses the project-local toolchain in .toolchain/ when it exists; otherwise your rustup install.
_root="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ -d "$_root/.toolchain/cargo" ]; then
    export RUSTUP_HOME="$_root/.toolchain/rustup"
    export CARGO_HOME="$_root/.toolchain/cargo"
    export PATH="$CARGO_HOME/bin:$PATH"
fi
# GitHub CLI, also project-local when present; its login lives in .toolchain/gh/config (git-ignored).
if [ -d "$_root/.toolchain/gh/bin" ]; then
    export GH_CONFIG_DIR="$_root/.toolchain/gh/config"
    export PATH="$_root/.toolchain/gh/bin:$PATH"
fi
rustc --version
