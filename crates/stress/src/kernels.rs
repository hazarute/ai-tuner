//! The kernels of the heavy load: the same matrix product, made with
//! different arithmetic units of the CPU.

use std::hint::black_box;

/// The matrices are square, with so many rows.
pub const MATRIX_N: usize = 128;
/// Elements of a matrix.
pub(crate) const ELEMENTS: usize = MATRIX_N * MATRIX_N;

/// A matrix by rows. No vector of it crosses a cache line.
#[repr(C, align(64))]
pub(crate) struct Matrix(pub(crate) [f64; ELEMENTS]);

impl Matrix {
    /// It is made where it stays, on the heap: at 128 KiB, a few of them on the
    /// stack would be most of what a thread has.
    pub(crate) fn zeroed() -> Box<Self> {
        let mut matrix = Box::<Self>::new_uninit();
        // SAFETY: the pointer is to the memory of one matrix, which may be
        // written. All of it is, with zero bytes, and those are the float 0.0
        // in every element, so the matrix is initialized.
        unsafe {
            matrix.as_mut_ptr().write_bytes(0, 1);
            matrix.assume_init()
        }
    }

    /// Takes away what it holds: no element equals anything until it is
    /// written again. The compiler must not leave this out, as it could where
    /// every element is written next.
    pub(crate) fn blank(&mut self) {
        self.0.fill(f64::NAN);
        black_box(self);
    }
}

/// What the kernels multiply.
pub(crate) struct Factors {
    a: Box<Matrix>,
    /// The other factor in strips of eight columns, and of sixteen for AVX-512.
    /// A kernel works on one strip after the other, so what it reads next is
    /// always next in memory and stays in the nearest cache.
    b_by_8: Box<Matrix>,
    #[cfg(target_arch = "x86_64")]
    b_by_16: Box<Matrix>,
}

impl Factors {
    /// The factors with the elements `a` and `b` have at a row and a column.
    pub(crate) fn new(a: fn(usize, usize) -> i64, b: fn(usize, usize) -> i64) -> Self {
        let filled = |element: fn(usize, usize) -> i64| {
            let mut matrix = Matrix::zeroed();
            for (at, value) in matrix.0.iter_mut().enumerate() {
                *value = element(at / MATRIX_N, at % MATRIX_N) as f64;
            }
            matrix
        };
        let b = filled(b);
        Self {
            a: filled(a),
            b_by_8: in_strips::<8>(&b),
            #[cfg(target_arch = "x86_64")]
            b_by_16: in_strips::<16>(&b),
        }
    }
}

/// `matrix` in strips of `WIDTH` columns, each by rows.
fn in_strips<const WIDTH: usize>(matrix: &Matrix) -> Box<Matrix> {
    let mut strips = Matrix::zeroed();
    for (at, value) in strips.0.iter_mut().enumerate() {
        let (strip, within) = (at / (WIDTH * MATRIX_N), at % (WIDTH * MATRIX_N));
        let (row, column) = (within / WIDTH, within % WIDTH);
        *value = matrix.0[row * MATRIX_N + strip * WIDTH + column];
    }
    strips
}

/// The arithmetic units a heavy iteration works on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kernel {
    /// One number at a time, which every CPU can do.
    Scalar,
    /// Four numbers at a time, multiplied and added in one step.
    Avx2Fma,
    /// Eight numbers at a time, multiplied and added in one step.
    Avx512,
}

impl Kernel {
    /// Every kernel, in the order they take turns in.
    const ALL: [Kernel; 3] = [Kernel::Scalar, Kernel::Avx2Fma, Kernel::Avx512];

    /// The kernels this CPU can run, always in the same order.
    pub fn available() -> Vec<Kernel> {
        let all = Self::ALL.into_iter();
        all.filter(|kernel| kernel.is_available()).collect()
    }

    #[cfg(target_arch = "x86_64")]
    fn is_available(self) -> bool {
        match self {
            Kernel::Scalar => true,
            Kernel::Avx2Fma => is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma"),
            Kernel::Avx512 => is_x86_feature_detected!("avx512f"),
        }
    }

