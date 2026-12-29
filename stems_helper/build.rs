// The WebGPU build of ONNX Runtime links Dawn (libwebgpu_dawn.dylib) as
// @rpath/libwebgpu_dawn.dylib. Look for it next to each binary: in the VST3
// bundle that's Contents/MacOS (scripts/install.sh copies it there); for
// tests and examples, ort copies it next to them in target/. Since cargo
// 1.101 build folders are one level deeper, and that copy ends up in
// target/<profile>/build instead: look there too, from the program in
// target/<profile> and from the tests in build/<crate>/<hash>/out.
fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        for dir in ["", "/build", "/../../.."] {
            println!("cargo:rustc-link-arg=-Wl,-rpath,@loader_path{dir}");
        }
    }
}
