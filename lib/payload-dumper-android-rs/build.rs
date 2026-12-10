use std::path::{Path, PathBuf};

fn find_protoc() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PROTOC") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(if cfg!(windows) { "protoc.exe" } else { "protoc" });
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=update_metadata.proto");
    println!("cargo:rerun-if-changed=part_manifest.proto");

    // The generated bindings are checked in, so a machine without protoc can
    // still build. When protoc is available the .proto files are the source of
    // truth and the bindings are regenerated.
    if find_protoc().is_none() {
        println!("cargo:warning=protoc not found, reusing checked-in generated sources");
        return;
    }

    let path = Path::new(".");
    let out = path
        .join("src/engine")
        .canonicalize()
        .expect("src/engine directory is missing");
    prost_build::Config::new()
        .out_dir(out)
        .compile_protos(
            &["update_metadata.proto", "part_manifest.proto"],
            &[path.to_path_buf()],
        )
        .expect("failed to compile protobuf definitions");
}
