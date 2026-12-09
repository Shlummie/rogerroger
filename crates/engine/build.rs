// The engine's own test and example binaries load the sherpa-onnx DLL on first use instead of
// at start: they run from target\debug\deps, away from the DLLs next to the app in
// target\debug, and Windows would find System32's onnxruntime.dll stub first. Tests that use
// a model point the DLL search there first (`tts::tests`). Only this package's binaries get the
// flag; the app and roger link the DLL as before.
fn main() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg=/DELAYLOAD:sherpa-onnx-c-api.dll");
        println!("cargo:rustc-link-arg=delayimp.lib");
    }
}
