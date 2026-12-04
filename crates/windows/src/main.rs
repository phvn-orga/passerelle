//! passerelle agent for the Windows PC.
//!
//! The crate is a workspace member on every OS, but its code and its
//! dependencies only exist on Windows: elsewhere it builds to a stub, so that
//! `cargo test --workspace` on Linux compiles nothing Windows-specific.

fn main() {
    if cfg!(windows) {
        eprintln!(
            "passerelle {} (protocol {}): agent not implemented yet",
            env!("CARGO_PKG_VERSION"),
            passerelle_proto::PROTOCOL_VERSION
        );
    } else {
        eprintln!("passerelle-windows only runs on Windows");
    }
    std::process::exit(1);
}
