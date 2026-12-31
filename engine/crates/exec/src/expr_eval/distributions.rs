//! Regularized incomplete beta, its inverse, and Student's t distribution.
use kaveon_core::{KaveonError, Result};

// Lanczos approximation for the Student density. With g = 607/128,
// solve C0 + sum(Cj/(k+j)) = k! exp(t)/(sqrt(2πt) t^k) for k=0..14,
// t=k+g+1/2. Coefficients computed with 80-digit decimal arithmetic.
fn log_gamma(x: f64) -> f64 {
    if x <= 8. {
        if x < 0.5 {
            return -log_one_plus(reciprocal_delta(x)) - x.ln();
        }
        if x <= 2.5 {
            return -log_one_plus(reciprocal_delta(x - 1.));
        }
        let mut y = x;
        let mut p = 1.;
        for _ in 0..6 {
            if y <= 2.5 {
                break;
            }
            y -= 1.;
            p *= y;
        }
        return -log_one_plus(reciprocal_delta(y - 1.)) + p.ln();
    }
    const SERIES: [f64; 15] = [
        0.9999999999999971,
        57.15623566586292,
        -59.59796035547549,
        14.136097974741746,
        -0.4919138160976202,
        3.399464998481189e-05,
        4.652362892704858e-05,
        -9.837447530487956e-05,
        0.0001580887032249125,
        -0.00021026444172410488,
        0.00021743961811521265,
        -0.0001643181065367639,
        8.441822398385275e-05,
        -2.6190838401581408e-05,
        3.6899182659531625e-06,
    ];
    let mut sum = 0.;
    for j in (1..SERIES.len()).rev() {
        sum += SERIES[j] / (x + j as f64);
    }
    let t = x + 607. / 128. + 0.5;
    (x + 0.5) * t.ln() - t + 0.9189385332046727 + ((sum + SERIES[0]) / x).ln()
}

// Remainder after the leading terms of Stirling's series, used only for x >= 10.
fn correction(x: f64) -> f64 {
    let z = 1. / (x * x);
    (1. / 12.
        + z * (-1. / 360.
            + z * (1. / 1260.
                + z * (-1. / 1680. + z * (1. / 1188. + z * (-691. / 360360. + z / 156.))))))
        / x
}

// Reduce t to n ln(2) + x, |x| <= ln(2)/2. Keep the low part
// of x for the final sum to avoid rounding errors near powers of two.
fn distribution_exp(t: f64) -> f64 {
    use std::f64::consts::{LN_2, LOG2_E};
    if !(-708.0..=709.0).contains(&t) {
        return t.exp();
    }
    let n = (t * LOG2_E).round();
    let x = (-n).mul_add(LN_2, t);
    let dx = -n * 2.319_046_813_846_299_6e-17;
    // exp(x) = 1 + x + x^2/2! + ... ; the neglected terms
    // beyond degree 15 are below 3e-21.
    let mut y = 1.;
    let mut tail = 0.;
    for k in (6..=15).rev() {
        y = x.mul_add(y / f64::from(k), 1.);
    }
    // Compensate rounding errors only in the leading terms.
    for k in (1..=5).rev() {
        let k = f64::from(k);
        let z = y * x;
        let term = z / k;
        let err = (y.mul_add(x, -z) + (-term).mul_add(k, z) + x * tail) / k;
        y = 1. + term;
        tail = term - (y - 1.) + err;
    }
    libm::scalbn(y + (tail + dx * y), n as i32)
}

// Both shapes are in [1, 2]. Subtract one before adding so the small
// offsets survive rounding, then unwind Gamma(z+1) = z Gamma(z).
fn log_gamma_sum(x: f64, y: f64) -> f64 {
    let u = (x - 1.) + (y - 1.);
    if u <= 0.5 {
        -log_one_plus(reciprocal_delta(1. + u))
    } else if u <= 1.5 {
        -log_one_plus(reciprocal_delta(u)) + log_one_plus(u)
    } else {
        -log_one_plus(reciprocal_delta(u - 1.)) + (u * (1. + u)).ln()
    }
}

