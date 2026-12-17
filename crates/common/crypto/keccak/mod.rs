// Miri cannot execute assembly, so under `cfg(miri)` (and on big-endian or other
// unsupported targets) the portable tiny-keccak implementation at the bottom of this
// file is used instead. This lets Miri run the trie / RLP / common / LEVM test suites.
#[cfg(all(
    target_arch = "aarch64",
    target_os = "linux",
    target_endian = "little",
    not(miri)
))]
core::arch::global_asm!(include_str!("keccak1600-armv8-elf.s"), options(raw));
#[cfg(all(
    target_arch = "aarch64",
    target_os = "macos",
    target_endian = "little",
    not(miri)
))]
core::arch::global_asm!(include_str!("keccak1600-armv8-macho.s"), options(raw));
#[cfg(all(
    target_arch = "x86_64",
    target_endian = "little",
    any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        target_os = "android"
    ),
    not(miri)
))]
core::arch::global_asm!(include_str!("keccak1600-x86_64.s"), options(att_syntax));

pub use imp::*;

// Only ever reached through runtime CPU detection (see `imp::backend`), never through
// compile-time target features: release builds target x86-64-v3 and must keep running on CPUs
// without AVX-512. Detection needs `std`, so `no_std` builds keep the scalar code only.
#[cfg(all(
    target_arch = "x86_64",
    target_endian = "little",
    any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        target_os = "android"
    ),
    feature = "std",
    not(miri)
))]
mod avx512vl;
#[cfg(all(
    target_arch = "x86_64",
    target_endian = "little",
    any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        target_os = "android"
    ),
    feature = "std",
    not(miri)
))]
mod simd_batch;

#[cfg(all(
    target_endian = "little",
    not(miri),
    any(
        all(
            target_arch = "x86_64",
            any(
                target_os = "linux",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd",
                target_os = "dragonfly",
                target_os = "android"
            )
        ),
        all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
    )
))]
mod imp {
    pub(super) const BLOCK_SIZE: usize = 136;

    #[derive(Default, Clone, Copy)]
    #[repr(transparent)]
    pub(super) struct State(pub(super) [u64; 25]);

    type AbsorbFn =
        unsafe extern "C" fn(state: *mut State, buf: *const u8, len: usize, r: usize) -> usize;
    type SqueezeFn = unsafe extern "C" fn(state: *mut State, buf: *mut u8, len: usize, r: usize);
    type PermuteFn = unsafe extern "C" fn(state: *mut State);

    /// One assembly implementation of the sponge. Each `Keccak256` keeps the backend it started
    /// with, so a state is absorbed and squeezed by the same code from start to finish.
    struct Backend {
        absorb: AbsorbFn,
        squeeze: SqueezeFn,
    }

    unsafe extern "C" {
        #[link_name = "SHA3_absorb"]
        unsafe fn SHA3_absorb(state: *mut State, buf: *const u8, len: usize, r: usize) -> usize;
        unsafe fn SHA3_squeeze(state: *mut State, buf: *mut u8, len: usize, r: usize);
        #[cfg(target_arch = "x86_64")]
        #[link_name = "KeccakF1600"]
        unsafe fn native_keccak_f1600_scalar(state: *mut State);
        #[cfg(target_arch = "aarch64")]
        #[link_name = "ethrex_keccak_f1600"]
        unsafe fn native_keccak_f1600_scalar(state: *mut State);
        #[cfg(all(target_arch = "aarch64", feature = "std"))]
        #[link_name = "ethrex_keccak_f1600_cext"]
        unsafe fn native_keccak_f1600_cext(state: *mut State);
    }

    static SCALAR: Backend = Backend {
        absorb: SHA3_absorb,
        squeeze: SHA3_squeeze,
    };

    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    static AVX512VL: Backend = Backend {
        absorb: super::avx512vl::absorb,
        squeeze: super::avx512vl::squeeze,
    };

    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    fn avx512vl_supported() -> bool {
        std::is_x86_feature_detected!("avx512f") && std::is_x86_feature_detected!("avx512vl")
    }

