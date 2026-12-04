fn main() {
    eprintln!(
        "passerelle {} (protocol {}): agent not implemented yet",
        env!("CARGO_PKG_VERSION"),
        passerelle_proto::PROTOCOL_VERSION
    );
    std::process::exit(1);
}
