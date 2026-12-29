//! Self-verifying workloads. Reference values are computed once; every
//! iteration's full result is compared against them.

use std::hint::black_box;

pub use crate::kernels::MATRIX_N;
use crate::kernels::{ELEMENTS, Factors, Kernel, Matrix};

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const LIGHT_INPUT_LEN: usize = 1 << 20;
/// The element that fault injection perturbs: none that is first in a row, a
/// vector or a pass over the result.
const CORRUPTED: usize = 77 * MATRIX_N + 13;

/// What goes wrong with one element of the product number `pass` of a heavy
/// iteration, to see that it is found.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Slip {
    /// It is off by one.
    Wrong { pass: u32 },
    /// It is not written: what was there before stays.
    #[cfg(test)]
    Unwritten { pass: u32 },
}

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

/// The bits of `x` well mixed (SplitMix64).
fn mixed(x: usize) -> u64 {
    let mut x = (x as u64).wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// The `at`th element of the inputs: odd, of either sign and below 2^23 in
/// size. A product of two has up to 46 bits, and the 128 of an element of the
/// result stay below 2^53 together, so no float on the way is rounded.
fn element(at: usize) -> i64 {
    ((mixed(at) >> 40) as i64 - (1 << 23)) | 1
}

fn matrix_a(i: usize, j: usize) -> i64 {
    element(i * MATRIX_N + j)
}

fn matrix_b(i: usize, j: usize) -> i64 {
    element(ELEMENTS + i * MATRIX_N + j)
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
    pub(crate) factors: Factors,
    /// The integer product, of which each element fits a float exactly.
    heavy_expected: Vec<f64>,
}

impl Workloads {
    pub fn new() -> Self {
        let light_input = light_input();
        let light_expected = fnv1a64(&light_input);
        Self {
            light_input,
            light_expected,
            factors: Factors::new(matrix_a, matrix_b),
            heavy_expected: heavy_reference().iter().map(|&v| v as f64).collect(),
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

    /// One heavy iteration of `kernel`: the 128x128 f64 matrix product, made
    /// as often as fills its turn, and each time compared element-wise to the
    /// reference. `corrupt` perturbs one element of the first product.
    /// Returns the first mismatch.
    ///
    /// Panics if this CPU cannot run `kernel`.
    pub fn heavy_iteration(&self, kernel: Kernel, corrupt: bool) -> Option<String> {
        let slip = corrupt.then_some(Slip::Wrong { pass: 0 });
        self.heavy_turn(kernel, &mut Matrix::zeroed(), slip)
    }

    /// The iteration of [`Workloads::heavy_iteration`], with its products made
    /// in `c`, whatever that holds, and with `slip` in one of them.
    pub(crate) fn heavy_turn(
        &self,
        kernel: Kernel,
        c: &mut Matrix,
        slip: Option<Slip>,
    ) -> Option<String> {
        let mut found = None;
        for pass in 0..kernel.passes() {
            // The product before left the right numbers here, and one that is
            // not written this time must not pass for right.
            c.blank();
            #[cfg(test)]
            let before = c.0[CORRUPTED];
            kernel.multiply(black_box(&self.factors), c);
            match slip {
                Some(Slip::Wrong { pass: at }) if at == pass => c.0[CORRUPTED] += 1.0,
                #[cfg(test)]
                Some(Slip::Unwritten { pass: at }) if at == pass => c.0[CORRUPTED] = before,
                _ => {}
            }
            found = found.or(self.check(black_box(c)));
        }
        found
    }

    /// Compares every element of `c` with the reference, exactly.
    fn check(&self, c: &Matrix) -> Option<String> {
        let differ = |(got, want): (&f64, &f64)| got != want;
        let pairs = c.0.iter().zip(&self.heavy_expected);
        // Counted without a way out, which is much faster than a search: time
        // spent here is time the CPU is not under the load.
        let bad: u64 = pairs.clone().map(|pair| u64::from(differ(pair))).sum();
        if bad == 0 {
            return None;
        }
        let first = pairs.clone().position(differ)?;
        Some(format!(
            "{bad} of {ELEMENTS} elements differ; first at [{}][{}]: expected {}, got {}",
            first / MATRIX_N,
            first % MATRIX_N,
            self.heavy_expected[first],
            c.0[first]
        ))
    }
}

impl Default for Workloads {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_is_always_available_and_the_order_is_fixed() {
        let available = Kernel::available();
        assert_eq!(available[0], Kernel::Scalar);
        let order = [Kernel::Scalar, Kernel::Avx2Fma, Kernel::Avx512];
        let expected: Vec<Kernel> = order
            .into_iter()
            .filter(|k| available.contains(k))
            .collect();
        assert_eq!(available, expected);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_kernel_is_available_where_the_cpu_has_its_units() {
        let available = Kernel::available();
        let avx2 = is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma");
        assert_eq!(available.contains(&Kernel::Avx2Fma), avx2);
        let avx512 = is_x86_feature_detected!("avx512f");
        assert_eq!(available.contains(&Kernel::Avx512), avx512);
    }

    /// Each kernel alone, straight from its arithmetic, against the product
    /// made with integers.
    #[test]
    fn every_available_kernel_gives_the_integer_product() {
        let workloads = Workloads::new();
        let expected: Vec<f64> = heavy_reference().iter().map(|&v| v as f64).collect();
        for kernel in Kernel::available() {
            let mut c = Matrix::zeroed();
            c.blank();
            kernel.multiply(&workloads.factors, &mut c);
            assert!(c.0[..] == expected[..], "{kernel:?}");
            assert_eq!(workloads.heavy_iteration(kernel, false), None, "{kernel:?}");
        }
    }

    #[test]
    fn a_single_wrong_element_is_found_for_every_kernel() {
        let workloads = Workloads::new();
        for kernel in Kernel::available() {
            let found = workloads.heavy_iteration(kernel, true).expect("found");
            assert!(found.starts_with("1 of 16384 elements differ"), "{found}");
        }
    }

    /// Whichever product of a turn it is in.
    #[test]
    fn a_wrong_or_unwritten_element_is_found_in_every_product_of_a_turn() {
        let workloads = Workloads::new();
        let mut c = Matrix::zeroed();
        for kernel in Kernel::available() {
            for pass in 0..kernel.passes() {
                for slip in [Slip::Wrong { pass }, Slip::Unwritten { pass }] {
                    // The turn before left the right numbers in it.
                    assert_eq!(workloads.heavy_turn(kernel, &mut c, None), None);
                    let found = workloads.heavy_turn(kernel, &mut c, Some(slip));
                    let found = found.unwrap_or_else(|| panic!("{kernel:?}: {slip:?}"));
                    assert!(found.starts_with("1 of 16384 elements differ"), "{found}");
                }
            }
        }
    }

    /// Who runs a load need not have much of a stack: one that runs over ends
    /// the whole program, and that counts against the values under test.
    #[test]
    fn a_load_needs_little_stack() {
        let small = std::thread::Builder::new().stack_size(96 * 1024);
        let ran = small.spawn(|| {
            let workloads = Workloads::new();
            let turns = Kernel::available().into_iter();
            let mut found = turns.filter_map(|kernel| workloads.heavy_iteration(kernel, false));
            assert_eq!(found.next(), None);
            let pattern = crate::Pattern::SingleCoreHeavy { cpu: 0 };
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let run = crate::run(&pattern, std::time::Duration::from_millis(50), &cancel);
            assert_eq!(run.unwrap().mismatch_count, 0);
        });
        ran.unwrap().join().unwrap();
    }

    /// The smallest error there can be, wherever it is.
    #[test]
    fn the_comparison_finds_one_wrong_bit_in_any_element() {
        let workloads = Workloads::new();
        let mut c = Matrix::zeroed();
        Kernel::Scalar.multiply(&workloads.factors, &mut c);
        assert_eq!(workloads.check(&c), None);
        for at in 0..c.0.len() {
            let right = c.0[at];
            c.0[at] = f64::from_bits(right.to_bits() ^ 1);
            let found = workloads.check(&c).expect("found");
            let place = format!("first at [{}][{}]", at / MATRIX_N, at % MATRIX_N);
            assert!(
                found.starts_with("1 of ") && found.contains(&place),
                "{found}"
            );
            c.0[at] = right;
        }
        c.0[3] = f64::NAN;
        assert!(workloads.check(&c).is_some());
    }

    /// Whatever order a kernel adds in, no sum on the way is rounded: all the
    /// products of an element together, without their signs, stay below 2^53.
    #[test]
    fn no_partial_sum_can_be_rounded() {
        let mut largest = 0;
        for i in 0..MATRIX_N {
            for j in 0..MATRIX_N {
                let products = (0..MATRIX_N).map(|k| (matrix_a(i, k) * matrix_b(k, j)).abs());
                largest = largest.max(products.sum::<i64>());
            }
        }
        assert!(largest < 1 << 53, "{largest}");
        // And the sums are long: they reach far into the mantissa.
        assert!(largest > 1 << 51, "{largest}");
        let longest = heavy_reference().iter().map(|v| v.abs()).max().unwrap();
        assert!(longest > 1 << 48, "{longest}");
    }

    /// Not a check: prints how long a turn of each load takes. The passes of
    /// the kernels are chosen by it.
    /// `cargo test --release -p aituner-stress turn_times -- --ignored --nocapture`
    #[test]
    #[ignore = "prints figures of this computer"]
    fn turn_times() {
        let workloads = Workloads::new();
        let median = |turn: &mut dyn FnMut() -> Option<String>| {
            let mut took: Vec<_> = (0..201)
                .map(|_| {
                    let start = std::time::Instant::now();
                    assert_eq!(turn(), None);
                    start.elapsed()
                })
                .collect();
            took.sort();
            took[took.len() / 2]
        };
        println!(
            "light: {:?}",
            median(&mut || workloads.light_iteration(false))
        );
        let mut c = Matrix::zeroed();
        for kernel in Kernel::available() {
            let turn = median(&mut || workloads.heavy_turn(kernel, &mut c, None));
            println!("{}: {turn:?}, {} passes", kernel.name(), kernel.passes());
        }
    }
}