    #[cfg(all(target_arch = "aarch64", feature = "std"))]
    fn aarch64_sha3_supported() -> bool {
        std::arch::is_aarch64_feature_detected!("neon")
            && std::arch::is_aarch64_feature_detected!("sha3")
    }

    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    fn permute_backend() -> (PermuteFn, &'static str) {
        static SELECTED: std::sync::OnceLock<(PermuteFn, &'static str)> =
            std::sync::OnceLock::new();
        *SELECTED.get_or_init(|| {
            if avx512vl_supported() {
                (super::avx512vl::permute_state, "x86_64-avx512vl")
            } else {
                (native_keccak_f1600_scalar, "x86_64-scalar")
            }
        })
    }

    #[cfg(all(target_arch = "aarch64", feature = "std"))]
    fn permute_backend() -> (PermuteFn, &'static str) {
        static SELECTED: std::sync::OnceLock<(PermuteFn, &'static str)> =
            std::sync::OnceLock::new();
        *SELECTED.get_or_init(|| {
            if aarch64_sha3_supported() {
                (native_keccak_f1600_cext, "aarch64-sha3-ce")
            } else {
                (native_keccak_f1600_scalar, "aarch64-scalar")
            }
        })
    }

    #[cfg(not(feature = "std"))]
    fn permute_backend() -> (PermuteFn, &'static str) {
        #[cfg(target_arch = "x86_64")]
        {
            (native_keccak_f1600_scalar, "x86_64-scalar")
        }
        #[cfg(target_arch = "aarch64")]
        {
            (native_keccak_f1600_scalar, "aarch64-scalar")
        }
    }

    /// Applies the 24-round `Keccak-f[1600]` (`KECCAK-p[1600, 24]`) permutation in place
    /// to a 25-lane state (`A[x][y] = state[x + 5 * y]`) in native numerical lane form.
    #[inline]
    pub fn keccak_f1600(state: &mut [u64; 25]) {
        let (permute_fn, _) = permute_backend();
        // SAFETY: `State` is `#[repr(transparent)]` over `[u64; 25]`, `state` is valid,
        // aligned, and uniquely borrowed, and `permute_backend()` checked CPU features.
        unsafe {
            permute_fn(core::ptr::from_mut(state).cast::<State>());
        }
    }

    /// Name of the active `keccak_f1600` backend selected for the current host.
    #[doc(hidden)]
    #[inline]
    pub fn keccak_f1600_backend_name() -> &'static str {
        permute_backend().1
    }

    /// Forces the scalar assembly `keccak_f1600` kernel (for differential testing and benchmarks).
    #[doc(hidden)]
    #[inline]
    pub fn keccak_f1600_scalar(state: &mut [u64; 25]) {
        // SAFETY: `State` is `#[repr(transparent)]` over `[u64; 25]`, `state` is valid,
        // aligned, and uniquely borrowed.
        unsafe {
            native_keccak_f1600_scalar(core::ptr::from_mut(state).cast::<State>());
        }
    }

    /// Forces the portable `tiny_keccak::keccakf` kernel (for differential testing and benchmarks).
    #[doc(hidden)]
    #[inline]
    pub fn keccak_f1600_portable(state: &mut [u64; 25]) {
        tiny_keccak::keccakf(state);
    }

    /// Picks the backend once per process: the AVX-512VL code wherever it runs. On the
    /// permutation alone, per one-block hash, it is 7-9% faster than the scalar code on Intel
    /// (Emerald Rapids) and about level on AMD Zen 5, whose vector logic and rotates have two-cycle
    /// latency. Zen 4 runs them in one cycle and should gain the most, but is unmeasured.
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    fn backend() -> &'static Backend {
        static SELECTED: std::sync::OnceLock<&'static Backend> = std::sync::OnceLock::new();
        SELECTED.get_or_init(|| {
            if avx512vl_supported() {
                &AVX512VL
            } else {
                &SCALAR
            }
        })
    }