// Taylor series of 1/Gamma(1+u) - 1, evaluated only on [-1/2,1/2].
// c[0]=1, n*c[n]=EulerGamma*c[n-1]+sum((-1)^(k+1)*zeta(k)*c[n-k],k=2..n).
fn reciprocal_delta(x: f64) -> f64 {
    const COEFF: [f64; 24] = [
        0.5772156649015329,
        -0.6558780715202539,
        -0.04200263503409524,
        0.16653861138229148,
        -0.04219773455554433,
        -0.009621971527876973,
        0.0072189432466631,
        -0.0011651675918590652,
        -0.00021524167411495098,
        0.0001280502823881162,
        -2.013485478078824e-05,
        -1.2504934821426706e-06,
        1.133027231981696e-06,
        -2.056338416977607e-07,
        6.116095104481416e-09,
        5.002007644469223e-09,
        -1.18127457048702e-09,
        1.0434267116911005e-10,
        7.782263439905071e-12,
        -3.696805618642206e-12,
        5.100370287454476e-13,
        -2.0583260535665066e-14,
        -5.348122539423018e-15,
        1.2267786282382608e-15,
    ];
    let u = if x > 0.5 { x - 1. } else { x };
    let p = COEFF.iter().rev().fold(0.0, |p, c| p * u + c);
    if x > 0.5 { (p - 1.) * u / x } else { p * u }
}

fn small_gamma(mut x: f64) -> f64 {
    let mut product = 1.;
    // The largest input is below 11, so at most ten factors are needed.
    for _ in 0..10 {
        if x <= 2.5 {
            break;
        }
        x -= 1.;
        product *= x;
    }
    if x < 1. {
        product / (x * (1. + reciprocal_delta(x)))
    } else {
        product / (1. + reciprocal_delta(x - 1.))
    }
}

// Compute log(1+x) without losing the residual of 1+x. Range reduction
// keeps |z| below 0.172 for the odd series 2*atanh(z).
fn log_one_plus(x: f64) -> f64 {
    let sum = 1. + x;
    if !(0.25..=2.).contains(&sum) || x.abs() < 1e-8 {
        return x.ln_1p();
    }
    let rem = (1. - sum) + x;
    let (scale, exp) = if sum < std::f64::consts::FRAC_1_SQRT_2 {
        if sum < 0.5 * std::f64::consts::FRAC_1_SQRT_2 {
            (4., -2.)
        } else {
            (2., -1.)
        }
    } else if sum > std::f64::consts::SQRT_2 {
        (0.5, 1.)
    } else {
        (1., 0.)
    };
    let m = sum * scale;
    let num = m - 1.;
    let den = m + 1.;
    let z = num / den;
    let dz = ((-z).mul_add(den, num) - z * ((1. - den) + m)) / den;
    let zz = z * z;
    let mut poly = 1. / 25.;
    for i in (1..12).rev() {
        poly = 1. / (2 * i + 1) as f64 + zz * poly;
    }
    let base = exp * std::f64::consts::LN_2;
    let hi = base + 2. * z;
    let lo =
        ((base - hi) + 2. * z) + exp * 2.3190468138462996e-17 + rem / sum + 2. * dz / (1. - zz);
    hi + (lo + 2. * z * zz * poly)
}

