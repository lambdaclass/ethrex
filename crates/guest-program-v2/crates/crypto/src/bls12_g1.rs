//! BLS12_MAP_FP_TO_G1 (EIP-2537) in place: py_ecc's `clear_cofactor_G1(map_to_curve_G1(u))`,
//! the spec's call, which is RFC 9380's map for BLS12-381 G1:
//! - the simplified SWU map to E″: y² = x³ + Ax + B, 11-isogenous to E, with Z = 11
//!   ([`sswu`]), as [`crate::bls12_twist`]'s over Fp2: x1 = (−B/A)·(1 + 1/(Z²u⁴ + Zu²)), or
//!   B/(Z·A) when that denominator is 0; x = x1 when g(x1) is a square, else x2 = Zu²·x1; y the
//!   root with u's sign (sgn0);
//! - the 11-isogeny to E ([`isogeny`]), the point at infinity where its denominators vanish;
//! - multiplication by h_eff = 1 − x = 0xd201000000010001 ([`times_h_eff`]), complete, on ZisK's
//!   curve operations, since the point need not be in G1.
//!
//! Field arithmetic is arith384_mod's a·b + c mod p, one operation per Horner step. Square roots
//! come from ziskos's hint (`fcall_bls12_381_fp_sqrt`), checked before use: r² = a, or r² = 2a,
//! which proves a is not a square, 2 not being one (p ≡ 3 mod 8). That proof needs a ≠ 0, and
//! g(x) ≠ 0 always: a root would be a point of order 2 on E″, whose order is E's, h1·r, odd. When
//! g(x1) is not a square, √g(x2) = u³·r·√(Z³/2), Z³/2 being a square, so one hint serves both
//! cases; g(B/(Z·A)) is a square, so the exceptional x1 is always taken (both are properties of
//! the constants above). A hint that fails its check halts before any output (`docs/hints.md`).
//!
//! Compiled on the host under `cfg(test)` against models of the ZisK operations.

use crate::bls12_381_tower::{self as tower, P, X_ABS, ZERO as ZERO2};
use crate::bls12_pairing::{G1, curve_add, curve_double, element};
use crate::modexp384::mul_add_mod;

/// An element of Fp, little-endian limbs.
type Fp = [u64; 6];
/// A curve point or, for `None`, the point at infinity.
type Point = Option<G1>;

const ZERO: Fp = [0; 6];
/// Z = 11.
static SSWU_Z1: Fp = [11, 0, 0, 0, 0, 0];

