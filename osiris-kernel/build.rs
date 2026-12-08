// osiris-kernel/build.rs

fn main() {
    println!("cargo:rerun-if-changed=link-x86_64.x");
}