// Apply B(x+1,y) = x/(x+y) B(x,y) before taking logarithms.
// For large shapes, subtract Stirling corrections instead of large log-gammas.
fn log_beta(a: f64, b: f64) -> f64 {
    let (a, b) = (a.min(b), a.max(b));
    if a < 10. {
        if a < 1. && b < 10. {
            let beta = small_gamma(a) * small_gamma(b) / small_gamma(a + b);
            return if beta.is_finite() {
                beta.ln()
            } else {
                libm::lgamma(a) + libm::lgamma(b) - libm::lgamma(a + b)
            };
        }
        let (mut x, mut y) = (a, b);
        let mut px = 1.;
        while x > 2. {
            x -= 1.;
            let t = x / b;
            px *= t / (1. + t);
        }
        if b >= 10. {
            if px < f64::MIN_POSITIVE {
                x = a;
                px = 1.;
            }
            let w = correction(b) - correction(b + x);
            let u = (b + (x - 0.5)) * log_one_plus(x / b);
            let v = x * (b.ln() - 1.);
            let ratio = (w - u.min(v)) - u.max(v);
            return (px.ln() + log_gamma(x)) + ratio;
        }
        let mut py = 1.;
        while y > 2. {
            y -= 1.;
            py *= y / (x + y);
        }
        return px.ln() + py.ln() + (log_gamma(x) + (log_gamma(y) - log_gamma_sum(x, y)));
    }
    let h = a / b;
    let r = correction(b) - correction(a + b);
    let base = 0.9189385332046727 - 0.5 * f64::ln(b) + (correction(a) + r);
    let x = (a - 0.5) * f64::ln(h / (1. + h));
    let y = -b * log_one_plus(h);
    (base + x.max(y)) + x.min(y)
}

fn fraction(a: f64, b: f64, x: f64) -> Result<f64> {
    // Modified Lentz iteration on the incomplete beta continued fraction.
    let nonzero = |v: f64| if v.abs() < 1e-50 { 1e-50 } else { v };
    let (mut c, mut d, mut value) = (1., 0., 1.);
    for i in 1..=16_384 {
        let m = f64::from(i / 2);
        let k = a + 2. * m;
        let coeff = if i % 2 == 0 {
            m * (b - m) * x / ((k - 1.) * k)
        } else {
            -(a + m) * (a + b + m) * x / (k * (k + 1.))
        };
        d = 1. / nonzero(1. + coeff * d);
        c = nonzero(1. + coeff / c);
        let ratio = c * d;
        value *= ratio;
        if !value.is_finite() {
            break;
        }
        if (ratio - 1.).abs() < 1e-14 {
            return Ok(value);
        }
    }
    Err(KaveonError::Execution(format!(
        "Incomplete beta continued fraction failed to converge for {x}"
    )))
}

fn beta_cdf(a: f64, b: f64, x: f64) -> Result<f64> {
    if x == 0. || x == 1. {
        return Ok(x);
    }
    regularized_beta(a, b, x, log_beta(a, b))
}

fn regularized_beta(a: f64, b: f64, x: f64, normalizer: f64) -> Result<f64> {
    // Evaluate the smaller tail directly to avoid slow convergence near 1.
    let flip = x > (a + 1.) / (a + b + 2.) && 1. - x <= (b + 1.) / (a + b + 2.);
    let (a, b, x) = if flip { (b, a, 1. - x) } else { (a, b, x) };
    let front = distribution_exp(a * f64::ln(x) + b * log_one_plus(-x) - f64::ln(a) - normalizer);
    let tail = front / fraction(a, b, x)?;
    if !tail.is_finite() {
        return Err(KaveonError::Execution(
            "Non-finite incomplete beta result".into(),
        ));
    }
    Ok((if flip { 1. - tail } else { tail }).clamp(0., 1.))
}

