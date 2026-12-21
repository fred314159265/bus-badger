fn main() {
    println!("cargo:rerun-if-env-changed=BUS_BADGER_SENTRY_DSN");
    tauri_build::build();
}