    #[cfg(not(target_arch = "x86_64"))]
    fn is_available(self) -> bool {
        self == Kernel::Scalar
    }

    /// The name a wrong result of it is reported with.
    pub fn name(self) -> &'static str {
        match self {
            Kernel::Scalar => "heavy-scalar",
            Kernel::Avx2Fma => "heavy-avx2",
            Kernel::Avx512 => "heavy-avx512",
        }
    }

    /// How many products one iteration makes: so many that the turns of all
    /// kernels take about the same time. Each unit then gets its share of a
    /// run, and the iteration that is under way when a run ends weighs the
    /// same whichever it is. The numbers are fixed, not measured as the program
    /// runs, because they are part of the work that speeds are compared for:
    /// who changes them raises [`WORKLOAD_VERSION`](crate::WORKLOAD_VERSION).
    /// The test `turn_times` prints what they come to.
    pub(crate) fn passes(self) -> u32 {
        match self {
            Kernel::Scalar => 1,
            Kernel::Avx2Fma => 8,
            Kernel::Avx512 => 16,
        }
    }

    /// Writes the product of `factors` into `c`, whatever that held.
    ///
    /// Panics if this CPU cannot run the kernel.
    pub(crate) fn multiply(self, factors: &Factors, c: &mut Matrix) {
        assert!(self.is_available(), "this CPU cannot run {self:?}");
        match self {
            Kernel::Scalar => multiply_scalar(factors, c),
            #[cfg(target_arch = "x86_64")]
            // SAFETY: the CPU has AVX2 and FMA, as was just asserted.
            Kernel::Avx2Fma => unsafe { x86::multiply_avx2(factors, c) },
            #[cfg(target_arch = "x86_64")]
            // SAFETY: the CPU has AVX-512F, as was just asserted.
            Kernel::Avx512 => unsafe { x86::multiply_avx512(factors, c) },
            #[cfg(not(target_arch = "x86_64"))]
            Kernel::Avx2Fma | Kernel::Avx512 => unreachable!("not available"),
        }
    }
}

/// Each element is added up on its own, from the first product to the last. The
/// compiler may not change the order of float sums, so it cannot make vectors
/// of this, however much it optimizes.
fn multiply_scalar(factors: &Factors, c: &mut Matrix) {
    const WIDTH: usize = 8;
    let (a_rows, _) = factors.a.0.as_chunks::<MATRIX_N>();
    let (b_rows, _) = factors.b_by_8.0.as_chunks::<WIDTH>();
    for (strip, b_strip) in b_rows.as_chunks::<MATRIX_N>().0.iter().enumerate() {
        for (row, a_row) in a_rows.iter().enumerate() {
            for column in 0..WIDTH {
                let mut sum = 0.0;
                for (a, b_row) in a_row.iter().zip(b_strip) {
                    sum += a * b_row[column];
                }
                c.0[row * MATRIX_N + strip * WIDTH + column] = sum;
            }
        }
    }
}

