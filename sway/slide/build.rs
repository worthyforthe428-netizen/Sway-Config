fn main() {
    // by full name, so that mesa's -devel package is not needed
    println!("cargo:rustc-link-arg=-l:libgbm.so.1");
    println!("cargo:rerun-if-changed=build.rs");
}
