fn main() {
  println!("cargo:rerun-if-changed=build.rs");
  // On Linux ELF, executables do not export symbols into `.dynsym` unless
  // linked with `--export-dynamic`. Native `.node` addons loaded via `dlopen`
  // resolve `napi_*` / `node_api_*` / `uv_run` against the host executable.
  if std::env::var_os("CARGO_FEATURE_NAPI").is_some() && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
  {
    println!("cargo:rustc-link-arg-tests=-Wl,--export-dynamic");
    println!("cargo:rustc-link-arg-bins=-Wl,--export-dynamic");
    println!("cargo:rustc-link-arg-examples=-Wl,--export-dynamic");
  }
}