/// The kernels with vectors. Each block of the result is four rows by two
/// vectors: its eight sums stay in registers while every product for them is
/// added, which is just what keeps two multiply-add units busy that take four
/// steps for a result.
#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::{
        __m256d, __m512d, _mm256_fmadd_pd, _mm256_loadu_pd, _mm256_set1_pd, _mm256_setzero_pd,
        _mm256_storeu_pd, _mm512_fmadd_pd, _mm512_loadu_pd, _mm512_set1_pd, _mm512_setzero_pd,
        _mm512_storeu_pd,
    };

    use super::{Factors, MATRIX_N, Matrix};

    /// Rows of a block.
    const ROWS: usize = 4;

    #[target_feature(enable = "avx2,fma")]
    pub(super) fn multiply_avx2(factors: &Factors, c: &mut Matrix) {
        const LANES: usize = 4;
        const WIDTH: usize = 2 * LANES;
        let (a_rows, _) = factors.a.0.as_chunks::<MATRIX_N>();
        let (b_rows, _) = factors.b_by_8.0.as_chunks::<WIDTH>();
        for (strip, b_strip) in b_rows.as_chunks::<MATRIX_N>().0.iter().enumerate() {
            for (block, a_block) in a_rows.as_chunks::<ROWS>().0.iter().enumerate() {
                let mut sums = [[_mm256_setzero_pd(); 2]; ROWS];
                for (k, b_row) in b_strip.iter().enumerate() {
                    let b = load_256(b_row);
                    for (sums, a_row) in sums.iter_mut().zip(a_block) {
                        let a = _mm256_set1_pd(a_row[k]);
                        sums[0] = _mm256_fmadd_pd(a, b[0], sums[0]);
                        sums[1] = _mm256_fmadd_pd(a, b[1], sums[1]);
                    }
                }
                for (row, sums) in sums.into_iter().enumerate() {
                    let at = (block * ROWS + row) * MATRIX_N + strip * WIDTH;
                    let (halves, _) = c.0[at..at + WIDTH].as_chunks_mut::<LANES>();
                    for (half, sum) in halves.iter_mut().zip(sums) {
                        // SAFETY: `half` is four floats that may be written;
                        // the instruction asks for no alignment.
                        unsafe { _mm256_storeu_pd(half.as_mut_ptr(), sum) };
                    }
                }
            }
        }
    }

    #[target_feature(enable = "avx2,fma")]
    #[inline]
    fn load_256(row: &[f64; 8]) -> [__m256d; 2] {
        let from = row.as_ptr();
        // SAFETY: `row` is eight floats: four from its start and four after
        // them. The instruction asks for no alignment.
        unsafe { [_mm256_loadu_pd(from), _mm256_loadu_pd(from.add(4))] }
    }

    #[target_feature(enable = "avx512f")]
    pub(super) fn multiply_avx512(factors: &Factors, c: &mut Matrix) {
        const LANES: usize = 8;
        const WIDTH: usize = 2 * LANES;
        let (a_rows, _) = factors.a.0.as_chunks::<MATRIX_N>();
        let (b_rows, _) = factors.b_by_16.0.as_chunks::<WIDTH>();
        for (strip, b_strip) in b_rows.as_chunks::<MATRIX_N>().0.iter().enumerate() {
            for (block, a_block) in a_rows.as_chunks::<ROWS>().0.iter().enumerate() {
                let mut sums = [[_mm512_setzero_pd(); 2]; ROWS];
                for (k, b_row) in b_strip.iter().enumerate() {
                    let b = load_512(b_row);
                    for (sums, a_row) in sums.iter_mut().zip(a_block) {
                        let a = _mm512_set1_pd(a_row[k]);
                        sums[0] = _mm512_fmadd_pd(a, b[0], sums[0]);
                        sums[1] = _mm512_fmadd_pd(a, b[1], sums[1]);
                    }
                }
                for (row, sums) in sums.into_iter().enumerate() {
                    let at = (block * ROWS + row) * MATRIX_N + strip * WIDTH;
                    let (halves, _) = c.0[at..at + WIDTH].as_chunks_mut::<LANES>();
                    for (half, sum) in halves.iter_mut().zip(sums) {
                        // SAFETY: `half` is eight floats that may be written;
                        // the instruction asks for no alignment.
                        unsafe { _mm512_storeu_pd(half.as_mut_ptr(), sum) };
                    }
                }
            }
        }
    }

    #[target_feature(enable = "avx512f")]
    #[inline]
    fn load_512(row: &[f64; 16]) -> [__m512d; 2] {
        let from = row.as_ptr();
        // SAFETY: `row` is sixteen floats: eight from its start and eight
        // after them. The instruction asks for no alignment.
        unsafe { [_mm512_loadu_pd(from), _mm512_loadu_pd(from.add(8))] }
    }
}
