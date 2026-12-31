//! Regularized incomplete beta, its inverse, and Student's t distribution.
use kaveon_core::{KaveonError, Result};

// Lanczos approximation for the Student density. With g = 607/128,
// solve C0 + sum(Cj/(k+j)) = k! exp(t)/(sqrt(2πt) t^k) for k=0..14,
// t=k+g+1/2. Coefficients computed with 80-digit decimal arithmetic.
fn log_gamma(x: f64) -> f64 {
    if x <= 8. {
        return libm::lgamma(x);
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

// Reduce small arguments to Gamma near its minimum. Form the product
// before taking a logarithm to limit cancellation at integer shapes.
fn small_gamma(mut x: f64) -> f64 {
    let mut product = 1.;
    // The largest input is below 11, so at most ten factors are needed.
    for _ in 0..10 {
        if x <= 1.5 {
            break;
        }
        x -= 1.;
        product *= x;
    }
    if x < 1. {
        product / (x * f64::exp(-libm::lgamma(x + 1.)))
    } else {
        product / f64::exp(-libm::lgamma(x))
    }
}

fn log_beta(a: f64, b: f64) -> f64 {
    let (a, b) = (a.min(b), a.max(b));
    if b < 10. {
        if a < 1. {
            let beta = small_gamma(a) * small_gamma(b) / small_gamma(a + b);
            if beta.is_finite() {
                return f64::ln(beta);
            }
            return libm::lgamma(a) + libm::lgamma(b) - libm::lgamma(a + b);
        }
        let (mut x, mut y) = (a, b);
        let mut product = 1.;
        // Both inputs are below 10; reductions are strictly decreasing.
        while x > 2. {
            x -= 1.;
            product *= x / (x + y);
        }
        while y > 2. {
            y -= 1.;
            product *= y / (x + y);
        }
        return f64::ln(product)
            + (libm::lgamma(x) + libm::lgamma(y) - f64::ln(small_gamma(x + y)));
    }
    // Factor the ratio Gamma(b)/Gamma(a+b) before taking logs. Subtracting
    // two large log-gamma values loses precision for very different shapes.
    let h = a / b;
    let r = correction(b) - correction(a + b);
    if a < 10. {
        return libm::lgamma(a) + r - a * f64::ln(b) - ((a + b - 0.5) * f64::ln_1p(h) - a);
    }
    let base = 0.9189385332046727 - 0.5 * f64::ln(b) + (correction(a) + r);
    let x = (a - 0.5) * f64::ln(h / (1. + h));
    let y = -b * if h < 0.5 { h.ln_1p() } else { (1. + h).ln() };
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
    // Evaluate the smaller tail directly to avoid slow convergence near 1.
    let flip = x > (a + 1.) / (a + b + 2.) && 1. - x <= (b + 1.) / (a + b + 2.);
    let (a, b, x) = if flip { (b, a, 1. - x) } else { (a, b, x) };
    let front = f64::exp(a * f64::ln(x) + b * libm::log1p(-x) - f64::ln(a) - log_beta(a, b));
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
    let mid = beta_cdf(a, b, 0.5)? - p;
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
        fr = beta_cdf(a, b, right)? - p;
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
                Ok(f64::exp(factor - half * f64::ln(1. + x * x / df)))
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