/// The 11-isogenous curve's a.
static SSWU_A1: Fp = [
    0x5CF428082D584C1D,
    0x98936F8DA0E0F97F,
    0xD8E8981AEFD881AC,
    0xB0EA985383EE66A8,
    0x3D693A02C96D4982,
    0x00144698A3B8E943,
];
/// Its b.
static SSWU_B1: Fp = [
    0xD1CC48E98E172BE0,
    0x5A23215A316CEAA5,
    0xA0B9C14FCEF35EF5,
    0x2016C1F0F24F4070,
    0x018B12E8753EEE3B,
    0x12E2908D11688030,
];
/// −B/A.
static MINUS_B_OVER_A1: Fp = [
    0x29D670675E4C9C7C,
    0x51BDFCF95A84188E,
    0x1DF39753AA278BA7,
    0xA928AD9F5BDBFAC2,
    0x66EF2470460C78F6,
    0x0793154FD85631D9,
];
/// B/(Z·A).
static X1_EXCEPTIONAL1: Fp = [
    0xF7D4816AF76D2814,
    0xF79A5D5CBE8E2C4F,
    0x310D5CE1D27D1AAD,
    0x683BCA0C62EFB105,
    0xE772BC7A591EA140,
    0x123939A31626A32D,
];
/// A root of Z³/2, Z = 11.
static ROOT_Z3_OVER_TWO: Fp = [
    0x64E07F28AF888DC9,
    0x7DAAE3CED6FDA44D,
    0x0346F0BABBAF9CCB,
    0xAE695E7F47913FA8,
    0x133C796A8959B3B7,
    0x1713BBC441F16E22,
];
/// ISO1_X_NUM: 12 coefficients, the constant term first.
static ISO1_X_NUM: [u64; 72] = [
    0xAEAC1662734649B7,
    0x5610C2D5F2E62D6E,
    0xF2627B56CDB4E2C8,
    0x6B303E88A2D7005F,
    0xB809101DD9981585,
    0x11A05F2B1E833340,
    0xE834EEF1B3CB83BB,
    0x4838F2A6F318C356,
    0xF565E33C70D1E86B,
    0x7C17E75B2F6A8417,
    0x0588BAB22147A81C,
    0x17294ED3E943AB2F,
    0xE0179F9DAC9EDCB0,
    0x958C3E3D2A09729F,
    0x6878E501EC68E25C,
    0xCE032473295983E5,
    0x1D1048C5D10A9A1B,
    0x0D54005DB97678EC,
    0xC5B388641D9B6861,
    0x5336E25CE3107193,
    0xF1B33289F1B33083,
    0xD7F5E4656A8DBF25,
    0x4E0609D307E55412,
    0x1778E7166FCC6DB7,
    0x51154CE9AC8895D9,
    0x985A286F301E77C4,
    0x086EEB65982FAC18,
    0x99DB995A1257FB3F,
    0x6642B4B3E4118E54,
    0x0E99726A3199F443,
    0xCD13C1C66F652983,
    0xA0870D2DCAE73D19,
    0x9ED3AB9097E68F90,
    0xDB3CB17DD952799B,
    0x01D1201BF7A74AB5,
    0x1630C3250D7313FF,
    0xDDD7F225A139ED84,
    0x8DA25128C1052ECA,
    0x9008E218F9C86B2A,
    0xB11586264F0F8CE1,
    0x6A3726C38AE652BF,
    0x0D6ED6553FE44D29,
    0x9CCB5618E3F0C88E,
    0x39B7C8F8C8F475AF,
    0xA682C62EF0F27533,
    0x356DE5AB275B4DB1,
    0xE8743884D1117E53,
    0x17B81E7701ABDBE2,
    0x6D71986A8497E317,
    0x4FA295F296B74E95,
    0xA2C596C928C5D1DE,
    0xC43B756CE79F5574,
    0x7B90B33563BE990D,
    0x080D3CF1F9A78FC4,
    0x7F241067BE390C9E,
    0xA3190B2EDC032779,
    0x676314BAF4BB1B7F,
    0xDD2ECB803A0C5C99,
    0x2E0C37515D138F22,
    0x169B1F8E1BCFA7C4,
    0xCA67DF3F1605FB7B,
    0xF69B771F8C285DEC,
    0xD50AF36003B14866,
    0xFA7DCCDDE6787F96,
    0x72D8EC09D2565B0D,
    0x10321DA079CE07E2,
    0xA9C8BA2E8BA2D229,
    0xC24B1B80B64D391F,
    0x23C0BF1BC24C6B68,
    0x31D79D7E22C837BC,
    0xBD1E962381EDEE3D,
    0x06E08C248E260E70,
];
/// ISO1_X_DEN: 11 coefficients, the constant term first.
static ISO1_X_DEN: [u64; 66] = [
    0x993CF9FA40D21B1C,
    0xB558D681BE343DF8,
    0x9C9588617FC8AC62,
    0x01D5EF4BA35B48BA,
    0x18B2E62F4BD3FA6F,
    0x08CA8D548CFF19AE,
    0xE5C8276EC82B3BFF,
    0x13DAA8846CB026E9,
    0x0126C2588C48BF57,
    0x7041E8CA0CF0800C,
    0x48B4711298E53636,
    0x12561A5DEB559C43,
    0xFCC239BA5CB83E19,
    0xD6A3D0967C94FEDC,
    0xFCA64E00B11ACEAC,
    0x6F89416F5A718CD1,
    0x8137E629BFF2991F,
    0x0B2962FE57A3225E,
    0x130DE8938DC62CD8,
    0x4976D5243EECF5C4,
    0x54CCA8ABC28D6FD0,
    0x5B08243F16B16551,
    0xC83AAFEF7C40EB54,
    0x03425581A58AE2FE,
    0x539D395B3532A21E,
    0x9BD29BA81F35781D,
    0x8D6B44E833B306DA,
    0xFFDFC759A12062BB,
    0x0A6F1D5F43E7A07D,
    0x13A8E162022914A8,
    0xC02DF9A29F6304A5,
    0x7400D24BC4228F11,
    0x0A43BCEF24B8982F,
    0x395735E9CE9CAD4D,
    0x55390F7F0506C6E9,
    0x0E7355F8E4E667B9,
    0xEC2574496EE84A3A,
    0xEA73B3538F0DE06C,
    0x4E2E073062AEDE9C,
    0x570F5799AF53A189,
    0x0F3E0C63E0596721,
    0x0772CAACF1693619,
    0x11F7D99BBDCC5A5E,
    0x0FA5B9489D11E2D3,
    0x1996E1CDF9822C58,
    0x6E7F63C21BCA68A8,
    0x30B3F5B074CF0199,
    0x14A7AC2A9D64A8B2,
    0x4776EC3A79A1D641,
    0x03826692ABBA4370,
    0x74100DA67F398835,
    0xE07F8D1D7161366B,
    0x5E920B3DAFC7A3CC,
    0x0A10ECF6ADA54F82,
    0x2D6384D168ECDD0A,
    0x93174E4B4B786500,
    0x76DF533978F31C15,
    0xF682B4EE96F7D037,
    0x476D6E3EB3A56680,
    0x095FC13AB9E92AD4,
    0x0000000000000001,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
];
/// ISO1_Y_NUM: 16 coefficients, the constant term first.
static ISO1_Y_NUM: [u64; 96] = [
    0xBE9845719707BB33,
    0xCD0C7AEE9B3BA3C2,
    0x2B52AF6C956543D3,
    0x11AD138E48A86952,
    0x259D1F094980DCFA,
    0x090D97C81BA24EE0,
    0xE097E75A2E41C696,
    0xD6C56711962FA8BF,
    0x0F906343EB67AD34,
    0x1223E96C254F383D,
    0xD51036D776FB4683,
    0x134996A104EE5811,
    0xB8DFE240C72DE1F6,
    0xD26D521628B00523,
    0xC344BE4B91400DA7,
    0x2552E2D658A31CE2,
    0xF4A384C86A3B4994,
    0x00CC786BAA966E66,
    0xA6355C77B0E5F4CB,
    0xDE405ABA9EC61DEC,
    0x09E4A3EC03251CF9,
    0xD42AA7B90EEB791C,
    0x7898751AD8746757,
    0x01F86376E8981C21,
    0x41B6DAECF2E8FEDB,
    0x2EE7F8DC099040A8,
    0x79833FD221351ADC,
    0x195536FBE3CE50B8,
    0x5CAF4FE2A21529C4,
    0x08CC03FDEFE0FF13,
    0x99B23AB13633A5F0,
    0x203F6326C95A8072,
    0x76505C3D3AD5544E,
    0x74A7D0D4AFADB7BD,
    0x2211E11DB8F0A6A0,
    0x16603FCA40634B6A,
    0xC961F8855FE9D6F2,
    0x47A87AC2460F415E,
    0x5231413C4D634F37,
    0xE75BB8CA2BE184CB,
    0xB2C977D027796B3C,
    0x04AB0B9BCFAC1BBC,
    0xA15E4CA31870FB29,
    0x42F64550FEDFE935,
    0xFD038DA6C26C8426,
    0x170A05BFE3BDD81F,
    0xDE9926BD2CA6C674,
    0x0987C8D5333AB86F,
    0x60370E577BDBA587,
    0x69D65201C78607A3,
    0x1E8B6E6A1F20CABE,
    0x8F3ABD16679DC26C,
    0xE88C9E221E4DA1BB,
    0x09FC4018BD96684B,
    0x2BAFAAEBCA731C30,
    0x9B3F7055DD4EBA6F,
    0x06985E7ED1E4D43B,
    0xC42A0CA7915AF6FE,
    0x223ABDE7ADA14A23,
    0x0E1BBA7A1186BDB5,
    0xE813711AD011C132,
    0x31BF3A5CCE3FBAFC,
    0xD1183E416389E610,
    0xCD2FCBCB6CAF493F,
    0x0DFD0B8F1D43FB93,
    0x19713E47937CD1BE,
    0xCE07C8A4D0074D8E,
    0x49D9CDF41B44D606,
    0x2E6BFE7F911F6432,
    0x523559B8AAF0C246,
    0xB918C143FED2EDCC,
    0x18B46A908F36F6DE,
    0x0D4C04F00B971EF8,
    0x06C851C1919211F2,
    0xC02710E807B4633F,
    0x7AA7B12A3426B08E,
    0xD155096004F53F44,
    0x0B182CAC101B9399,
    0x42D9D3F5DB980133,
    0xC6CF90AD1C232A64,
    0x13E6632D3C40659C,
    0x757B3B080D4C1580,
    0x72FC00AE7BE315DC,
    0x0245A394AD1ECA9B,
    0x866B1E715475224B,
    0x6BA1049B6579AFB7,
    0xD9AB0F5D396A7CE4,
    0x5E673D81D7E86568,
    0x02A159F748C4A3FC,
    0x05C129645E44CF11,
    0x04B456BE69C8B604,
    0xB665027EFEC01C77,
    0x57ADD4FA95AF01B2,
    0xCB181D8F84965A39,
    0x4EA50B3B42DF2EB5,
    0x15E6BE4E990F03CE,
];
/// ISO1_Y_DEN: 16 coefficients, the constant term first.
static ISO1_Y_DEN: [u64; 96] = [
    0x01479253B03663C1,
    0x07F3688EF60C206D,
    0xEEC3232B5BE72E7A,
    0x601A6DE578980BE6,
    0x52181140FAD0EAE9,
    0x16112C4C3A9C98B2,
    0x32F6102C2E49A03D,
    0x78A4260763529E35,
    0xA4A10356F453E01F,
    0x85C84FF731C4D59C,
    0x1A0CBD6C43C348B8,
    0x1962D75C2381201E,
    0x1E2538B53DBF67F2,
    0xA6757CD636F96F89,
    0x0C35A5DD279CD2EC,
    0x78C4855551AE7F31,
    0x6FAAAE7D6E8EB157,
    0x058DF3306640DA27,
    0xA8D26D98445F5416,
    0x727364F2C28297AD,
    0x123DA489E726AF41,
    0xD115C5DBDDBCD30E,
    0xF20D23BF89EDB4D1,
    0x16B7D288798E5395,
    0xDA39142311A5001D,
    0xA20B15DC0FD2EDED,
    0x542EDA0FC9DEC916,
    0xC6D19C9F0F69BBB0,
    0xB00CC912F8228DDC,
    0x0BE0E079545F43E4,
    0x02C6477FAAF9B7AC,
    0x49F38DB9DFA9CCE2,
    0xC5ECD87B6F0F5A64,
    0xB70152C65550D881,
    0x9FB266EAAC783182,
    0x08D9E5297186DB2D,
    0x3D1A1399126A775C,
    0xD5FA9C01A58B1FB9,
    0x5DD365BC400A0051,
    0x5EECFDFA8D0CF8EF,
    0xC3BA8734ACE9824B,
    0x166007C08A99DB2F,
    0x60EE415A15812ED9,
    0xB920F5B00801DEE4,
    0xFEB34FD206357132,
    0xE5A4375EFA1F4FD7,
    0x03BCDDFABBA6FF6E,
    0x16A3EF08BE3EA7EA,
    0x6B233D9D55535D4A,
    0x52CFE2F7BB924883,
    0xABC5750C4BF39B48,
    0xF9FB0CE4C6AF5920,
    0x1A1BE54FD1D74CC4,
    0x1866C8ED336C6123,
    0x346EF48BB8913F55,
    0xC7385EA3D529B35E,
    0x5308592E7EA7D4FB,
    0x3216F763E13D87BB,
    0xEA820597D94A8490,
    0x167A55CDA70A6E1C,
    0x00F8B49CBA8F6AA8,
    0x71A5C29F4F830604,
    0x0E591B36E636A5C8,
    0x9C6DD039BB61A629,
    0x48F010A01AD2911D,
    0x04D2F259EEA405BD,
    0x9684B529E2561092,
    0x16F968986F7EBBEA,
    0x8C0F9A88CEA79135,
    0x7F94FF8AEFCE42D2,
    0xF5852C1E48C50C47,
    0x0ACCBB67481D033F,
    0x1E99B138573345CC,
    0x93000763E3B90AC1,
    0x7D5CEEF9A00D9B86,
    0x543346D98ADF0226,
    0xC3613144B45F1496,
    0x0AD6B9514C767FE3,
    0xD1FADC1326ED06F7,
    0x420517BD8714CC80,
    0xCB748DF27942480E,
    0xBF565B94E72927C1,
    0x628BDD0D53CD76F2,
    0x02660400EB2E4F3B,
    0x4415473A1D634B8F,
    0x5CA2F570F1349780,
    0x324EFCD6356CAA20,
    0x71C40F65E273B853,
    0x6B24255E0D7819C1,
    0x0E0FA1D816DDC03E,
    0x0000000000000001,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
];

