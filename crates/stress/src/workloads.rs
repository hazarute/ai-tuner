//! Self-verifying workloads. Reference values are computed once; every
//! iteration's full result is compared against them.

use std::hint::black_box;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const LIGHT_INPUT_LEN: usize = 1 << 20;
pub const MATRIX_N: usize = 128;

/// FNV-1a 64-bit hash.
pub fn fnv1a64(data: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET;
    for &byte in data {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// The fixed 1 MiB light-workload input: byte `i` is `i % 251`.
pub fn light_input() -> Vec<u8> {
    (0..LIGHT_INPUT_LEN).map(|i| (i % 251) as u8).collect()
}

fn matrix_a(i: usize, j: usize) -> i64 {
    ((7 * i + 3 * j) % 17) as i64 - 8
}

fn matrix_b(i: usize, j: usize) -> i64 {
    ((5 * i + 11 * j) % 13) as i64 - 6
}

/// Exact integer reference product `A·B` (row-major).
pub fn heavy_reference() -> Vec<i64> {
    let mut c = vec![0i64; MATRIX_N * MATRIX_N];
    for i in 0..MATRIX_N {
        for k in 0..MATRIX_N {
            let a = matrix_a(i, k);
            for j in 0..MATRIX_N {
                c[i * MATRIX_N + j] += a * matrix_b(k, j);
            }
        }
    }
    c
}

/// Inputs and precomputed references, shared read-only between workers.
pub struct Workloads {
    light_input: Vec<u8>,
    light_expected: u64,
    a: Vec<f64>,
    b: Vec<f64>,
    heavy_expected: Vec<i64>,
}

impl Workloads {
    pub fn new() -> Self {
        let light_input = light_input();
        let light_expected = fnv1a64(&light_input);
        let a = (0..MATRIX_N * MATRIX_N)
            .map(|x| matrix_a(x / MATRIX_N, x % MATRIX_N) as f64)
            .collect();
        let b = (0..MATRIX_N * MATRIX_N)
            .map(|x| matrix_b(x / MATRIX_N, x % MATRIX_N) as f64)
            .collect();
        Self {
            light_input,
            light_expected,
            a,
            b,
            heavy_expected: heavy_reference(),
        }
    }

    /// One light iteration. `corrupt` perturbs the computed result (fault injection).
    /// Returns a mismatch description, or `None` when the result is correct.
    pub fn light_iteration(&self, corrupt: bool) -> Option<String> {
        let mut got = fnv1a64(black_box(&self.light_input));
        if corrupt {
            got ^= 1;
        }
        (got != self.light_expected).then(|| {
            format!(
                "fnv1a64 expected {:#018x}, got {got:#018x}",
                self.light_expected
            )
        })
    }

    /// One heavy iteration (128x128 f64 matmul), compared element-wise to the reference.
    pub fn heavy_iteration(&self, corrupt: bool) -> Option<String> {
        let a = black_box(&self.a);
        let b = black_box(&self.b);
        let mut c = vec![0.0f64; MATRIX_N * MATRIX_N];
        for i in 0..MATRIX_N {
            for k in 0..MATRIX_N {
                let aik = a[i * MATRIX_N + k];
                for j in 0..MATRIX_N {
                    c[i * MATRIX_N + j] += aik * b[k * MATRIX_N + j];
                }
            }
        }
        if corrupt {
            c[0] += 1.0;
        }
        let c = black_box(c);
        let mut bad = 0usize;
        let mut first = None;
        for (idx, (&got, &want)) in c.iter().zip(&self.heavy_expected).enumerate() {
            if got != want as f64 {
                bad += 1;
                first.get_or_insert((idx, got, want));
            }
        }
        first.map(|(idx, got, want)| {
            format!(
                "{bad} of {} elements differ; first at [{}][{}]: expected {want}, got {got}",
                MATRIX_N * MATRIX_N,
                idx / MATRIX_N,
                idx % MATRIX_N
            )
        })
    }
}

impl Default for Workloads {
    fn default() -> Self {
        Self::new()
    }
}
