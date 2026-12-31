#[allow(dead_code)]
const PROTOS: [&str; 5] = [
    "proto/messages.proto",
    "proto/messages-common.proto",
    "proto/messages-management.proto",
    "proto/messages-bitcoin.proto",
    "proto/messages-ethereum.proto",
];

fn main() {
    // Without this, Cargo scans the whole package for newer files (path- and mtime-order sensitive).
    println!("cargo:rerun-if-changed=build.rs");
    // prost_build::compile_protos(&PROTOS, &["proto"]).unwrap();
}