/// The G1 point an encoded field element maps to, or `None` when it is p or more.
///
/// Out of line: inlined into `evm::precompiles::run`, it would reshape that function's frame and
/// dispatch for every precompile.
#[inline(never)]
pub(crate) fn map_fp_to_g1(encoded: &[u8; 64]) -> Option<[u8; 128]> {
    let u = element(encoded)?;
    let (x, y) = sswu(&u);
    Some(encode(&times_h_eff(&isogeny(&x, &y))))
}

/// a·b + c mod p, canonical.
fn fma(a: &Fp, b: &Fp, c: &Fp) -> Fp {
    mul_add_mod(a, b, c, &P)
}

fn mul(a: &Fp, b: &Fp) -> Fp {
    fma(a, b, &ZERO)
}

/// p − a for a canonical a ≠ 0.
fn negated(a: &Fp) -> Fp {
    let mut out = P;
    let mut borrow = false;
    for (limb, subtrahend) in out.iter_mut().zip(a) {
        let (difference, first) = limb.overflowing_sub(*subtrahend);
        let (difference, second) = difference.overflowing_sub(u64::from(borrow));
        *limb = difference;
        borrow = first || second;
    }
    out
}

/// a⁻¹ for a ≠ 0, from the tower's checked Fp2 inverse of (a, 0), whose imaginary part the check
/// forces to 0.
fn inverse(a: &Fp) -> Fp {
    let mut wide = ZERO2;
    wide[..6].copy_from_slice(a);
    let wide = tower::inverse(&wide);
    let mut out = ZERO;
    out.copy_from_slice(&wide[..6]);
    out
}

