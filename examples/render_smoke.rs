//! Offscreen UI verification; no tap, screen capture, permission prompt or focus changes.
fn main() {
    #[cfg(debug_assertions)]
    winflow::overlay::render_smoke(std::path::Path::new(
        &std::env::args().nth(1).unwrap_or_else(|| "/tmp/winflow-render-smoke.png".into()),
    ));
    #[cfg(not(debug_assertions))]
    eprintln!("Run this smoke check with the debug profile.");
}
