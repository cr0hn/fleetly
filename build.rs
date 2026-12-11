// Rebuild when the embedded OMP extension changes (include_dir! does not track it).
fn main() {
    println!("cargo:rerun-if-changed=bridges/omp/extension");
}
