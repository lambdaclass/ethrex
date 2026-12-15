//! BN254's G2 membership test on ZisK's in-place Fp2 operations ([`crate::bn254_final_exp`]), for
//! the pairing check's G2 points: Dai, Lin, Zhao and Zhou, "Fast subgroup membership testings for
//! G1, G2 and GT on pairing-friendly curves" (IACR ePrint 2022/348), for BN curves:
//!
//!   Q ∈ G2  ⟺  [x+1]Q + ψ([x]Q) + ψ²([x]Q) = ψ³([2x]Q),
//!
//! the condition ziskos's `is_on_subgroup_twist_bn254` states, with ψ the twist's Frobenius and x
//! the curve parameter. One 63-bit scalar multiplication, where [r]Q = O takes a 254-bit one.
//!
//! Why it accepts exactly G2 (the tests check every number in exact integers):
//! - E′(Fp2) has r·h2 points, h2 = p − 1 + t = 2p − r with t = 6x² + 1, gcd(r, h2) = 1, h2 odd.
//!   ψ satisfies ψ² − t·ψ + p = 0 on E′ (Galbraith and Scott, 2008), so φ = (x+1) + x·ψ + x·ψ² −
//!   2x·ψ³ is a + b·ψ for integers a and b.
//! - φ sends G2 to O: there ψ is [p], and x+1 + x·p + x·p² − 2x·p³ ≡ 0 (mod r).
//! - φ is injective on the h2-part H: with φ̄ = a + b·(t − ψ), also an endomorphism over Fp2,
//!   φ̄·φ = [N] for N = a² + a·b·t + b²·p, and gcd(N, h2) = 1, so [N] and φ are injective on H.
//! - Q = Q_r + Q_h with Q_r ∈ G2 and Q_h ∈ H: φ(Q) = φ(Q_h), which is O exactly when Q_h = O.
//!
//! The arithmetic is affine on the twist, each slope's inverse from ziskos's hint, checked. A
//! zero denominator returns "not in G2", which is exact: for Q ∈ G2 every point the test meets is
//! [k]Q for some k ≢ 0 (mod r) (0 < k < 2^64 < r in [x]Q; x ≢ ±1, x+1 ≢ ±x·p, 2x·p³ ≢ ±x·p²
//! (mod r) at the closing sums), so none is O and no sum adds a point to itself or its opposite;
//! and E′(Fp2) has no point of order 2 (h2 and r odd), so a doubling never divides by 2·y = 0.
//!
//! Compiled on the host under `cfg(test)` against models of the ZisK operations.

use crate::bn254_final_exp::{
    self as tower, Fp2, GAMMA, MINUS_ONE, THREE, X_DIGITS, X_NEGATIVE, X_POSITIVE, ZERO, inverse,
    mul, square, sub,
};

/// A G2 point on the twist, affine: x ‖ y, ziskos's `[u64; 16]` layout.
pub(crate) type G2 = [Fp2; 2];

/// Whether `q`, a point on the twist with canonical coordinates other than (0, 0), is in G2.
pub(crate) fn in_g2(q: &G2) -> bool {
    let Some(xq) = times_x(q) else {
        return false;
    };
    // [x+1]Q + ψ([x]Q)
    let mut left = xq;
    if !add_point(&mut left, q) || !add_point(&mut left, &psi(&xq, 1)) {
        return false;
    }
    // ψ³([2x]Q) − ψ²([x]Q), with −ψ²(P) = (x_P·ξ^((p²−1)/3), y_P) since ξ^((p²−1)/2) = −1
    let mut two_xq = xq;
    if !double_point(&mut two_xq) {
        return false;
    }
    let mut right = psi(&two_xq, 3);
    let mut minus_c = xq;
    mul(&mut minus_c[0], &GAMMA[1][1]);
    if !add_point(&mut right, &minus_c) {
        return false;
    }
    left == right
}