/// RFC 9380's simplified SWU map of u to E″, as the module documentation describes.
fn sswu(u: &Fp) -> (Fp, Fp) {
    let u2 = mul(u, u);
    let z_u2 = mul(&u2, &SSWU_Z1);
    let denominator = fma(&z_u2, &z_u2, &z_u2);
    let x1 = if denominator == ZERO {
        X1_EXCEPTIONAL1
    } else {
        fma(&inverse(&denominator), &MINUS_B_OVER_A1, &MINUS_B_OVER_A1)
    };
    let gx1 = fma(&fma(&x1, &x1, &SSWU_A1), &x1, &SSWU_B1);
    let (x, mut y) = match square_root(&gx1) {
        Ok(root) => (x1, root),
        Err(root) => (
            mul(&z_u2, &x1),
            mul(&mul(&mul(&root, &ROOT_Z3_OVER_TWO), &u2), u),
        ),
    };
    if u[0] & 1 != y[0] & 1 {
        y = negated(&y);
    }
    (x, y)
}

/// The 11-isogeny from E″ to E: (x_num/x_den, y·y_num/y_den), RFC 9380 appendix E.2, with one
/// inverse; the point at infinity where a denominator vanishes.
fn isogeny(x: &Fp, y: &Fp) -> Point {
    let x_num = horner(&ISO1_X_NUM, x);
    let x_den = horner(&ISO1_X_DEN, x);
    let y_num = horner(&ISO1_Y_NUM, x);
    let y_den = horner(&ISO1_Y_DEN, x);
    let denominators = mul(&x_den, &y_den);
    if denominators == ZERO {
        return None;
    }
    let scale = inverse(&denominators);
    let mut point = [0; 12];
    point[..6].copy_from_slice(&mul(&mul(&x_num, &y_den), &scale));
    point[6..].copy_from_slice(&mul(&mul(&mul(y, &y_num), &x_den), &scale));
    Some(point)
}

