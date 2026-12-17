//! Throwaway, for `tests/` of the patched copy: the two TLS paths that
//! name no provider. A real HTTPS GET through ureq's default agent (what
//! `updates.rs` and promptbox use) and rustls's from-features default.
#[test]
#[ignore = "spike: network"]
fn no_provider_named() {
    let reply = ureq::get("https://api.github.com/zen")
        .header("User-Agent", "spike")
        .call()
        .unwrap();
    println!("ureq status {}", reply.status());
    let roots = rustls::RootCertStore::empty();
    let _ = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    println!("rustls default provider installed: {}", rustls::crypto::CryptoProvider::get_default().is_some());
}