/// [x]Q, left to right over x's signed digits, or `None` at a zero denominator.
fn times_x(q: &G2) -> Option<G2> {
    let mut minus_q = *q;
    mul(&mut minus_q[1], &MINUS_ONE);
    let mut t = *q;
    for digit in (0..X_DIGITS - 1).rev() {
        if !double_point(&mut t) {
            return None;
        }
        let (positive, negative) = (
            (X_POSITIVE >> digit) & 1 == 1,
            (X_NEGATIVE >> digit) & 1 == 1,
        );
        if (positive && !add_point(&mut t, q)) || (negative && !add_point(&mut t, &minus_q)) {
            return None;
        }
    }
    Some(t)
}

/// ψ^power(p) for power 1, 2 or 3: ψ^k(x, y) = (x^(p^k)·ξ^((p^k−1)/3), y^(p^k)·ξ^((p^k−1)/2)),
/// the coordinates conjugated for an odd power.
fn psi(point: &G2, power: usize) -> G2 {
    let mut out = *point;
    let gamma = &GAMMA[power - 1];
    for (coordinate, factor) in out.iter_mut().zip([&gamma[1], &gamma[2]]) {
        if power != 2 {
            tower::conjugate(coordinate);
        }
        mul(coordinate, factor);
    }
    out
}

/// T doubled in place, or false when 2·y_T = 0: λ = 3·x_T²/(2·y_T).
fn double_point(t: &mut G2) -> bool {
    let [x, y] = t;
    let mut denominator = *y;
    tower::double(&mut denominator);
    if denominator == ZERO {
        return false;
    }
    let scale = inverse(&denominator);
    let mut lambda = *x;
    square(&mut lambda);
    mul(&mut lambda, &THREE);
    mul(&mut lambda, &scale);
    step(lambda, x, y, None);
    true
}

/// T plus `q` in place, or false when they share x (T = ±q): λ = (y_q − y_T)/(x_q − x_T).
fn add_point(t: &mut G2, q: &G2) -> bool {
    let [x, y] = t;
    let mut denominator = q[0];
    sub(&mut denominator, x);
    if denominator == ZERO {
        return false;
    }
    let scale = inverse(&denominator);
    let mut lambda = q[1];
    sub(&mut lambda, y);
    mul(&mut lambda, &scale);
    step(lambda, x, y, Some(&q[0]));
    true
}