/// Σ k_i·x^i for coefficients stored constant term first, one a·b + c per step.
fn horner(coefficients: &[u64], x: &Fp) -> Fp {
    let mut terms = coefficients.as_chunks::<6>().0.iter().rev();
    let mut out = terms.next().copied().unwrap_or(ZERO);
    for term in terms {
        out = fma(&out, x, term);
    }
    out
}

/// a + b, complete: ZisK's curve addition for different x, its doubling for a = b, the point at
/// infinity for a = −b.
fn sum(a: Point, b: &Point) -> Point {
    let (Some(mut t), Some(p)) = (a, *b) else {
        return a.or(*b);
    };
    if t[..6] != p[..6] {
        curve_add(&mut t, &p);
        return Some(t);
    }
    if t[6..] != p[6..] {
        return None;
    }
    curve_double(&mut t);
    Some(t)
}

/// [h_eff]p = [|x| + 1]p, complete: doubling never meets the point at infinity, E(Fp) having no
/// point of order 2, but an addition may.
fn times_h_eff(p: &Point) -> Point {
    let mut t = *p;
    for bit in (0..u64::BITS - 1).rev() {
        if let Some(point) = &mut t {
            curve_double(point);
        }
        if (X_ABS >> bit) & 1 == 1 {
            t = sum(t, p);
        }
    }
    sum(t, p)
}

