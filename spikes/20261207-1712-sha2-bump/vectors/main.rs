use std::fmt::Write as _;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn main() {
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let lengths = (0..=1024).chain([65_535, 65_536, 65_537, 300_000]);
    let mut compared = 0;
    for len in lengths {
        let input = &data[..len];
        let before = {
            use old::Digest as _;
            format!("{:x}", old::Sha256::digest(input))
        };
        use new::Digest as _;
        assert_eq!(before, hex(&new::Sha256::digest(input)), "one shot, {len}");
        let mut hasher = new::Sha256::new();
        for chunk in input.chunks(4096 + 1) {
            hasher.update(chunk);
        }
        assert_eq!(before, hex(&hasher.finalize()), "in chunks, {len}");
        compared += 1;
    }
    println!("{compared} lengths equal");
    use new::Digest as _;
    println!("abc  sha2 0.11  {}", hex(&new::Sha256::digest(b"abc")));
}
