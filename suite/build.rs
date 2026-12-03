// The migrations compile into the binary, so a new migration file has to
// rebuild it.
fn main() {
    println!("cargo::rerun-if-changed=database/migrations");
}