fn quantile(a: f64, b: f64, p: f64) -> Result<f64> {
    if p == 0. || p == 1. {
        return Ok(p);
    }
    // Brent's bracketed root finder. Start at the midpoint and retain the
    // half containing the root. The stopping tolerances matter at the tails.
    let normalizer = log_beta(a, b);
    let mid = regularized_beta(a, b, 0.5, normalizer)? - p;
    if mid.abs() <= 1e-15 {
        return Ok(0.5);
    }
    let (mut left, mut fl, mut right, mut fr) = if mid > 0. {
        (0., -p, 0.5, mid)
    } else {
        (0.5, mid, 1., 1. - p)
    };
    let (mut other, mut fo) = (left, fl);
    let mut step: f64 = right - left;
    let mut previous = step;
    for _ in 0..128 {
        if fo.abs() < fr.abs() {
            (left, right, other) = (right, other, right);
            (fl, fr, fo) = (fr, fo, fr);
        }
        let tol = 1e-9 + 2e-14 * right.abs();
        let half = (other - right) * 0.5;
        if half.abs() <= tol || fr == 0. {
            return Ok(right);
        }
        let mut next = half;
        let mut history = half;
        if previous.abs() >= tol && fl.abs() > fr.abs() {
            let s = fr / fl;
            let (mut num, mut den) = if left == other {
                (2. * half * s, 1. - s)
            } else {
                let q = fl / fo;
                let r = fr / fo;
                (
                    s * (2. * half * q * (q - r) - (right - left) * (r - 1.)),
                    (q - 1.) * (r - 1.) * (s - 1.),
                )
            };
            if num > 0. {
                den = -den;
            } else {
                num = -num;
            }
            // Accept interpolation only when it improves on bisection.
            if num < 1.5 * half * den - (tol * den).abs() * 0.5
                && num < (previous * den * 0.5).abs()
            {
                next = num / den;
                history = step;
            }
        }
        (previous, step) = (history, next);
        (left, fl) = (right, fr);
        right += if step.abs() > tol {
            step
        } else {
            tol.copysign(half)
        };
        fr = regularized_beta(a, b, right, normalizer)? - p;
        if fr.is_sign_positive() == fo.is_sign_positive() {
            (other, fo) = (left, fl);
            step = right - left;
            previous = step;
        }
    }
    Err(KaveonError::Execution(
        "Inverse beta CDF failed to converge".into(),
    ))
}

