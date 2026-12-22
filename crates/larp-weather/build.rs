//! Compiles `src/guard.c`, the guarded calls into the game: Rust cannot catch a Windows structured
//! exception itself, so these few functions are C (MSVC `__try` / `__except`). Only a Windows
//! target runs the game.

fn main() {
    println!("cargo:rerun-if-changed=src/guard.c");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    cc::Build::new().file("src/guard.c").compile("larp_weather_guard");
}
