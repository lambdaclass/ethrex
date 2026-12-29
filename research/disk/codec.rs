#[link(name = "zstd")]
extern "C" {
    fn ZSTD_compress(dst: *mut u8, cap: usize, src: *const u8, len: usize, level: i32) -> usize;
    fn ZSTD_decompress(dst: *mut u8, cap: usize, src: *const u8, len: usize) -> usize;
}
pub fn roundtrip(b: &[u8]) -> (usize, u128) {
    let mut z = vec![0; b.len() * 2 + 256];
    let mut back = vec![0; b.len()];
    // Each call owns its output buffer and borrows a disjoint input for its duration.
    unsafe {
        let n = ZSTD_compress(z.as_mut_ptr(), z.len(), b.as_ptr(), b.len(), 3);
        assert!(n <= z.len());
        let begin = std::time::Instant::now();
        assert_eq!(
            ZSTD_decompress(back.as_mut_ptr(), b.len(), z.as_ptr(), n),
            b.len()
        );
        let ns = begin.elapsed().as_nanos();
        assert_eq!(b, back);
        (n.min(b.len()), ns)
    }
}