pub(super) fn evaluate(name: &str, a: f64, b: f64, c: f64) -> Result<f64> {
    let invalid = |s: &str| KaveonError::InvalidFunctionArgument(s.into());
    match name {
        "BETA_CDF" | "INVERSE_BETA_CDF" => {
            if !(0.0..=1.0).contains(&c) {
                return Err(invalid(if name == "BETA_CDF" {
                    "value must be 0 <= v <= 1"
                } else {
                    "p must be 0 <= p <= 1"
                }));
            }
            if !(a > 0. && b > 0.) {
                return Err(invalid("a, b must be > 0"));
            }
            if !(a + b).is_finite() {
                return Err(invalid("beta shape parameters must have a finite sum"));
            }
            if name == "BETA_CDF" {
                beta_cdf(a, b, c)
            } else {
                quantile(a, b, c)
            }
        }
        "T_CDF" | "T_PDF" => {
            let (x, df) = (a, b);
            if df < 1. {
                return Err(invalid(
                    "degrees of freedom must be greater than or equal to 1",
                ));
            }
            if name == "T_CDF" && x == 0. {
                return Ok(0.5);
            }
            if !df.is_finite() || x.is_nan() {
                return Ok(f64::NAN);
            }
            if name == "T_CDF" {
                let tail = 0.5 * beta_cdf(df / 2., 0.5, df / (df + x * x))?;
                Ok(if x < 0. { tail } else { 1. - tail })
            } else {
                let half = (df + 1.) / 2.;
                let factor = log_gamma(half)
                    - 0.5 * (f64::ln(std::f64::consts::PI) + f64::ln(df))
                    - log_gamma(df / 2.);
                // Preserve the rounded density base. Near one the log is
                // small and its low bits are amplified by the degrees of freedom.
                let base = 1. + x * x / df;
                let log_base = if base <= std::f64::consts::SQRT_2 {
                    log_one_plus(base - 1.)
                } else {
                    base.ln()
                };
                Ok(distribution_exp(factor - half * log_base))
            }
        }
        _ => Err(KaveonError::FunctionNotFound(name.into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beta_and_quantiles_match_reference_values() {
        for (a, b, x, cdf, inverse) in [
            (2., 3., 0.25, 0.26171875000000017, 0.24302208375589157),
            (2.5, 3.5, 0.4, 0.4869041915261172, 0.35481713220135724),
            (20., 30., 0.45, 0.7671113932134317, 0.38993471736415547),
            (0.5, 0.5, 0.25, 0.3333333333333332, 0.1464466094718062),
        ] {
            assert!((evaluate("BETA_CDF", a, b, x).unwrap() - cdf).abs() < 1e-14);
            let quantile = evaluate("INVERSE_BETA_CDF", a, b, x).unwrap();
            assert!((quantile - inverse).abs() < 1e-9);
            assert!((beta_cdf(a, b, quantile).unwrap() - x).abs() < 1e-8);
        }
    }

    #[test]
    fn distribution_rounding_regression() {
        for (a, b, p, cdf, q) in [
            (
                32.4,
                20.8,
                0.2088,
                1.3145149783534194e-10,
                0.5552030744502484,
            ),
            (10.0, 2.6, 0.5945, 0.05406851916055768, 0.8352791304775311),
            (0.6, 6.4, 0.246, 0.9202184291726695, 0.013502116763276584),
            (38.6, 49.4, 0.7026, 0.9999998567466551, 0.4664919667122474),
            (5.4, 9.0, 0.9457, 0.9999999963904312, 0.5829798011841305),
        ] {
            assert_eq!(beta_cdf(a, b, p).unwrap(), cdf);
            assert_eq!(quantile(a, b, p).unwrap(), q);
        }
    }

    #[test]
    fn student_density_large_degrees_of_freedom() {
        assert_eq!(
            evaluate("T_PDF", -2.48, 102.4, 0.).unwrap(),
            0.019507998659399443
        );
    }

    #[test]
    fn beta_bounds_and_invalid_parameters() {
        for name in ["BETA_CDF", "INVERSE_BETA_CDF"] {
            for x in [0., 1.] {
                assert_eq!(evaluate(name, 2., 3., x).unwrap(), x);
            }
            for x in [f64::NAN, f64::INFINITY, -0.1, 1.01] {
                assert!(matches!(
                    evaluate(name, 2., 3., x),
                    Err(KaveonError::InvalidFunctionArgument(_))
                ));
            }
            for shape in [0., -1., f64::NAN, f64::INFINITY] {
                assert!(evaluate(name, shape, 1., 0.5).is_err());
                assert!(evaluate(name, 1., shape, 0.5).is_err());
            }
            assert!(evaluate(name, f64::MAX, f64::MAX, 0.5).is_err());
        }
    }

    #[test]
    fn student_t_tails_density_and_domain() {
        for name in ["T_CDF", "T_PDF"] {
            assert!(evaluate(name, 1., 0.999, 0.).is_err());
            assert!(evaluate(name, 1., f64::NAN, 0.).unwrap().is_nan());
            assert!(evaluate(name, f64::NAN, 3., 0.).unwrap().is_nan());
            assert_eq!(evaluate(name, f64::NEG_INFINITY, 3., 0.).unwrap(), 0.);
        }
        assert_eq!(evaluate("T_CDF", f64::INFINITY, 3., 0.).unwrap(), 1.);
        assert_eq!(evaluate("T_CDF", 0., 3., 0.).unwrap(), 0.5);
        assert!((evaluate("T_CDF", -1., 1., 0.).unwrap() - 0.25).abs() < 1e-15);
        assert!((evaluate("T_PDF", 1., 1.5, 0.).unwrap() - 0.17993091370095396).abs() < 1e-15);
        assert!((evaluate("T_PDF", 10., 30., 0.).unwrap() - 5.3278145782741237e-11).abs() < 1e-23);
    }
}