/// The new point of slope `lambda` from (x, y): x′ = λ² − x − x_q, with x_q = x for a doubling,
/// and y′ = λ·(x − x′) − y.
fn step(lambda: Fp2, x: &mut Fp2, y: &mut Fp2, x_q: Option<&Fp2>) {
    let mut new_x = lambda;
    square(&mut new_x);
    match x_q {
        Some(x_q) => {
            sub(&mut new_x, x);
            sub(&mut new_x, x_q);
        }
        None => {
            let mut twice = *x;
            tower::double(&mut twice);
            sub(&mut new_x, &twice);
        }
    }
    let mut new_y = *x;
    sub(&mut new_y, &new_x);
    mul(&mut new_y, &lambda);
    sub(&mut new_y, y);
    *x = new_x;
    *y = new_y;
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;

    use ark_bn254::{Fq2, Fr, G2Affine, G2Projective};
    use ark_ec::{AffineRepr, CurveGroup, PrimeGroup};
    use ark_ff::PrimeField;

    use super::*;
    use crate::bn254_final_exp::syscall::{INVERSES, OPERATIONS, fq2, limbs};
    use crate::bn254_final_exp::tests::{
        X, modulus, natural_add, natural_pow, natural_sub, next, order, random_fq, trimmed,
    };
    use crate::host::bigint::{self, Natural};

    fn from_ark(q: &G2Affine) -> G2 {
        let (x, y) = q.xy().expect("a finite point");
        [limbs(x), limbs(y)]
    }

    fn to_ark(q: &G2) -> G2Affine {
        G2Affine::new_unchecked(fq2(&q[0]), fq2(&q[1]))
    }

    /// A random point on the twist: a random x until x³ + b′ is a square.
    fn random_twist_point(state: &mut u64) -> G2Affine {
        loop {
            let x = Fq2::new(random_fq(state), random_fq(state));
            if let Some(point) = G2Affine::get_point_from_x_unchecked(x, next(state) & 1 == 1) {
                return point;
            }
        }
    }

    fn natural(value: u64) -> Natural {
        bigint::from_u64(value)
    }

    fn rem(a: &[u64], m: &[u64]) -> Natural {
        bigint::div_rem(a, m).1
    }

    fn gcd(a: &[u64], b: &[u64]) -> Natural {
        let (mut a, mut b) = (trimmed(a.to_vec()), trimmed(b.to_vec()));
        while !b.is_empty() {
            let r = rem(&a, &b);
            a = b;
            b = r;
        }
        a
    }

    /// p, r, t and h2, from x.
    fn curve() -> (Natural, Natural, Natural, Natural) {
        let (p, r) = (modulus(), order());
        let t = natural_add(&bigint::mul(&[6], &natural_pow(&[X], 2)), &[1]);
        let h2 = natural_sub(&natural_add(&p, &t), &[1]);
        (p, r, t, h2)
    }

    /// An element a + b·ψ of Z[ψ]/(m), ψ² = t·ψ − p.
    #[derive(Clone)]
    struct Endo {
        a: Natural,
        b: Natural,
    }

    struct Ring {
        m: Natural,
        t: Natural,
        p: Natural,
    }

    impl Ring {
        fn reduce(&self, v: &[u64]) -> Natural {
            rem(v, &self.m)
        }

        fn neg(&self, v: &[u64]) -> Natural {
            let v = self.reduce(v);
            if v.is_empty() {
                v
            } else {
                natural_sub(&self.m, &v)
            }
        }

        fn add(&self, u: &Endo, v: &Endo) -> Endo {
            Endo {
                a: self.reduce(&natural_add(&u.a, &v.a)),
                b: self.reduce(&natural_add(&u.b, &v.b)),
            }
        }

        fn mul(&self, u: &Endo, v: &Endo) -> Endo {
            // (a + bψ)(c + dψ) = ac − bd·p + (ad + bc + bd·t)ψ
            let bd = bigint::mul(&u.b, &v.b);
            let a = natural_add(
                &bigint::mul(&u.a, &v.a),
                &self.neg(&bigint::mul(&bd, &self.p)),
            );
            let b = natural_add(
                &natural_add(&bigint::mul(&u.a, &v.b), &bigint::mul(&u.b, &v.a)),
                &bigint::mul(&bd, &self.t),
            );
            Endo {
                a: self.reduce(&a),
                b: self.reduce(&b),
            }
        }

        fn scalar(&self, k: &[u64], negative: bool) -> Endo {
            let k = self.reduce(k);
            Endo {
                a: if negative { self.neg(&k) } else { k },
                b: Natural::new(),
            }
        }

        /// φ = (x+1) + x·ψ + x·ψ² − 2x·ψ³, mod m.
        fn phi(&self) -> Endo {
            let psi = Endo {
                a: Natural::new(),
                b: natural(1),
            };
            let psi2 = self.mul(&psi, &psi);
            let psi3 = self.mul(&psi2, &psi);
            let x = self.scalar(&[X], false);
            let terms = [
                self.scalar(&natural(X + 1), false),
                self.mul(&x, &psi),
                self.mul(&x, &psi2),
                self.mul(&self.scalar(&bigint::mul(&[2], &[X]), true), &psi3),
            ];
            terms
                .iter()
                .skip(1)
                .fold(terms[0].clone(), |acc, term| self.add(&acc, term))
        }
    }

    /// The exactness argument's numbers, in exact integers.
    #[test]
    fn the_test_accepts_exactly_g2_by_its_numbers() {
        let (p, r, t, h2) = curve();
        assert_eq!(natural_sub(&natural_add(&p, &[1]), &t), r, "r = p + 1 − t");
        assert_eq!(natural_add(&h2, &r), bigint::mul(&p, &[2]), "h2 = 2p − r");
        assert_eq!(gcd(&r, &h2), natural(1), "gcd(r, h2) = 1");
        assert_eq!(h2[0] & 1, 1, "h2 is odd: no point of order 2");
        let large = h2_large_factor();
        assert_eq!(
            SMALL_FACTORS
                .iter()
                .fold(large.clone(), |acc, f| bigint::mul(&acc, &[*f])),
            h2,
            "h2 = 10069 · 5864401 · 1875725156269 · a 178-bit factor"
        );
        assert_eq!(bigint::bit_length(&large), 178);
        for factor in SMALL_FACTORS {
            assert!(
                (2..)
                    .take_while(|d| d * d <= factor)
                    .all(|d| factor % d != 0),
                "{factor} is prime"
            );
        }
        // φ on G2, where ψ = [p]: x+1 + x·p + x·p² − 2x·p³ ≡ 0 (mod r)
        let on_g2 = Ring {
            m: r.clone(),
            t: t.clone(),
            p: p.clone(),
        };
        let x = natural(X);
        let left = on_g2.reduce(&natural_add(
            &natural_add(&natural(X + 1), &bigint::mul(&x, &p)),
            &bigint::mul(&x, &natural_pow(&p, 2)),
        ));
        let right = on_g2.reduce(&bigint::mul(&bigint::mul(&[2], &x), &natural_pow(&p, 3)));
        assert_eq!(left, right, "φ(p) ≡ 0 (mod r)");
        // φ's norm against h2: N = a² + a·b·t + b²·p (mod h2), coprime to h2
        let on_h = Ring {
            m: h2.clone(),
            t: t.clone(),
            p: p.clone(),
        };
        let phi = on_h.phi();
        let norm = on_h.reduce(&natural_add(
            &natural_add(
                &bigint::mul(&phi.a, &phi.a),
                &bigint::mul(&bigint::mul(&phi.a, &phi.b), &t),
            ),
            &bigint::mul(&bigint::mul(&phi.b, &phi.b), &p),
        ));
        assert_eq!(gcd(&norm, &h2), natural(1), "gcd(N(φ), h2) = 1");
        // No zero denominator for members: the multiples the test meets differ mod r.
        let xp = bigint::mul(&x, &p);
        let xp2 = bigint::mul(&x, &natural_pow(&p, 2));
        let two_xp3 = bigint::mul(&bigint::mul(&[2], &x), &natural_pow(&p, 3));
        let x_plus_one = natural(X + 1);
        let distinct = |u: &[u64], v: &[u64]| {
            let (u, v) = (on_g2.reduce(u), on_g2.reduce(v));
            u != v && on_g2.reduce(&natural_add(&u, &v)) != Natural::new()
        };
        assert!(distinct(&x, &[1]), "[x]Q ≠ ±Q");
        assert!(distinct(&x_plus_one, &xp), "[x+1]Q ≠ ±ψ([x]Q)");
        assert!(distinct(&two_xp3, &xp2), "ψ³([2x]Q) ≠ ±ψ²([x]Q)");
        assert!(!on_g2.reduce(&x).is_empty(), "[x]Q ≠ O");
    }

    /// h2's factors below 2^64, precomputed; a test checks the product.
    const SMALL_FACTORS: [u64; 3] = [10069, 5_864_401, 1_875_725_156_269];

    fn h2_large_factor() -> Natural {
        let (_, _, _, h2) = curve();
        SMALL_FACTORS
            .iter()
            .fold(h2, |acc, factor| bigint::div_rem(&acc, &[*factor]).0)
    }

    /// No point of the twist, in G2 or not, meets a zero denominator: every step's would-be
    /// collision is an endomorphism ε that must kill a point, and none can.
    /// - In [x]Q: T = [k]Q is O only if ord(Q) divides k, and meets ±Q at an addition only if it
    ///   divides k ∓ 1. With k below 2^64 no G2 component qualifies, and gcd(k, h2) = gcd(k ± 1,
    ///   h2) = 1 rules out the rest. The same holds for x, x ± 1 and 2x at the closing steps.
    /// - At the closing sums, [x+1]Q = ±ψ([x]Q) and ψ³([2x]Q) = ±ψ²([x]Q) need
    ///   ε = (x+1) ∓ x·ψ or 2x·ψ³ ∓ x·ψ² to kill Q. On G2 that is ε(p) ≡ 0 (mod r), checked false
    ///   in `the_test_accepts_exactly_g2_by_its_numbers`. On h2's part it needs gcd(N(ε), h2) > 1;
    ///   it is 1 for all four.
    ///
    /// So the zero-denominator returns are defence only: no input reaches them.
    #[test]
    fn no_point_of_the_twist_meets_a_zero_denominator() {
        let (p, _, t, h2) = curve();
        let coprime = |k: u64| gcd(&natural(k), &h2) == natural(1);
        let mut k = 1u64;
        for digit in (0..X_DIGITS - 1).rev() {
            assert!(coprime(k), "T = [{k}]Q is never O");
            k *= 2;
            let sign = ((X_POSITIVE >> digit) & 1) as i64 - ((X_NEGATIVE >> digit) & 1) as i64;
            if sign != 0 {
                assert!(coprime(k - 1) && coprime(k + 1), "[{k}]Q is never ±Q");
                k = k.wrapping_add_signed(sign);
            }
        }
        assert_eq!(k, X);
        assert!(
            coprime(X) && coprime(X - 1) && coprime(X + 1),
            "[x]Q is never O or ±Q"
        );
        assert!(
            gcd(&bigint::mul(&[2], &[X]), &h2) == natural(1),
            "[2x]Q is never O"
        );
        let ring = Ring {
            m: h2.clone(),
            t: t.clone(),
            p: p.clone(),
        };
        let norm = |e: &Endo| {
            ring.reduce(&natural_add(
                &natural_add(
                    &bigint::mul(&e.a, &e.a),
                    &bigint::mul(&bigint::mul(&e.a, &e.b), &t),
                ),
                &bigint::mul(&bigint::mul(&e.b, &e.b), &p),
            ))
        };
        let psi = Endo {
            a: Natural::new(),
            b: natural(1),
        };
        let psi2 = ring.mul(&psi, &psi);
        let psi3 = ring.mul(&psi2, &psi);
        let x = ring.scalar(&[X], false);
        let x_psi = ring.mul(&x, &psi);
        let x_psi2 = ring.mul(&x, &psi2);
        let two_x_psi3 = ring.mul(&ring.scalar(&bigint::mul(&[2], &[X]), false), &psi3);
        let negate = |e: &Endo| Endo {
            a: ring.neg(&e.a),
            b: ring.neg(&e.b),
        };
        let x_plus_one = ring.scalar(&natural(X + 1), false);
        for (name, epsilon) in [
            ("(x+1) − xψ", ring.add(&x_plus_one, &negate(&x_psi))),
            ("(x+1) + xψ", ring.add(&x_plus_one, &x_psi)),
            ("2xψ³ − xψ²", ring.add(&two_x_psi3, &negate(&x_psi2))),
            ("2xψ³ + xψ²", ring.add(&two_x_psi3, &x_psi2)),
        ] {
            assert_eq!(
                gcd(&norm(&epsilon), &h2),
                natural(1),
                "gcd(N({name}), h2) = 1"
            );
        }
    }

    /// On every point of the twist, not only G2: ψ² − [t]·ψ + [p] = 0, and [r·h2] = 0.
    #[test]
    fn psi_satisfies_its_characteristic_polynomial_on_the_twist() {
        let (p, r, t, h2) = curve();
        let mut state = 21;
        for _ in 0..16 {
            let q = random_twist_point(&mut state);
            let psi_q = to_ark(&psi(&from_ark(&q), 1));
            let psi2_q = to_ark(&psi(&from_ark(&q), 2));
            let sum = G2Projective::from(psi2_q) - psi_q.mul_bigint(&t) + q.mul_bigint(&p);
            assert!(sum.into_affine().is_zero(), "ψ² − tψ + p");
            let point = from_ark(&q);
            assert_eq!(psi(&point, 3), psi(&psi(&point, 2), 1), "ψ³ = ψ∘ψ²");
            assert_eq!(psi(&point, 2), psi(&psi(&point, 1), 1), "ψ² = ψ∘ψ");
            assert!(q.mul_bigint(&bigint::mul(&r, &h2)).into_affine().is_zero());
        }
    }

    /// Whether [r]Q = O, by a plain scalar multiplication: the reference.
    fn in_g2_by_order(q: &G2Affine) -> bool {
        q.mul_bigint(Fr::MODULUS).into_affine().is_zero()
    }

    /// The membership test against [r]Q = O, and against arkworks' own test, on random twist
    /// points, nearly none in G2, and on constructed ones: G2 points, points of each prime order
    /// dividing h2 (10069, 5864401, 1875725156269 and the 178-bit factor) and of h2/10069, their
    /// sums with G2 points, and the opposites of all of them. BN254_G2_CASES sets the number of
    /// random points for a long run.
    #[test]
    fn membership_matches_the_order_check() {
        let cases: usize = std::env::var("BN254_G2_CASES")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(64);
        let (_, r, _, h2) = curve();
        // h2 divided by each component's order: R·r·(h2/order) has that order or is O.
        let mut cofactors: Vec<Natural> = SMALL_FACTORS
            .iter()
            .map(|factor| bigint::div_rem(&h2, &[*factor]).0)
            .collect();
        cofactors.push(
            SMALL_FACTORS
                .iter()
                .fold(natural(1), |acc, f| bigint::mul(&acc, &[*f])),
        );
        cofactors.push(natural(10069));
        let mut state = 22;
        let generator = G2Affine::generator();
        let mut points = vec![generator];
        let (mut members, mut low_order) = (0, 0);
        for _ in 0..8 {
            let k = Fr::from_le_bytes_mod_order(&next(&mut state).to_le_bytes());
            let member = (G2Projective::generator() * k).into_affine();
            let random = random_twist_point(&mut state);
            for cofactor in &cofactors {
                let point = random.mul_bigint(&bigint::mul(&r, cofactor)).into_affine();
                assert!(!point.is_zero(), "a point of h2's part");
                points.push(point);
                points.push((member + point).into_affine());
            }
            points.push(member);
        }
        for _ in 0..cases {
            points.push(random_twist_point(&mut state));
        }
        let opposites: Vec<G2Affine> = points.iter().map(|point| -*point).collect();
        points.extend(opposites);
        for point in &points {
            let expected = in_g2_by_order(point);
            assert_eq!(expected, point.is_in_correct_subgroup_assuming_on_curve());
            assert_eq!(in_g2(&from_ark(point)), expected, "{point:?}");
            members += usize::from(expected);
            low_order +=
                usize::from(!expected && point.mul_bigint(&[10069]).into_affine().is_zero());
        }
        assert_eq!(
            members,
            2 * 9,
            "the generator and eight multiples, and their opposites"
        );
        assert!(
            low_order >= 2 * 8,
            "order-10069 points among the non-members"
        );
    }

    #[test]
    fn a_zero_denominator_is_declined() {
        let q = from_ark(&random_twist_point(&mut 23));
        let mut t = q;
        assert!(!add_point(&mut t, &q), "T = Q");
        let mut opposite = q;
        mul(&mut opposite[1], &MINUS_ONE);
        let mut t = q;
        assert!(!add_point(&mut t, &opposite), "T = −Q");
        let mut flat = [q[0], ZERO];
        assert!(!double_point(&mut flat), "2·y = 0");
        assert_eq!(t, q, "a declined step leaves T alone");
    }

    #[test]
    fn a_membership_test_counts_its_operations() {
        let q = from_ark(&G2Affine::generator());
        OPERATIONS.with(|count| count.set(0));
        INVERSES.with(|count| count.set(0));
        assert!(in_g2(&q));
        let (operations, inverses) = (OPERATIONS.with(Cell::get), INVERSES.with(Cell::get));
        // 62 doublings and 23 additions in [x]Q, then two additions, a doubling and an addition.
        assert_eq!(inverses, 62 + 23 + 4);
        assert_eq!(operations, 959, "Fp2 operations");
    }
}