/// The 128-byte encoding of a canonical point, all zero for the point at infinity.
fn encode(point: &Point) -> [u8; 128] {
    let mut out = [0u8; 128];
    if let Some(point) = point {
        for (bytes, limbs) in out
            .as_chunks_mut::<64>()
            .0
            .iter_mut()
            .zip(point.as_chunks::<6>().0)
        {
            for (chunk, limb) in bytes[16..]
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip(limbs.iter().rev())
            {
                *chunk = limb.to_be_bytes();
            }
        }
    }
    out
}

/// √a from ziskos's hint, checked before use: `Ok(r)` with r² = a, or `Err(r)` with r² = 2a,
/// proof that a nonzero a is not a square. The root must be canonical, its sign being read.
fn square_root(a: &Fp) -> Result<Fp, Fp> {
    let mut hint = [0u64; 7];
    // SAFETY: 6 readable limbs and 7 writable ones.
    unsafe { syscall::guest_zisk_bls12_381_fp_sqrt(a.as_ptr(), hint.as_mut_ptr()) };
    let mut root = ZERO;
    root.copy_from_slice(&hint[1..]);
    let canonical = root
        .iter()
        .zip(P)
        .rev()
        .find(|(limb, modulus)| **limb != *modulus)
        .is_some_and(|(limb, modulus)| *limb < modulus);
    if !canonical {
        halt();
    }
    let squared = mul(&root, &root);
    match hint[0] {
        1 if squared == *a => Ok(root),
        0 if squared == fma(a, &[2, 0, 0, 0, 0, 0], &ZERO) => Err(root),
        _ => halt(),
    }
}

/// The deliberate halt of a failed hint check, before any output; no honest prover reaches it.
#[cold]
fn halt() -> ! {
    panic!("BLS12-381's square root hint failed its check");
}

/// `bin/zisk`'s wrapper of ziskos's square root hint, declared only for the ZisK target.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod syscall {
    unsafe extern "C" {
        /// ziskos's `fcall_bls12_381_fp_sqrt` of the 6 limbs at `a` into 7 at `out`: 1 and √a,
        /// or 0 and √(2a), unchecked.
        pub fn guest_zisk_bls12_381_fp_sqrt(a: *const u64, out: *mut u64);
    }
}