    #[cfg(not(all(target_arch = "x86_64", feature = "std")))]
    fn backend() -> &'static Backend {
        &SCALAR
    }

    pub fn keccak_hash(data: impl AsRef<[u8]>) -> [u8; 32] {
        hash_with(backend(), data.as_ref())
    }

    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    #[derive(Clone, Copy)]
    enum BatchBackend {
        Avx512,
        Avx2,
        Scalar,
    }

    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    fn batch_backend() -> BatchBackend {
        static SELECTED: std::sync::OnceLock<BatchBackend> = std::sync::OnceLock::new();
        *SELECTED.get_or_init(|| {
            if avx512vl_supported() {
                BatchBackend::Avx512
            } else if std::is_x86_feature_detected!("avx2") {
                BatchBackend::Avx2
            } else {
                BatchBackend::Scalar
            }
        })
    }

    /// Computes independent Keccak-256 digests for `inputs`, writing them into `outputs`.
    ///
    /// On x86_64 with `std`, uses 8-way AVX-512F+VL or 4-way AVX2 lockstep hashing for
    /// batches of at least 2 inputs; falls back to scalar hashing on other targets or
    /// single-element slices.
    pub fn keccak_hash_batch(inputs: &[&[u8]], outputs: &mut [[u8; 32]]) {
        assert_eq!(inputs.len(), outputs.len());
        #[cfg(all(target_arch = "x86_64", feature = "std"))]
        {
            if inputs.len() >= 2 {
                match batch_backend() {
                    BatchBackend::Avx512 => {
                        let mut i = 0;
                        while i + 8 <= inputs.len() {
                            let chunk = &inputs[i..i + 8];
                            if chunk.iter().all(|s| s.len() <= 1024) {
                                // SAFETY: `batch_backend()` checked avx512f + avx512vl.
                                unsafe {
                                    super::simd_batch::keccak256_x8(chunk, &mut outputs[i..i + 8]);
                                }
                            } else {
                                let b = backend();
                                for (inp, out) in chunk.iter().zip(&mut outputs[i..i + 8]) {
                                    *out = hash_with(b, inp);
                                }
                            }
                            i += 8;
                        }
                        let rem = inputs.len() - i;
                        if rem >= 2 && inputs[i..].iter().all(|s| s.len() <= 1024) {
                            // SAFETY: `batch_backend()` checked avx512f + avx512vl.
                            unsafe {
                                super::simd_batch::keccak256_x8(&inputs[i..], &mut outputs[i..]);
                            }
                        } else if rem > 0 {
                            let b = backend();
                            for (inp, out) in inputs[i..].iter().zip(&mut outputs[i..]) {
                                *out = hash_with(b, inp);
                            }
                        }
                        return;
                    }
                    BatchBackend::Avx2 => {
                        let mut i = 0;
                        while i + 4 <= inputs.len() {
                            let chunk = &inputs[i..i + 4];
                            if chunk.iter().all(|s| s.len() <= 1024) {
                                // SAFETY: `batch_backend()` checked avx2.
                                unsafe {
                                    super::simd_batch::keccak256_x4(chunk, &mut outputs[i..i + 4]);
                                }
                            } else {
                                let b = backend();
                                for (inp, out) in chunk.iter().zip(&mut outputs[i..i + 4]) {
                                    *out = hash_with(b, inp);
                                }
                            }
                            i += 4;
                        }
                        let rem = inputs.len() - i;
                        if rem >= 2 && inputs[i..].iter().all(|s| s.len() <= 1024) {
                            // SAFETY: `batch_backend()` checked avx2.
                            unsafe {
                                super::simd_batch::keccak256_x4(&inputs[i..], &mut outputs[i..]);
                            }
                        } else if rem > 0 {
                            let b = backend();
                            for (inp, out) in inputs[i..].iter().zip(&mut outputs[i..]) {
                                *out = hash_with(b, inp);
                            }
                        }
                        return;
                    }
                    BatchBackend::Scalar => {}
                }
            }
        }
        let b = backend();
        for (input, output) in inputs.iter().zip(outputs.iter_mut()) {
            *output = hash_with(b, input);
        }
    }

    /// Hashes straight from the input instead of going through `Keccak256`: the streaming state
    /// is moved and copied around (tail buffer, `finalize(self)`), and for the short messages
    /// the EVM hashes most (one permutation) that bookkeeping costs up to a tenth of the hash.
    #[inline]
    fn hash_with(backend: &Backend, data: &[u8]) -> [u8; 32] {
        let mut state = State::default();
        if data.len() < BLOCK_SIZE {
            // Fast path for single-block inputs (32 B / 64 B EVM mapping keys, MPT hashes):
            // skips `% BLOCK_SIZE` division and copies the 32-byte digest directly out of the
            // first four 64-bit sponge lanes without a second indirect C-ABI squeeze call.
            let mut last_block = [0u8; BLOCK_SIZE];
            last_block[..data.len()].copy_from_slice(data);
            last_block[data.len()] = 0x01;
            last_block[BLOCK_SIZE - 1] |= 0x80;
            unsafe {
                (backend.absorb)(&mut state, last_block.as_ptr(), BLOCK_SIZE, BLOCK_SIZE);
            }
            let mut hash = [0u8; 32];
            hash[0..8].copy_from_slice(&state.0[0].to_le_bytes());
            hash[8..16].copy_from_slice(&state.0[1].to_le_bytes());
            hash[16..24].copy_from_slice(&state.0[2].to_le_bytes());
            hash[24..32].copy_from_slice(&state.0[3].to_le_bytes());
            return hash;
        }
        let full_blocks_len = data.len() - data.len() % BLOCK_SIZE;
        let tail = &data[full_blocks_len..];

        let mut last_block = [0u8; BLOCK_SIZE];
        last_block[..tail.len()].copy_from_slice(tail);
        last_block[tail.len()] = 0x01;
        last_block[BLOCK_SIZE - 1] |= 0x80;

        let mut hash = [0u8; 32];
        unsafe {
            (backend.absorb)(&mut state, data.as_ptr(), full_blocks_len, BLOCK_SIZE);
            (backend.absorb)(&mut state, last_block.as_ptr(), BLOCK_SIZE, BLOCK_SIZE);
            (backend.squeeze)(&mut state, hash.as_mut_ptr(), hash.len(), BLOCK_SIZE);
        }
        hash
    }

    #[derive(Clone)]
    pub struct Keccak256 {
        backend: &'static Backend,
        state: State,
        tail_buf: [u8; BLOCK_SIZE],
        tail_len: usize,
    }

    impl Default for Keccak256 {
        fn default() -> Self {
            Self::with_backend(backend())
        }
    }

    impl Keccak256 {
        #[inline]
        pub fn new() -> Self {
            Self::default()
        }

        #[inline]
        fn with_backend(backend: &'static Backend) -> Self {
            Self {
                backend,
                state: State::default(),
                tail_buf: [0; BLOCK_SIZE],
                tail_len: 0,
            }
        }

        #[inline]
        pub fn update(&mut self, data: impl AsRef<[u8]>) -> Self {
            let mut data = data.as_ref();
            unsafe {
                // partial block
                if self.tail_len > 0 {
                    let need = BLOCK_SIZE - self.tail_len;
                    if data.len() < need {
                        // still partial block
                        self.tail_buf[self.tail_len..self.tail_len + data.len()]
                            .copy_from_slice(data);
                        self.tail_len += data.len();
                        return self.clone();
                    }

                    // complete block
                    self.tail_buf[self.tail_len..BLOCK_SIZE].copy_from_slice(&data[..need]);

                    (self.backend.absorb)(
                        &mut self.state,
                        self.tail_buf.as_ptr(),
                        self.tail_buf.len(),
                        BLOCK_SIZE,
                    );

                    self.tail_len = 0;
                    self.tail_buf.fill(0);
                    data = &data[need..];
                }
            }

            match data {
                [] => {}
                data if data.len() < BLOCK_SIZE => unsafe {
                    self.tail_len = data.len();
                    self.tail_buf
                        .get_unchecked_mut(..self.tail_len)
                        .copy_from_slice(data);
                },
                data => unsafe {
                    let rem = (self.backend.absorb)(
                        &mut self.state,
                        data.as_ptr(),
                        data.len(),
                        BLOCK_SIZE,
                    );
                    self.tail_len = rem;
                    if rem != 0 {
                        let tail_data = data.get_unchecked(data.len() - rem..);
                        self.tail_buf
                            .get_unchecked_mut(..rem)
                            .copy_from_slice(tail_data);
                    }
                },
            }
            self.clone()
        }

        #[inline]
        pub fn finalize(mut self) -> [u8; 32] {
            let mut hash_buf = [0u8; 32];

            unsafe {
                *self.tail_buf.get_unchecked_mut(self.tail_len) = 0x01;
                *self.tail_buf.get_unchecked_mut(BLOCK_SIZE - 1) |= 0x80;

                (self.backend.absorb)(
                    &mut self.state,
                    self.tail_buf.as_ptr(),
                    self.tail_buf.len(),
                    BLOCK_SIZE,
                );

                (self.backend.squeeze)(
                    &mut self.state,
                    hash_buf.as_mut_ptr(),
                    hash_buf.len(),
                    BLOCK_SIZE,
                );
            }

            hash_buf
        }
    }

    #[cfg(test)]
    mod tests {
        // `alloc` explicitly: the crate is `no_std` without the `std` feature.
        extern crate alloc;

        use super::*;
        use alloc::{vec, vec::Vec};
        use tiny_keccak::{Hasher, Keccak};

        /// Every backend the running CPU can execute, whether dispatch would pick it or not, so
        /// both the scalar fallback and the AVX-512VL code are checked on an AVX-512 machine.
        fn runnable_backends() -> Vec<&'static Backend> {
            #[allow(unused_mut)]
            let mut backends = vec![&SCALAR];
            #[cfg(all(target_arch = "x86_64", feature = "std"))]
            if avx512vl_supported() {
                backends.push(&AVX512VL);
            }
            backends
        }

        fn reference(data: &[u8]) -> [u8; 32] {
            let mut out = [0u8; 32];
            let mut hasher = Keccak::v256();
            hasher.update(data);
            hasher.finalize(&mut out);
            out
        }

        /// splitmix64: deterministic, so a failure reproduces exactly.
        struct Rng(u64);

        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = self.0;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^ (z >> 31)
            }

            fn below(&mut self, bound: usize) -> usize {
                (self.next() % bound as u64) as usize
            }

            fn bytes(&mut self, len: usize) -> Vec<u8> {
                (0..len).map(|_| self.next() as u8).collect()
            }

            fn message(&mut self, max_len: usize) -> Vec<u8> {
                let len = self.below(max_len + 1);
                self.bytes(len)
            }
        }

        fn streaming_one_update(backend: &'static Backend, data: &[u8]) -> [u8; 32] {
            let mut hasher = Keccak256::with_backend(backend);
            hasher.update(data);
            hasher.finalize()
        }

        #[cfg(all(target_arch = "x86_64", feature = "std"))]
        #[test]
        fn dispatch_selects_avx512vl_when_supported() {
            let expected: &'static Backend = if avx512vl_supported() {
                &AVX512VL
            } else {
                &SCALAR
            };
            assert!(core::ptr::eq(backend(), expected));
            assert!(core::ptr::eq(Keccak256::new().backend, expected));
        }

        #[test]
        fn matches_reference_for_every_length_around_the_rate() {
            let mut rng = Rng(1);
            let data = rng.bytes(3 * BLOCK_SIZE + 1);
            for backend in runnable_backends() {
                for len in 0..=data.len() {
                    let expected = reference(&data[..len]);
                    assert_eq!(hash_with(backend, &data[..len]), expected, "len {len}");
                    assert_eq!(
                        streaming_one_update(backend, &data[..len]),
                        expected,
                        "len {len}"
                    );
                }
            }
        }

        #[test]
        fn matches_reference_for_random_lengths() {
            let mut rng = Rng(2);
            for backend in runnable_backends() {
                for _ in 0..500 {
                    let data = rng.message(10_000);
                    let expected = reference(&data);
                    assert_eq!(hash_with(backend, &data), expected, "len {}", data.len());
                    assert_eq!(
                        streaming_one_update(backend, &data),
                        expected,
                        "len {}",
                        data.len()
                    );
                }
            }
        }

        #[test]
        fn keccak_hash_matches_reference() {
            let mut rng = Rng(3);
            for _ in 0..500 {
                let data = rng.message(10_000);
                assert_eq!(keccak_hash(&data), reference(&data), "len {}", data.len());
            }
        }

        #[test]
        fn streaming_matches_reference_across_chunk_boundaries() {
            // Chunk sizes that land exactly on, just before and just after the rate, mixed
            // with arbitrary ones, so a partial tail is completed, flushed and restarted in
            // every possible position.
            const EDGES: [usize; 8] = [0, 1, 7, 8, 135, 136, 137, 272];
            let mut rng = Rng(4);
            for backend in runnable_backends() {
                for _ in 0..500 {
                    let data = rng.message(10_000);
                    let mut hasher = Keccak256::with_backend(backend);
                    let mut fed = 0;
                    while fed < data.len() {
                        let chunk = if rng.below(2) == 0 {
                            EDGES[rng.below(EDGES.len())]
                        } else {
                            rng.below(600)
                        };
                        let end = (fed + chunk).min(data.len());
                        hasher.update(&data[fed..end]);
                        fed = end;
                    }
                    assert_eq!(hasher.finalize(), reference(&data), "len {}", data.len());
                }
            }
        }

        #[test]
        fn finalizing_a_clone_leaves_the_original_usable() {
            // The RLPx MAC reads its running digest by finalizing a clone mid-stream.
            let mut rng = Rng(5);
            for backend in runnable_backends() {
                for _ in 0..100 {
                    let first = rng.message(1_000);
                    let second = rng.message(1_000);
                    let mut hasher = Keccak256::with_backend(backend);
                    hasher.update(&first);
                    assert_eq!(hasher.clone().finalize(), reference(&first));
                    hasher.update(&second);
                    assert_eq!(hasher.finalize(), reference(&[first, second].concat()));
                }
            }
        }

        #[test]
        fn batch_keccak_matches_reference_across_edge_lengths() {
            let mut rng = Rng(42);
            let lens = [
                0usize, 1, 19, 20, 31, 32, 33, 64, 134, 135, 136, 137, 271, 272, 273, 408, 532,
                1024, 1500,
            ];
            let bufs: Vec<Vec<u8>> = lens
                .iter()
                .map(|&len| {
                    let mut v = vec![0u8; len];
                    for b in &mut v {
                        *b = (rng.below(256)) as u8;
                    }
                    v
                })
                .collect();

            for count in 0..=25usize {
                let inputs: Vec<&[u8]> = (0..count)
                    .map(|i| bufs[(i * 7 + count) % bufs.len()].as_slice())
                    .collect();
                let mut outputs = vec![[0u8; 32]; count];
                keccak_hash_batch(&inputs, &mut outputs);
                for (i, (&inp, &out)) in inputs.iter().zip(&outputs).enumerate() {
                    assert_eq!(
                        out,
                        reference(inp),
                        "batch mismatch at count={count} idx={i} len={}",
                        inp.len()
                    );
                }
            }

            #[cfg(all(target_arch = "x86_64", feature = "std"))]
            {
                if std::is_x86_feature_detected!("avx2") {
                    for count in 1..=4usize {
                        let inputs: Vec<&[u8]> = (0..count)
                            .map(|i| bufs[(i * 5 + count) % bufs.len()].as_slice())
                            .collect();
                        let mut outputs = vec![[0u8; 32]; count];
                        unsafe { super::super::simd_batch::keccak256_x4(&inputs, &mut outputs) };
                        for (i, (&inp, &out)) in inputs.iter().zip(&outputs).enumerate() {
                            assert_eq!(
                                out,
                                reference(inp),
                                "avx2 x4 mismatch at count={count} idx={i} len={}",
                                inp.len()
                            );
                        }
                    }
                }
                if avx512vl_supported() {
                    for count in 1..=8usize {
                        let inputs: Vec<&[u8]> = (0..count)
                            .map(|i| bufs[(i * 3 + count) % bufs.len()].as_slice())
                            .collect();
                        let mut outputs = vec![[0u8; 32]; count];
                        unsafe { super::super::simd_batch::keccak256_x8(&inputs, &mut outputs) };
                        for (i, (&inp, &out)) in inputs.iter().zip(&outputs).enumerate() {
                            assert_eq!(
                                out,
                                reference(inp),
                                "avx512 x8 mismatch at count={count} idx={i} len={}",
                                inp.len()
                            );
                        }
                    }
                }
            }
        }

        #[test]
        fn keccak_f1600_all_backends_match_tiny_keccak_and_eip_vectors() {
            // Case 1 from EIPs#12961: all-zero 200-byte state.
            let zero_expected_bytes: [u8; 200] = [
                0xe7, 0xdd, 0xe1, 0x40, 0x79, 0x8f, 0x25, 0xf1, 0x8a, 0x47, 0xc0, 0x33, 0xf9, 0xcc,
                0xd5, 0x84, 0xee, 0xa9, 0x5a, 0xa6, 0x1e, 0x26, 0x98, 0xd5, 0x4d, 0x49, 0x80, 0x6f,
                0x30, 0x47, 0x15, 0xbd, 0x57, 0xd0, 0x53, 0x62, 0x05, 0x4e, 0x28, 0x8b, 0xd4, 0x6f,
                0x8e, 0x7f, 0x2d, 0xa4, 0x97, 0xff, 0xc4, 0x47, 0x46, 0xa4, 0xa0, 0xe5, 0xfe, 0x90,
                0x76, 0x2e, 0x19, 0xd6, 0x0c, 0xda, 0x5b, 0x8c, 0x9c, 0x05, 0x19, 0x1b, 0xf7, 0xa6,
                0x30, 0xad, 0x64, 0xfc, 0x8f, 0xd0, 0xb7, 0x5a, 0x93, 0x30, 0x35, 0xd6, 0x17, 0x23,
                0x3f, 0xa9, 0x5a, 0xeb, 0x03, 0x21, 0x71, 0x0d, 0x26, 0xe6, 0xa6, 0xa9, 0x5f, 0x55,
                0xcf, 0xdb, 0x16, 0x7c, 0xa5, 0x81, 0x26, 0xc8, 0x47, 0x03, 0xcd, 0x31, 0xb8, 0x43,
                0x9f, 0x56, 0xa5, 0x11, 0x1a, 0x2f, 0xf2, 0x01, 0x61, 0xae, 0xd9, 0x21, 0x5a, 0x63,
                0xe5, 0x05, 0xf2, 0x70, 0xc9, 0x8c, 0xf2, 0xfe, 0xbe, 0x64, 0x11, 0x66, 0xc4, 0x7b,
                0x95, 0x70, 0x36, 0x61, 0xcb, 0x0e, 0xd0, 0x4f, 0x55, 0x5a, 0x7c, 0xb8, 0xc8, 0x32,
                0xcf, 0x1c, 0x8a, 0xe8, 0x3e, 0x8c, 0x14, 0x26, 0x3a, 0xae, 0x22, 0x79, 0x0c, 0x94,
                0xe4, 0x09, 0xc5, 0xa2, 0x24, 0xf9, 0x41, 0x18, 0xc2, 0x65, 0x04, 0xe7, 0x26, 0x35,
                0xf5, 0x16, 0x3b, 0xa1, 0x30, 0x7f, 0xe9, 0x44, 0xf6, 0x75, 0x49, 0xa2, 0xec, 0x5c,
                0x7b, 0xff, 0xf1, 0xea,
            ];
            let mut expected_lanes = [0u64; 25];
            let (chunks, rem) = zero_expected_bytes.as_chunks::<8>();
            debug_assert!(rem.is_empty());
            for (lane, chunk) in expected_lanes.iter_mut().zip(chunks) {
                *lane = u64::from_le_bytes(*chunk);
            }

            let mut state_dispatch = [0u64; 25];
            keccak_f1600(&mut state_dispatch);
            assert_eq!(state_dispatch, expected_lanes);

            let mut state_scalar = [0u64; 25];
            keccak_f1600_scalar(&mut state_scalar);
            assert_eq!(state_scalar, expected_lanes);

            let mut state_portable = [0u64; 25];
            keccak_f1600_portable(&mut state_portable);
            assert_eq!(state_portable, expected_lanes);

            // Guard-canary struct to verify assembly kernels write strictly within 200 bytes.
            #[repr(C)]
            struct Guarded {
                prefix: [u64; 4],
                state: [u64; 25],
                suffix: [u64; 4],
            }
            const CANARY: [u64; 4] = [
                0xdead_beef_cafe_babe,
                0x0123_4567_89ab_cdef,
                0xfedc_ba98_7654_3210,
                0x55aa_55aa_aa55_aa55,
            ];

            // Single-bit states across all 1,600 bits + seeded dense random states.
            let mut rng = Rng(0x2026_1217_0021_f160);
            for bit in 0..1600usize {
                let mut input = [0u64; 25];
                input[bit / 64] = 1u64 << (bit % 64);
                let mut ref_out = input;
                tiny_keccak::keccakf(&mut ref_out);

                let mut g = Guarded {
                    prefix: CANARY,
                    state: input,
                    suffix: CANARY,
                };
                keccak_f1600(&mut g.state);
                assert_eq!(g.prefix, CANARY, "prefix canary corrupted at bit={bit}");
                assert_eq!(g.suffix, CANARY, "suffix canary corrupted at bit={bit}");
                assert_eq!(g.state, ref_out, "dispatch mismatch at bit={bit}");

                let mut g_scalar = Guarded {
                    prefix: CANARY,
                    state: input,
                    suffix: CANARY,
                };
                keccak_f1600_scalar(&mut g_scalar.state);
                assert_eq!(g_scalar.prefix, CANARY);
                assert_eq!(g_scalar.suffix, CANARY);
                assert_eq!(g_scalar.state, ref_out, "scalar mismatch at bit={bit}");
            }

            for trial in 0..256usize {
                let mut input = [0u64; 25];
                for lane in &mut input {
                    *lane = rng.next();
                }
                let mut ref_out = input;
                tiny_keccak::keccakf(&mut ref_out);

                let mut out_dispatch = input;
                keccak_f1600(&mut out_dispatch);
                assert_eq!(
                    out_dispatch, ref_out,
                    "random dispatch mismatch trial={trial}"
                );

                let mut out_scalar = input;
                keccak_f1600_scalar(&mut out_scalar);
                assert_eq!(out_scalar, ref_out, "random scalar mismatch trial={trial}");
            }
        }
    }
}

