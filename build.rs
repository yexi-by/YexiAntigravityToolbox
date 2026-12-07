use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use flate2::Compression;
use flate2::write::DeflateEncoder;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dict_path = manifest_dir.join("dict").join("zh-CN.json");
    println!("cargo:rerun-if-changed={}", dict_path.display());

    let raw = fs::read(&dict_path).expect("failed to read dict/zh-CN.json");
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&raw).expect("failed to compress dict");
    let compressed = encoder.finish().expect("failed to finish deflate stream");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    fs::write(out_dir.join("zh-CN.json.deflate"), compressed)
        .expect("failed to write compressed dict");
}
