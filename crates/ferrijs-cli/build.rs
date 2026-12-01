fn main() {
  // On Linux ELF binaries, export dynamic symbols so `dlopen`d `.node` addons
  // resolve `napi_*` / `node_api_*` symbols from the `ferrijs` executable.
  if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
    println!("cargo:rustc-link-arg=-rdynamic");
  }
}