#[cfg(not(all(
    target_endian = "little",
    not(miri),
    any(
        all(
            target_arch = "x86_64",
            any(
                target_os = "linux",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd",
                target_os = "dragonfly",
                target_os = "android"
            )
        ),
        all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
    )
)))]
mod imp {
    use tiny_keccak::{Hasher, Keccak};

    pub fn keccak_hash(data: impl AsRef<[u8]>) -> [u8; 32] {
        let mut out = [0u8; 32];
        let mut h = Keccak::v256();
        h.update(data.as_ref());
        h.finalize(&mut out);
        out
    }

    /// Applies the 24-round `Keccak-f[1600]` (`KECCAK-p[1600, 24]`) permutation in place
    /// to a 25-lane state (`A[x][y] = state[x + 5 * y]`) in native numerical lane form.
    #[inline]
    pub fn keccak_f1600(state: &mut [u64; 25]) {
        tiny_keccak::keccakf(state);
    }

    #[doc(hidden)]
    #[inline]
    pub fn keccak_f1600_backend_name() -> &'static str {
        "portable"
    }

    #[doc(hidden)]
    #[inline]
    pub fn keccak_f1600_scalar(state: &mut [u64; 25]) {
        tiny_keccak::keccakf(state);
    }

    #[doc(hidden)]
    #[inline]
    pub fn keccak_f1600_portable(state: &mut [u64; 25]) {
        tiny_keccak::keccakf(state);
    }

    pub fn keccak_hash_batch(inputs: &[&[u8]], outputs: &mut [[u8; 32]]) {
        assert_eq!(inputs.len(), outputs.len());
        for (input, output) in inputs.iter().zip(outputs.iter_mut()) {
            *output = keccak_hash(input);
        }
    }

    #[derive(Clone)]
    pub struct Keccak256 {
        h: Keccak,
    }

    impl Default for Keccak256 {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Keccak256 {
        #[inline]
        pub fn new() -> Self {
            Self { h: Keccak::v256() }
        }

        #[inline]
        pub fn update(&mut self, data: impl AsRef<[u8]>) -> Self {
            let d = data.as_ref();
            if !d.is_empty() {
                self.h.update(d);
            }
            self.clone()
        }

        #[inline]
        pub fn finalize(self) -> [u8; 32] {
            let mut out = [0u8; 32];
            self.h.finalize(&mut out);
            out
        }
    }
}