/// The hint through blst, honest unless `LIE` says otherwise.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
pub(crate) mod syscall {
    use core::cell::Cell;

    use blst::{blst_fp, blst_fp_add, blst_fp_sqrt};

    use crate::bls12_381_tower::syscall::{fp, fp_limbs};

    /// How the hint lies: a wrong root, or the wrong flag.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum Lie {
        Root,
        Flag,
    }

    thread_local! {
        pub(crate) static LIE: Cell<Option<Lie>> = const { Cell::new(None) };
    }

    pub(super) unsafe fn guest_zisk_bls12_381_fp_sqrt(a: *const u64, out: *mut u64) {
        // SAFETY: the caller passes 6 readable limbs and 7 writable ones.
        let (a, out) = unsafe { (*a.cast::<[u64; 6]>(), &mut *out.cast::<[u64; 7]>()) };
        let mut root = blst_fp::default();
        // SAFETY: live elements.
        let mut square = unsafe { blst_fp_sqrt(&mut root, &fp(a)) };
        if !square {
            let mut doubled = blst_fp::default();
            // SAFETY: live elements.
            unsafe {
                blst_fp_add(&mut doubled, &fp(a), &fp(a));
                assert!(blst_fp_sqrt(&mut root, &doubled), "2a is a square");
            }
        }
        let mut root = fp_limbs(&root);
        match LIE.with(Cell::get) {
            Some(Lie::Root) => root[0] ^= 1,
            Some(Lie::Flag) => square = !square,
            None => {}
        }
        out[0] = u64::from(square);
        out[1..].copy_from_slice(&root);
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use blst::{
        BLST_ERROR, blst_fp, blst_fp_cneg, blst_fp_inverse, blst_fp_sqrt, blst_p1, blst_p1_affine,
        blst_p1_affine_is_inf, blst_p1_from_affine, blst_p1_mult, blst_p1_to_affine,
        blst_p1_uncompress,
    };

    use super::syscall::{LIE, Lie};
    use super::*;
    use crate::bls12_381_tower::syscall::{fp, fp_limbs};
    use crate::bls12_381_tower::tests::next;
    use crate::host::bigint;
    use crate::{Crypto, HostCrypto};

    fn element_bytes(limbs: &Fp) -> [u8; 64] {
        let mut out = [0u8; 64];
        for (chunk, limb) in out[16..]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(limbs.iter().rev())
        {
            *chunk = limb.to_be_bytes();
        }
        out
    }

    fn both(u: &[u8; 64]) -> Option<[u8; 128]> {
        let expected = HostCrypto.bls12_map_fp_to_g1(u);
        assert_eq!(map_fp_to_g1(u), expected);
        expected
    }

    /// Random u and the edges: the three roots of the exceptional denominator Z²u⁴ + Zu², 0 and
    /// ±√(−1/Z) (−1/11 is a square in Fp), ±1, and elements at p and with a padding byte.
    /// BLS12_MAP_CASES sets the count of random u for a long run.
    #[test]
    fn the_map_matches_blst() {
        let cases: usize = std::env::var("BLS12_MAP_CASES")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(16);
        let mut minus_inverse_z = blst_fp::default();
        let mut root = blst_fp::default();
        // SAFETY: live elements.
        unsafe {
            blst_fp_inverse(&mut minus_inverse_z, &fp(SSWU_Z1));
            let inverse = minus_inverse_z;
            blst_fp_cneg(&mut minus_inverse_z, &inverse, true);
            assert!(
                blst_fp_sqrt(&mut root, &minus_inverse_z),
                "−1/Z is a square"
            );
        }
        let root = fp_limbs(&root);
        let mut state = 61;
        let mut inputs = vec![
            ZERO,
            root,
            negated(&root),
            [1, 0, 0, 0, 0, 0],
            negated(&[1, 0, 0, 0, 0, 0]),
        ];
        for _ in 0..cases {
            let mut u = [0u64; 6];
            for limb in &mut u {
                *limb = next(&mut state);
            }
            u[5] &= (1 << 60) - 1;
            inputs.push(u);
        }
        for u in &inputs {
            assert!(both(&element_bytes(u)).is_some(), "{u:?}");
        }
        assert_eq!(both(&element_bytes(&P)), None);
        let mut padded = element_bytes(&[1, 0, 0, 0, 0, 0]);
        padded[15] = 1;
        assert_eq!(both(&padded), None);
    }

    fn mul_by(p: &blst_p1_affine, k: &[u64]) -> blst_p1_affine {
        let bytes: Vec<u8> = k.iter().flat_map(|limb| limb.to_le_bytes()).collect();
        let mut projective = blst_p1::default();
        let mut product = blst_p1::default();
        let mut out = blst_p1_affine::default();
        // SAFETY: live points and the scalar's bytes.
        unsafe {
            blst_p1_from_affine(&mut projective, p);
            blst_p1_mult(&mut product, &projective, bytes.as_ptr(), bytes.len() * 8);
            blst_p1_to_affine(&mut out, &product);
        }
        out
    }

    fn point_of(p: &blst_p1_affine) -> Point {
        // SAFETY: a live point.
        if unsafe { blst_p1_affine_is_inf(p) } {
            return None;
        }
        let mut out = [0u64; 12];
        out[..6].copy_from_slice(&fp_limbs(&p.x));
        out[6..].copy_from_slice(&fp_limbs(&p.y));
        Some(out)
    }

    /// Curve points from x = start + 1, start + 2, …, skipping x with no point: nearly all
    /// outside G1.
    fn curve_points(count: usize, mut x: u64) -> Vec<blst_p1_affine> {
        let mut points = Vec::new();
        while points.len() < count {
            x += 1;
            let mut bytes = [0u8; 48];
            bytes[0] = 0x80;
            bytes[40..].copy_from_slice(&x.to_be_bytes());
            let mut point = blst_p1_affine::default();
            // SAFETY: 48 readable bytes and a writable point.
            if unsafe { blst_p1_uncompress(&mut point, bytes.as_ptr()) } == BLST_ERROR::BLST_SUCCESS
            {
                points.push(point);
            }
        }
        points
    }

    /// times_h_eff is the multiplication by h_eff on curve points, among them points of order 3
    /// and 11, whose chains meet the point at infinity and equal points on the way.
    #[test]
    fn times_h_eff_multiplies_by_h_eff() {
        let h_eff = [0xD201_0000_0001_0001];
        let r = bigint::from_be_bytes(
            &primitives::hex::decode(
                "73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001",
            )
            .expect("hex"),
        );
        let (h1, _) = bigint::div_rem(&bigint::mul(&[X_ABS + 1], &[X_ABS + 1]), &[3]);
        let order = bigint::mul(&h1, &r);
        let mut points = curve_points(8, 100);
        for prime in [3u64, 11] {
            let mut cofactor = order.clone();
            loop {
                let (quotient, remainder) = bigint::div_rem(&cofactor, &[prime]);
                if remainder.iter().any(|limb| *limb != 0) {
                    break;
                }
                cofactor = quotient;
            }
            for point in curve_points(4, 7000) {
                let mut small = mul_by(&point, &cofactor);
                if point_of(&small).is_none() {
                    continue;
                }
                while point_of(&mul_by(&small, &[prime])).is_some() {
                    small = mul_by(&small, &[prime]);
                }
                points.push(small);
            }
        }
        for point in &points {
            assert_eq!(
                times_h_eff(&point_of(point)),
                point_of(&mul_by(point, &h_eff))
            );
        }
        assert_eq!(times_h_eff(&None), None);
    }

    /// A wrong root and a wrong flag each halt before any output.
    #[test]
    fn a_lying_root_hint_halts() {
        let u = element_bytes(&[5, 0, 0, 0, 0, 0]);
        let honest = map_fp_to_g1(&u);
        for lie in [Lie::Root, Lie::Flag] {
            LIE.with(|cell| cell.set(Some(lie)));
            let outcome = catch_unwind(AssertUnwindSafe(|| map_fp_to_g1(&u)));
            LIE.with(|cell| cell.set(None));
            assert!(outcome.is_err(), "{lie:?} halts");
        }
        assert_eq!(map_fp_to_g1(&u), honest);
    }
}
