# Run from the root of the copy, after copying #623's Cargo.lock over its own:
# option (a), aws-lc-rs alone, and an explicit P-256 key.
def sub(path, old, new):
    text = open(path).read()
    assert old in text, (path, old)
    open(path, "w").write(text.replace(old, new))


for p in ["Cargo.toml", "mcp/Cargo.toml"]:
    sub(p, 'features = ["ring", "std", "tls12", "logging"]',
        'features = ["aws-lc-rs", "std", "tls12", "logging"]')
    sub(p, 'rcgen = "0.14"',
        'rcgen = { version = "0.14.12", default-features = false, features = ["crypto", "pem", "aws_lc_rs"] }')
for p in ["src/adapters/remote.rs", "src/adapters/paired_hosts.rs", "mcp/src/pin.rs", "mcp/src/http.rs"]:
    sub(p, "rustls::crypto::ring::default_provider", "rustls::crypto::aws_lc_rs::default_provider")
sub("src/adapters/remote.rs", "rcgen::KeyPair::generate().map_err",
    "rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err")
